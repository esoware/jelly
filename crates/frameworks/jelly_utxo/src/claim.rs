use std::collections::{BTreeMap, BTreeSet, HashSet};

use bitcoin::{OutPoint, Txid};
use jelly_core::Amount;
use parking_lot::Mutex;

use crate::error::UtxoError;
use crate::utxo::{Utxo, sum};

/// Keyed by unsigned txid, so a rebuild at another fee needs the old build discarded first.
#[derive(Debug, Default)]
pub(crate) struct OutpointClaims {
    ledger: Mutex<Ledger>,
}

#[derive(Debug, Default)]
struct Ledger {
    claims: Vec<Claim>,
    /// By build. These outlive its claim, since a pass can see its coins spent by one it evicts.
    evictions: BTreeMap<Txid, BTreeSet<Txid>>,
}

#[derive(Debug)]
struct Claim {
    owner: Txid,
    spends: Vec<Spend>,
    fee: Amount,
    /// Its txid once it is signed. The one of a nested segwit payment changes with that.
    signed: Option<Txid>,
    /// The displaced send stands until the replacement broadcasts, so releasing that restores it.
    displaced_by: Option<Txid>,
}

#[derive(Debug, Clone, Copy)]
struct Spend {
    outpoint: OutPoint,
    is_spent_at_claim: bool,
}

impl Claim {
    fn names(&self, outpoint: OutPoint) -> bool {
        self.spends.iter().any(|spend| spend.outpoint == outpoint)
    }

    /// A coin gone from `live` that was unspent at claim time means its transaction
    /// confirmed or was replaced. A coin spent at claim time was never in `live`.
    fn is_current(&self, live: &HashSet<OutPoint>) -> bool {
        self.spends.iter().any(|spend| live.contains(&spend.outpoint))
            && self
                .spends
                .iter()
                .all(|spend| spend.is_spent_at_claim || live.contains(&spend.outpoint))
    }
}

impl Ledger {
    fn active(&self) -> impl Iterator<Item = &Claim> {
        self.claims.iter().filter(|claim| claim.displaced_by.is_none())
    }

    fn holder(&self, outpoint: OutPoint) -> Option<Txid> {
        self.active().find(|claim| claim.names(outpoint)).map(|claim| claim.owner)
    }

    fn held(&self) -> BTreeSet<OutPoint> {
        self.active().flat_map(|claim| claim.spends.iter().map(|spend| spend.outpoint)).collect()
    }

    fn remove(&mut self, owner: Txid) {
        let Some(index) = self.claims.iter().position(|claim| claim.owner == owner) else { return };
        let removed = self.claims.remove(index);
        for claim in &mut self.claims {
            if claim.displaced_by == Some(owner) {
                claim.displaced_by = removed.displaced_by;
            }
        }
    }
}

impl OutpointClaims {
    pub(crate) fn claim(
        &self,
        owner: Txid,
        outpoints: &[OutPoint],
        fee: Amount,
    ) -> Result<(), UtxoError> {
        let mut ledger = self.ledger.lock();
        for outpoint in outpoints {
            if ledger.holder(*outpoint).is_some_and(|holder| holder != owner) {
                return Err(UtxoError::OutpointClaimed { outpoint: *outpoint });
            }
        }
        let spends = outpoints
            .iter()
            .map(|outpoint| Spend { outpoint: *outpoint, is_spent_at_claim: false })
            .collect();
        ledger.remove(owner);
        ledger.claims.push(Claim { owner, spends, fee, signed: None, displaced_by: None });
        Ok(())
    }

    pub(crate) fn take_over(
        &self,
        owner: Txid,
        outpoints: &[OutPoint],
        already_spent: &[OutPoint],
        fee: Amount,
    ) {
        let mut ledger = self.ledger.lock();
        ledger.remove(owner);
        for claim in &mut ledger.claims {
            if claim.displaced_by.is_none()
                && outpoints.iter().any(|outpoint| claim.names(*outpoint))
            {
                claim.displaced_by = Some(owner);
            }
        }
        let spends = outpoints
            .iter()
            .map(|outpoint| Spend {
                outpoint: *outpoint,
                is_spent_at_claim: already_spent.contains(outpoint),
            })
            .collect();
        ledger.claims.push(Claim { owner, spends, fee, signed: None, displaced_by: None });
    }

    /// Nothing may build on what `txids` pay until `owner` is released, or one of them confirms.
    pub(crate) fn evict(&self, owner: Txid, txids: BTreeSet<Txid>) {
        if !txids.is_empty() {
            self.ledger.lock().evictions.insert(owner, txids);
        }
    }

    /// The signed txid is the first to show that `owner` is a payment it evicts, built again.
    pub(crate) fn sign(&self, owner: Txid, signed: Txid) {
        let mut ledger = self.ledger.lock();
        if let Some(evicted) = ledger.evictions.get_mut(&owner) {
            evicted.remove(&signed);
        }
        for claim in ledger.claims.iter_mut().filter(|claim| claim.owner == owner) {
            claim.signed = Some(signed);
        }
    }

    pub(crate) fn evicted(&self) -> BTreeSet<Txid> {
        self.ledger.lock().evictions.values().flatten().copied().collect()
    }

    /// How many builds that no pass has seen spend from `txids`, since a pass that sees one drops
    /// its claim, and the fees of those that can be in a mempool.
    pub(crate) fn built_on(&self, txids: &BTreeSet<Txid>) -> (usize, Amount) {
        let ledger = self.ledger.lock();
        let builds: Vec<&Claim> = ledger
            .active()
            .filter(|claim| claim.spends.iter().any(|spend| txids.contains(&spend.outpoint.txid)))
            .collect();
        let fee = sum(builds.iter().filter(|claim| claim.signed.is_some()).map(|claim| claim.fee));
        (builds.len(), fee)
    }

    pub(crate) fn release(&self, owner: Txid) {
        let mut ledger = self.ledger.lock();
        ledger.remove(owner);
        ledger.evictions.remove(&owner);
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn owner(&self, outpoint: OutPoint) -> Option<Txid> {
        self.ledger.lock().holder(outpoint)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn claimed(&self) -> Vec<OutPoint> {
        self.ledger.lock().held().into_iter().collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.ledger.lock().held().len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn spendable(&self, coins: &[Utxo]) -> Vec<Utxo> {
        let held = self.ledger.lock().held();
        coins.iter().filter(|coin| !held.contains(&coin.outpoint())).cloned().collect()
    }

    /// Keeps the claim of a send that the pass only saw a damaged copy of, since nothing else
    /// remembers that one.
    pub(crate) fn retain_live(&self, live: &[OutPoint], is_damaged: impl Fn(&Txid) -> bool) {
        let live: HashSet<OutPoint> = live.iter().copied().collect();
        let mut ledger = self.ledger.lock();
        let gone: Vec<Txid> = ledger
            .claims
            .iter()
            .filter(|claim| !claim.is_current(&live))
            .filter(|claim| !claim.signed.as_ref().is_some_and(&is_damaged))
            .map(|claim| claim.owner)
            .collect();
        for owner in gone {
            ledger.remove(owner);
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use proptest::sample::Index;
    use proptest::test_runner::RngSeed;

    use super::*;
    use crate::fixtures::bitcoin_scene;
    use crate::test_util::fixture_txid;

    const FEE: Amount = Amount::from_base_units(100);
    const PROPERTY_SEED: u64 = 20_261_021;

    #[test]
    fn an_outpoint_committed_to_a_pending_transaction_is_not_offered_again() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[60_000, 60_000]);
        let owner = fixture_txid(7);
        let claims = OutpointClaims::default();

        let first = coins[0].outpoint();
        claims.claim(owner, &[first], FEE).unwrap();
        assert_eq!(claims.owner(first), Some(owner));
        assert_eq!(claims.len(), 1);

        let spendable = claims.spendable(&coins);
        assert_eq!(spendable.len(), 1);
        assert!(spendable.iter().all(|coin| coin.outpoint() != first));

        claims.claim(owner, &[first], FEE).unwrap();
        let other = fixture_txid(8);
        assert!(matches!(
            claims.claim(other, &[first], FEE),
            Err(UtxoError::OutpointClaimed { .. })
        ));

        claims.release(owner);
        assert!(claims.is_empty());
        assert_eq!(claims.spendable(&coins).len(), 2);
    }

    #[test]
    fn a_claim_that_conflicts_leaves_every_other_outpoint_untouched() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[10_000, 20_000, 30_000]);
        let outpoints: Vec<_> = coins.iter().map(Utxo::outpoint).collect();
        let held = fixture_txid(1);
        let wanted = fixture_txid(2);
        let claims = OutpointClaims::default();

        claims.claim(held, &outpoints[..1], FEE).unwrap();
        assert!(claims.claim(wanted, &outpoints, FEE).is_err());
        assert_eq!(claims.claimed(), outpoints[..1].to_vec(), "a refused claim takes nothing");
    }

    #[test]
    fn a_claim_whose_coins_are_no_longer_unspent_is_released() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[10_000, 20_000]);
        let outpoints: Vec<_> = coins.iter().map(Utxo::outpoint).collect();
        let owner = fixture_txid(3);
        let claims = OutpointClaims::default();
        claims.claim(owner, &outpoints, FEE).unwrap();

        claims.retain_live(&outpoints, |_| false);
        assert_eq!(claims.len(), 2, "nothing moved, so nothing is released");

        claims.retain_live(&outpoints[..1], |_| false);
        assert!(claims.is_empty(), "one input gone releases the whole claim");

        claims.claim(owner, &outpoints, FEE).unwrap();
        claims.retain_live(&[], |_| false);
        assert!(claims.is_empty(), "a pass that sees none of them releases it too");

        let signed = fixture_txid(4);
        claims.claim(owner, &outpoints, FEE).unwrap();
        claims.retain_live(&[], |txid| *txid == signed);
        assert!(claims.is_empty(), "nothing was sent yet that a copy could be of");
        claims.claim(owner, &outpoints, FEE).unwrap();
        claims.sign(owner, signed);
        claims.retain_live(&[], |txid| *txid == signed);
        assert_eq!(claims.len(), 2, "the pass saw it only without its signature");
    }

    #[test]
    fn a_replacement_takes_over_the_claim_the_transaction_it_replaces_holds() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[10_000, 20_000]);
        let outpoints: Vec<_> = coins.iter().map(Utxo::outpoint).collect();
        let original = fixture_txid(4);
        let replacement = fixture_txid(5);
        let claims = OutpointClaims::default();
        claims.claim(original, &outpoints, FEE).unwrap();

        assert!(claims.claim(replacement, &outpoints, FEE).is_err(), "not without taking it over");
        claims.take_over(replacement, &outpoints[..1], &outpoints[..1], FEE);
        assert_eq!(
            claims.claimed(),
            outpoints[..1].to_vec(),
            "one coin taken over releases the whole claim"
        );
        assert_eq!(claims.owner(outpoints[0]), Some(replacement));
    }

    #[test]
    fn a_coin_already_spent_when_claimed_does_not_release_the_claim() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[10_000, 20_000]);
        let outpoints: Vec<_> = coins.iter().map(Utxo::outpoint).collect();
        let (replaced, added) = outpoints.split_at(1);
        let claims = OutpointClaims::default();
        claims.take_over(fixture_txid(6), &outpoints, replaced, FEE);

        claims.retain_live(added, |_| false);
        assert_eq!(claims.len(), 2, "the coin it added is still unspent");
        claims.retain_live(&[], |_| false);
        assert!(claims.is_empty(), "the coin it added is gone");

        claims.take_over(fixture_txid(6), replaced, replaced, FEE);
        claims.retain_live(&[], |_| false);
        assert!(claims.is_empty(), "a claim on nothing unspent protects nothing");
    }

    #[test]
    fn releasing_a_replacement_hands_back_the_coins_it_took_over() {
        let scene = bitcoin_scene();
        let coins = scene.coins(&[10_000, 20_000]);
        let outpoints: Vec<_> = coins.iter().map(Utxo::outpoint).collect();
        let (replaced, added) = outpoints.split_at(1);
        let (original, first, second) = (fixture_txid(9), fixture_txid(10), fixture_txid(11));
        let claims = OutpointClaims::default();
        claims.claim(original, replaced, FEE).unwrap();

        claims.take_over(first, &outpoints, replaced, FEE);
        claims.take_over(second, &outpoints, replaced, FEE);
        assert_eq!(claims.owner(outpoints[0]), Some(second));
        claims.release(second);
        assert_eq!(claims.owner(outpoints[0]), Some(first), "the replacement it replaced");
        assert_eq!(claims.owner(outpoints[1]), Some(first));

        claims.release(first);
        assert_eq!(claims.claimed(), replaced.to_vec(), "only the original's own coin");
        assert_eq!(claims.owner(outpoints[0]), Some(original));
        claims.retain_live(added, |_| false);
        assert!(claims.is_empty(), "a pass that sees its coin spent releases it as before");
    }

    #[test]
    fn bug_a_replacement_discarded_before_a_later_one_never_gets_its_coins_back() {
        let added = OutPoint { txid: fixture_txid(1), vout: 0 };
        let (first, second) = (fixture_txid(10), fixture_txid(11));
        let claims = OutpointClaims::default();
        claims.take_over(first, &[added], &[], FEE);
        claims.take_over(second, &[added], &[], FEE);

        claims.release(first);
        claims.release(second);
        assert_eq!(
            claims.owner(added),
            None,
            "both replacements are discarded, so nothing should hold the coin they added"
        );
    }

    const COINS: u32 = 8;

    fn coin(vout: u32) -> OutPoint {
        OutPoint { txid: fixture_txid(1), vout }
    }

    #[derive(Debug, Clone)]
    enum Step {
        /// From any coins, so some are held already.
        Claim(BTreeSet<u32>),
        /// Keeps every coin of the build it replaces, as `adapter::bump` does, and adds free ones.
        TakeOver { replaced: Index, added: BTreeSet<u32> },
        /// The user discards the build, or its broadcast was refused.
        Release(Index),
        /// The build goes out, and a pass sees its coins spent.
        Spend(Index),
        /// A transaction of another wallet with the same key spends a coin.
        SpendElsewhere(u32),
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let coins = || prop::collection::btree_set(0..COINS, 1..4);
        let step = prop_oneof![
            4 => coins().prop_map(Step::Claim),
            4 => (any::<Index>(), prop::collection::btree_set(0..COINS, 0..3))
                .prop_map(|(replaced, added)| Step::TakeOver { replaced, added }),
            3 => any::<Index>().prop_map(Step::Release),
            1 => any::<Index>().prop_map(Step::Spend),
            1 => (0..COINS).prop_map(Step::SpendElsewhere),
        ];
        prop::collection::vec(step, 1..30)
    }

    #[derive(Debug, Clone)]
    struct Build {
        owner: Txid,
        coins: BTreeSet<u32>,
        /// Those a transaction it replaces had spent already.
        spent_before: BTreeSet<u32>,
    }

    /// A payment and the builds that replace it, oldest first. The last one holds its coins.
    #[derive(Debug, Default)]
    struct Model {
        payments: Vec<Vec<Build>>,
        spent: BTreeSet<u32>,
        /// What payments a pass has seen spend. A replacement can still take them over.
        seen: Vec<BTreeSet<u32>>,
    }

    impl Model {
        fn holder(&self, vout: u32) -> Option<Txid> {
            let mut holders = self
                .payments
                .iter()
                .filter_map(|builds| builds.last())
                .filter(|build| build.coins.contains(&vout));
            let holder = holders.next().map(|build| build.owner);
            assert!(holders.next().is_none(), "coin {vout} has two owners");
            holder
        }

        fn is_free(&self, vout: u32) -> bool {
            !self.spent.contains(&vout) && self.holder(vout).is_none()
        }

        fn builds(&self) -> Vec<(usize, usize)> {
            let payments = self.payments.iter().enumerate();
            payments
                .flat_map(|(at, builds)| (0..builds.len()).map(move |step| (at, step)))
                .collect()
        }

        fn drop_payments_without_builds(&mut self) {
            self.payments.retain(|builds| !builds.is_empty());
        }

        /// A pass drops a build once a coin that was unspent when it was made is gone.
        fn see(&mut self) {
            let spent = &self.spent;
            for builds in &mut self.payments {
                builds.retain(|build| {
                    build
                        .coins
                        .iter()
                        .all(|coin| !spent.contains(coin) || build.spent_before.contains(coin))
                        && build.coins.iter().any(|coin| !spent.contains(coin))
                });
            }
            self.drop_payments_without_builds();
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            rng_seed: RngSeed::Fixed(PROPERTY_SEED),
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn a_coin_never_has_two_owners_and_goes_back_to_the_build_that_held_it(steps in steps()) {
            let claims = OutpointClaims::default();
            let mut model = Model::default();
            for (step, made) in steps.into_iter().zip(10..) {
                let owner = fixture_txid(made);
                match step {
                    Step::Claim(coins) => {
                        let outpoints: Vec<OutPoint> = coins.iter().copied().map(coin).collect();
                        if coins.iter().any(|vout| model.spent.contains(vout)) {
                            continue;
                        }
                        let is_free = coins.iter().all(|vout| model.is_free(*vout));
                        prop_assert_eq!(claims.claim(owner, &outpoints, FEE).is_ok(), is_free);
                        if is_free {
                            let spent_before = BTreeSet::new();
                            model.payments.push(vec![Build { owner, coins, spent_before }]);
                        }
                    }
                    Step::TakeOver { replaced, added } => {
                        let unclaimed = |coins: &&BTreeSet<u32>| {
                            coins.iter().all(|vout| model.holder(*vout).is_none())
                        };
                        let seen: Vec<BTreeSet<u32>> =
                            model.seen.iter().filter(unclaimed).cloned().collect();
                        let count = model.payments.len() + seen.len();
                        if count == 0 {
                            continue;
                        }
                        let at = replaced.index(count);
                        let spent_before = match model.payments.get(at) {
                            Some(builds) => {
                                builds.last().expect("a payment has a build").coins.clone()
                            }
                            None => seen[at - model.payments.len()].clone(),
                        };
                        let mut coins = spent_before.clone();
                        coins.extend(added.into_iter().filter(|vout| model.is_free(*vout)));
                        let outpoints: Vec<OutPoint> = coins.iter().copied().map(coin).collect();
                        let before: Vec<OutPoint> =
                            spent_before.iter().copied().map(coin).collect();
                        claims.take_over(owner, &outpoints, &before, FEE);
                        let build = Build { owner, coins, spent_before };
                        match model.payments.get_mut(at) {
                            Some(builds) => builds.push(build),
                            None => model.payments.push(vec![build]),
                        }
                    }
                    Step::Release(index) => {
                        let builds = model.builds();
                        if builds.is_empty() {
                            continue;
                        }
                        let (at, step) = *index.get(&builds);
                        let released = model.payments[at].remove(step);
                        model.drop_payments_without_builds();
                        claims.release(released.owner);
                    }
                    Step::Spend(index) => {
                        let builds = model.builds();
                        if builds.is_empty() {
                            continue;
                        }
                        let (at, step) = *index.get(&builds);
                        let coins = model.payments[at][step].coins.clone();
                        model.spent.extend(coins.iter().copied());
                        model.seen.push(coins);
                        model.see();
                        claims.retain_live(&live(&model), |_| false);
                    }
                    Step::SpendElsewhere(vout) => {
                        model.spent.insert(vout);
                        model.see();
                        claims.retain_live(&live(&model), |_| false);
                    }
                }

                for vout in 0..COINS {
                    prop_assert_eq!(claims.owner(coin(vout)), model.holder(vout), "coin {}", vout);
                }
                let held = (0..COINS).filter(|vout| model.holder(*vout).is_some()).count();
                prop_assert_eq!(claims.len(), held);
            }
        }
    }

    fn live(model: &Model) -> Vec<OutPoint> {
        (0..COINS).filter(|vout| !model.spent.contains(vout)).map(coin).collect()
    }
}
