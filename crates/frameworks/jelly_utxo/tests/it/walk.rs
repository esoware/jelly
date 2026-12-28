//! Random walks of a wallet with two addresses, through payments, reorganizations, and restarts, in
//! front of a server that can lag, lack part of the mempool, damage witnesses, or refuse an address.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use bitcoin::{OutPoint, ScriptBuf, Transaction, Txid, Witness};
use jelly_core::{
    ChainAdapter as _, ChainError, ChainId, FeeSelection, ScriptKind, TxId, TxOutcome, TxSource,
    UnsignedTx, WalletEvent,
};
use jelly_electrum::{
    Method,
    test_util::{Answer, script_hash},
};
use jelly_utxo::{
    UtxoParams,
    test_util::{BLOCK_UNIX_SECONDS, TestKey, test_key, tx_paying, tx_spending_each},
};

use crate::common::{
    BITCOIN, DOGECOIN, Harness, LITECOIN, REFUSED_HISTORY, ScriptLedger, Setup, decode, is_kept,
    kind_of, payload, quoted, watched,
};

/// Per chain, in some four seconds. A change to a pass deserves a run with a few thousand.
const WALKS: u64 = 60;
const STEPS: usize = 60;
const START: u32 = 2_600_000;
const ADDRESS_IDS: [i64; 2] = [7, 8];

/// Marsaglia's xorshift64, so a walk is the same on every run.
struct Dice(u64);

impl Dice {
    const fn roll(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    const fn below(&mut self, limit: u64) -> u64 {
        self.roll() % limit
    }

    const fn is_lucky(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick(&mut self, txids: &[Txid]) -> Option<Txid> {
        let count = u64::try_from(txids.len()).expect("a short list");
        (count > 0).then(|| txids[usize::try_from(self.below(count)).expect("an index")])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Server {
    Honest,
    /// Has not heard of what came since the last pass.
    Behind,
    /// Never got some of the mempool.
    Forgetful,
    /// Serves the wallet's own transactions without their witnesses.
    Damaging,
    /// Won't serve the history of one address.
    Refusing(usize),
}

/// What one node has.
#[derive(Debug, Clone)]
struct Node {
    tip: u32,
    mined: BTreeMap<Txid, u32>,
    mempool: BTreeSet<Txid>,
}

impl Node {
    fn has(&self, txid: &Txid) -> bool {
        self.mempool.contains(txid) || self.mined.contains_key(txid)
    }

    /// Mined first.
    fn txs(&self) -> impl Iterator<Item = (Txid, u32)> + '_ {
        let mined = self.mined.iter().map(|(txid, height)| (*txid, *height));
        mined.chain(self.mempool.iter().map(|txid| (*txid, 0)))
    }

    /// Goes with everything that builds on it.
    fn evict(&mut self, txid: Txid, known: &BTreeMap<Txid, Transaction>) {
        for gone in self.descendants(txid, known) {
            self.mempool.remove(&gone);
        }
    }

    /// In the mempool, with `txid` itself.
    fn descendants(&self, txid: Txid, known: &BTreeMap<Txid, Transaction>) -> BTreeSet<Txid> {
        let mut found = BTreeSet::from([txid]);
        loop {
            let builds_on_them =
                |child: &&Txid| spends(&known[*child]).any(|coin| found.contains(&coin.txid));
            let children: BTreeSet<Txid> =
                self.mempool.iter().filter(builds_on_them).copied().collect();
            let count = found.len();
            found.extend(children);
            if found.len() == count {
                return found;
            }
        }
    }
}

fn spends(tx: &Transaction) -> impl Iterator<Item = OutPoint> + '_ {
    tx.input.iter().map(|txin| txin.previous_output)
}

struct World {
    name: String,
    params: UtxoParams,
    /// Dogecoin's fees are a hundred times Bitcoin's.
    scale: u64,
    keys: [TestKey; 2],
    stranger: TestKey,
    known: BTreeMap<Txid, Transaction>,
    now: Node,
    earlier: Node,
    /// The wallet's own.
    sent: BTreeSet<Txid>,
    /// Those of them that a pass has read with their signatures.
    read: BTreeSet<Txid>,
    /// Sent to a server that never said what became of it, and that never took it.
    lost: BTreeSet<Txid>,
    rows: BTreeMap<(i64, Txid), (TxOutcome, Option<u64>)>,
    payments: u64,
    /// A third read of the same damaged copy would be the last.
    damaged_passes: u32,
    harness: Harness,
    server: Server,
}

impl World {
    async fn new(params: &UtxoParams, seed: u64) -> Self {
        let kind = kind_of(params);
        let start = Node { tip: START, mined: BTreeMap::new(), mempool: BTreeSet::new() };
        let world = Self {
            name: format!("{} walk {seed}", params.chain),
            params: *params,
            scale: if params.chain == ChainId::Dogecoin { 2_000 } else { 20 },
            keys: [1, 3].map(|seed| test_key(params, kind, seed)),
            stranger: test_key(params, ScriptKind::P2pkh, 2),
            known: BTreeMap::new(),
            now: start.clone(),
            earlier: start,
            sent: BTreeSet::new(),
            read: BTreeSet::new(),
            lost: BTreeSet::new(),
            rows: BTreeMap::new(),
            payments: 0,
            damaged_passes: 0,
            harness: Harness::new(Setup::on(params)),
            server: Server::Honest,
        };
        world.start().await;
        world
    }

    async fn start(&self) {
        let addresses: Vec<_> = ADDRESS_IDS
            .into_iter()
            .zip(&self.keys)
            .map(|(id, key)| watched(&self.params, id, key.address()))
            .collect();
        self.harness.watch(&addresses).await.expect("both addresses are watchable");
        self.serve(&self.now, Server::Honest);
    }

    async fn restart(&mut self) {
        let cursors = Arc::clone(&self.harness.cursors);
        self.harness = Harness::over(Setup::on(&self.params), cursors);
        self.start().await;
    }

    fn own_script(&self, dice: &mut Dice) -> ScriptBuf {
        self.keys[usize::from(dice.is_lucky(50))].script_pubkey()
    }

    fn is_own(&self, coin: OutPoint) -> bool {
        let tx = self.known.get(&coin.txid);
        tx.is_some_and(|tx| {
            let script = &tx.output[coin.vout as usize].script_pubkey;
            self.keys.iter().any(|key| key.script_pubkey() == *script)
        })
    }

    /// What `now` has that spends a coin of `tx`.
    fn rivals(&self, tx: &Transaction) -> BTreeSet<Txid> {
        let coins: BTreeSet<OutPoint> = spends(tx).collect();
        let spends_one = |txid: &Txid| spends(&self.known[txid]).any(|coin| coins.contains(&coin));
        let txids = self.now.txs().map(|(txid, _)| txid);
        txids.filter(|txid| *txid != tx.compute_txid() && spends_one(txid)).collect()
    }

    fn accept(&mut self, tx: Transaction) {
        for rival in self.rivals(&tx) {
            self.now.evict(rival, &self.known);
        }
        let txid = tx.compute_txid();
        self.known.insert(txid, tx);
        self.now.mempool.insert(txid);
    }

    fn receive(&mut self, dice: &mut Dice) {
        self.payments += 1;
        let coin =
            tx_paying(&[(self.stranger.script_pubkey(), 1_000_000 * self.scale + self.payments)]);
        let spent = OutPoint { txid: coin.compute_txid(), vout: 0 };
        self.known.insert(spent.txid, coin);
        let value = (100_000 + 1_000 * dice.below(300)) * self.scale;
        self.accept(tx_spending_each(&[spent], &[(self.own_script(dice), value)]));
    }

    /// Litecoin's nodes keep the first they saw.
    fn take_back(&mut self, dice: &mut Dice) {
        let waiting = self.now.mempool.iter().filter(|txid| !self.sent.contains(*txid));
        let from_the_wallet =
            |txid: &&Txid| spends(&self.known[*txid]).any(|coin| self.is_own(coin));
        let waiting: Vec<Txid> = waiting.filter(|txid| !from_the_wallet(txid)).copied().collect();
        let Some(txid) = dice.pick(&waiting).filter(|_| self.params.chain != ChainId::Litecoin)
        else {
            return;
        };
        let coins: Vec<OutPoint> = spends(&self.known[&txid]).collect();
        let elsewhere = [(self.stranger.script_pubkey(), 1_000 * self.scale)];
        self.accept(tx_spending_each(&coins, &elsewhere));
    }

    async fn pay(&mut self, dice: &mut Dice) {
        let to = if dice.is_lucky(70) { &self.stranger } else { &self.keys[0] };
        let amount = (20_000 + 1_000 * dice.below(200)) * self.scale;
        let rate = if self.params.chain == ChainId::Dogecoin { "1500" } else { "12" };
        let request = self.harness.request(to.address(), amount, rate);
        let Ok(unsigned) = self.harness.adapter.build_tx(&request).await else { return };
        let rivals = self.rivals(&payload(&unsigned).tx);
        for rival in rivals.intersection(&self.sent) {
            let warnings = &unsigned.preview.warnings;
            let is_named = warnings.iter().any(|note| note.message.contains(&rival.to_string()));
            assert!(is_named, "{}: it spends a coin of {rival} unsaid: {warnings:?}", self.name);
        }
        self.finish(dice, &unsigned, rivals.is_empty()).await;
    }

    async fn bump(&mut self, dice: &mut Dice) {
        let waiting = self.now.mempool.intersection(&self.sent);
        let Some(txid) = dice.pick(&Vec::from_iter(waiting.copied())) else { return };
        let rate = if self.params.chain == ChainId::Dogecoin {
            2_000 + 300 * dice.below(20)
        } else {
            20 + dice.below(80)
        };
        self.serve(&self.now, Server::Honest);
        let bump = self.harness.adapter.fee_bump().expect("each of these chains has one");
        let id = TxId::new(self.params.chain, txid.to_string());
        let fee = FeeSelection::Rate { rate: rate.to_string() };
        let Ok(unsigned) = bump.build_bump(&id, &fee).await else { return };
        let tx = payload(&unsigned).tx;
        let rivals = self.rivals(&tx);
        let evicted: BTreeSet<Txid> =
            rivals.iter().flat_map(|rival| self.now.descendants(*rival, &self.known)).collect();
        if evicted.is_subset(&self.sent) {
            let needed: u64 = evicted.iter().map(|txid| self.fee_of(&self.known[txid])).sum();
            let paid = self.fee_of(&tx);
            assert!(
                paid > needed || evicted.is_empty(),
                "{}: {paid} to outbid {needed}",
                self.name
            );
        }
        let can_replace = rivals.iter().all(|rival| self.now.mempool.contains(rival));
        self.finish(dice, &unsigned, can_replace).await;
    }

    /// Of a payment the server may never have had, or has dropped, or still has.
    async fn resend(&mut self, dice: &mut Dice) {
        let own: Vec<Txid> = self.lost.union(&self.sent).copied().collect();
        let Some(txid) = dice.pick(&own) else { return };
        let tx = self.known[&txid].clone();
        let is_possible = spends(&tx).all(|coin| self.now.has(&coin.txid));
        let is_taken = is_possible && self.rivals(&tx).is_empty();
        let refusal = |message: &str| Answer::Error { code: 1, message: message.to_owned() };
        let answer = if self.now.has(&txid) {
            refusal("txn-already-in-mempool")
        } else if is_taken {
            Answer::Result(quoted(&txid.to_string()))
        } else {
            refusal("bad-txns-inputs-missingorspent")
        };
        self.harness.chain.server.always(Method::Broadcast, answer);
        let resender = self.harness.adapter.resender().expect("the user can send one again");
        let id = TxId::new(self.params.chain, txid.to_string());
        match resender.resend(&id).await {
            Ok(()) => {
                assert!(is_taken || self.now.has(&txid), "{}: {txid}", self.name);
                self.lost.remove(&txid);
                self.sent.insert(txid);
                if !self.now.has(&txid) {
                    self.accept(tx);
                }
            }
            Err(ChainError::Unresolved(_)) => {
                assert!(!is_taken, "{}: {txid} was taken", self.name);
                let kept = [is_kept(&self.harness, 7).await, is_kept(&self.harness, 8).await];
                assert!(kept.contains(&true), "{}: {txid} is still followed", self.name);
            }
            Err(ChainError::InvalidInput { .. }) => {}
            Err(error) => panic!("{}: {txid}: {error}", self.name),
        }
    }

    fn fee_of(&self, tx: &Transaction) -> u64 {
        let spent =
            spends(tx).map(|coin| self.known[&coin.txid].output[coin.vout as usize].value.to_sat());
        spent.sum::<u64>() - tx.output.iter().map(|txout| txout.value.to_sat()).sum::<u64>()
    }

    /// A node would refuse one that spends what is no longer there.
    async fn finish(&mut self, dice: &mut Dice, unsigned: &UnsignedTx, is_valid: bool) {
        let adapter = &self.harness.adapter;
        let tracker = adapter.pending_tracker().expect("the adapter tracks sends");
        let is_possible = spends(&payload(unsigned).tx).all(|coin| self.now.has(&coin.txid));
        if !is_possible || !is_valid || dice.is_lucky(20) {
            return tracker.discard(unsigned).await.expect("nothing was sent");
        }
        let key_of = |address: &String| {
            let key = self.keys.iter().find(|key| key.address() == address);
            key.expect("a source is the wallet's").material()
        };
        let keys: Vec<_> = unsigned.preview.from.iter().map(key_of).collect();
        let signed = adapter.sign_tx(unsigned, &keys).expect("the wallet's keys sign");
        let tx = decode(signed.raw.as_bytes());
        let txid = tx.compute_txid();
        let refusal = |message: &str| Answer::Error { code: 1, message: message.to_owned() };
        let (answer, is_taken) = match dice.below(12) {
            0 => (refusal("min relay fee not met, 100 < 141"), false),
            1 => (refusal("the server is having a bad day"), false),
            2 => (refusal("the server is having a bad day"), true),
            _ => (Answer::Result(quoted(signed.txid.value())), true),
        };
        self.harness.chain.server.always(Method::Broadcast, answer);
        match adapter.broadcast(&signed).await {
            Ok(()) => {}
            Err(ChainError::Unresolved(_)) if is_taken => {}
            Err(ChainError::Unresolved(_)) => {
                self.known.insert(txid, tx);
                self.lost.insert(txid);
                return;
            }
            Err(_) => {
                assert!(!is_taken, "{}: {txid} was taken", self.name);
                return tracker.discard(unsigned).await.expect("nothing was sent");
            }
        }
        self.sent.insert(txid);
        self.lost.remove(&txid);
        self.accept(tx);
    }

    fn mine(&mut self, dice: &mut Dice, percent: u64) {
        self.now.tip += 1;
        loop {
            let is_ready = |txid: &&Txid| {
                spends(&self.known[*txid]).all(|coin| !self.now.mempool.contains(&coin.txid))
            };
            let ready = self.now.mempool.iter().filter(is_ready);
            let picked: Vec<Txid> = ready.filter(|_| dice.is_lucky(percent)).copied().collect();
            if picked.is_empty() {
                return;
            }
            for txid in picked {
                self.now.mempool.remove(&txid);
                self.now.mined.insert(txid, self.now.tip);
            }
        }
    }

    fn reorganize(&mut self, depth: u32) {
        let floor = self.now.tip - depth;
        let taken_back = self.now.mined.extract_if(.., |_, height| *height > floor);
        self.now.mempool.extend(taken_back.map(|(txid, _)| txid));
        self.now.tip += 1;
        self.earlier = self.now.clone();
    }

    /// Each of the wallet's unspent coins, by the index of its key.
    fn coins(&self, node: &Node) -> Vec<(usize, OutPoint, u32)> {
        let spent: BTreeSet<OutPoint> =
            node.txs().flat_map(|(txid, _)| spends(&self.known[&txid])).collect();
        let outputs = node.txs().flat_map(|(txid, height)| {
            let outputs = (0..).zip(&self.known[&txid].output);
            outputs.map(move |(vout, txout)| (OutPoint { txid, vout }, height, txout))
        });
        outputs
            .filter(|(coin, ..)| !spent.contains(coin))
            .filter_map(|(coin, height, txout)| {
                let paid = |key: &TestKey| key.script_pubkey() == txout.script_pubkey;
                Some((self.keys.iter().position(paid)?, coin, height))
            })
            .collect()
    }

    fn serve(&self, node: &Node, server: Server) {
        let mut ledger = self.known.values().fold(ScriptLedger::new(), ScriptLedger::known);
        let mut kept: Vec<String> = Vec::new();
        for (txid, height) in node.txs() {
            let mut tx = self.known[&txid].clone();
            let touched: Vec<&TestKey> = self
                .keys
                .iter()
                .filter(|key| {
                    let script = key.script_pubkey();
                    let spent = spends(&tx).filter_map(|coin| {
                        self.known.get(&coin.txid)?.output.get(coin.vout as usize)
                    });
                    spent.chain(&tx.output).any(|txout| txout.script_pubkey == script)
                })
                .collect();
            if touched.is_empty() {
                continue;
            }
            if server == Server::Damaging && self.sent.contains(&txid) {
                tx.input.iter_mut().for_each(|txin| txin.witness = Witness::new());
            }
            if touched.iter().any(|key| server != Server::Refusing(self.index_of(key))) {
                kept.push(format!(r#"{{"tx_hash":"{txid}","height":{height}}}"#));
            }
            ledger = ledger.confirmed(&tx, height, &touched);
        }
        for (_, coin, height) in self.coins(node) {
            ledger = ledger.unspent(&self.known[&coin.txid], coin.vout, height);
        }
        ledger.serve(&self.harness, &self.keys.each_ref());
        self.harness.chain.tip(node.tip, BLOCK_UNIX_SECONDS);
        if let Server::Refusing(refused) = server {
            let answers = self.keys.iter().map(|key| {
                let is_refused = self.index_of(key) == refused;
                let kept = format!("[{}]", kept.join(","));
                let history = if is_refused { REFUSED_HISTORY.to_owned() } else { kept };
                (script_hash(&key.script_pubkey()), history)
            });
            let answers = Answer::Keyed(answers.collect());
            self.harness.chain.server.always(Method::GetHistory, answers);
        }
    }

    fn index_of(&self, key: &TestKey) -> usize {
        let index = self.keys.iter().position(|own| own.address() == key.address());
        index.expect("one of the wallet's keys")
    }

    async fn pass(&mut self, dice: &mut Dice) {
        // One server leads for a while.
        if dice.is_lucky(40) || self.damaged_passes == 2 {
            self.server = match dice.below(8) {
                0 | 1 => Server::Behind,
                2 | 3 => Server::Forgetful,
                4 | 5 if self.damaged_passes < 2 => Server::Damaging,
                6 => Server::Refusing(usize::from(dice.is_lucky(50))),
                _ => Server::Honest,
            };
        }
        let server = self.server;
        let is_behind = server == Server::Behind && self.now.tip - self.earlier.tip <= 1;
        let mut node = if is_behind { self.earlier.clone() } else { self.now.clone() };
        if server == Server::Forgetful {
            for txid in self.now.mempool.iter().filter(|_| dice.is_lucky(40)) {
                node.evict(*txid, &self.known);
            }
        }
        self.sync(&node, server).await;
        self.earlier = self.now.clone();
    }

    async fn sync(&mut self, node: &Node, server: Server) {
        self.serve(node, server);
        if self.harness.sync().await.is_err() {
            assert_eq!(server, Server::Behind, "{}: only an old tip fails a pass", self.name);
            return;
        }
        let balances = self.follow(self.harness.drain());
        let own: BTreeSet<Txid> =
            node.txs().map(|(txid, _)| txid).filter(|txid| self.sent.contains(txid)).collect();
        // Nobody has seen the wallet's signature on the others yet.
        let is_whole = server != Server::Damaging
            || own.iter().all(|txid| self.read.contains(txid) || node.mined.contains_key(txid));
        for (index, id) in ADDRESS_IDS.into_iter().enumerate() {
            if is_whole && server != Server::Refusing(index) {
                let coins = self.coins(node).into_iter().filter(|(owner, ..)| *owner == index);
                let held: u64 = coins
                    .map(|(_, coin, _)| {
                        self.known[&coin.txid].output[coin.vout as usize].value.to_sat()
                    })
                    .sum();
                assert_eq!(
                    balances.get(&id),
                    Some(&held),
                    "{}: address {id} on {server:?}",
                    self.name
                );
            }
        }
        for ((id, txid), (outcome, _)) in &self.rows {
            let is_live = self.sent.contains(txid) && self.now.has(txid);
            assert!(
                !is_live || *outcome != TxOutcome::Replaced,
                "{}: {txid} at {id} is live",
                self.name
            );
        }
        match server {
            Server::Honest | Server::Behind | Server::Forgetful => {
                self.read.extend(own);
                self.damaged_passes = 0;
            }
            Server::Damaging => self.damaged_passes += 1,
            Server::Refusing(_) => {}
        }
    }

    /// Keeps the rows as the engine does, and returns the balances.
    fn follow(&mut self, events: Vec<WalletEvent>) -> BTreeMap<i64, u64> {
        let parsed = |txid: &TxId| txid.value().parse::<Txid>().expect("a pass reports txids");
        let mut balances = BTreeMap::new();
        for event in events {
            match event {
                WalletEvent::TxDetected(record) => {
                    let key = (record.address_id, parsed(&record.txid));
                    if record.source == TxSource::Broadcast && self.rows.contains_key(&key) {
                        continue;
                    }
                    let row = self.rows.entry(key).or_insert((record.outcome, None));
                    row.0 = record.outcome;
                    if record.source == TxSource::Whole || record.height.value().is_some() {
                        row.1 = record.height.value();
                    }
                }
                WalletEvent::TxDropped(txid) => {
                    let dropped = parsed(&txid);
                    let rows = self.rows.iter_mut().filter(|((_, txid), _)| *txid == dropped);
                    rows.for_each(|(_, row)| row.1 = None);
                }
                WalletEvent::BalanceChanged(update) => {
                    let held = u64::try_from(update.balance.base_units()).expect("a small balance");
                    balances.insert(update.address_id, held);
                }
                WalletEvent::TxUpdated(_)
                | WalletEvent::TxConfirmed(_)
                | WalletEvent::TxRetracted(_)
                | WalletEvent::SyncProgress(_)
                | WalletEvent::ControlChanged(_) => {}
            }
        }
        balances
    }

    async fn step(&mut self, dice: &mut Dice) {
        match dice.below(13) {
            0 | 1 => self.receive(dice),
            2 => self.take_back(dice),
            3 | 4 => self.pay(dice).await,
            5 | 6 => self.bump(dice).await,
            7 => self.mine(dice, 50),
            8 if self.now.tip > START + 5 && dice.is_lucky(30) => {
                let depth = u32::try_from(1 + dice.below(3)).expect("a few blocks");
                self.reorganize(depth);
            }
            9 if dice.is_lucky(40) => self.restart().await,
            10 | 11 => self.pass(dice).await,
            12 => self.resend(dice).await,
            _ => {}
        }
    }

    /// A send on top of a payment that was taken back stays pending for good.
    fn can_end(&self, txid: Txid) -> bool {
        let mut waiting = vec![txid];
        while let Some(txid) = waiting.pop() {
            let parents = spends(&self.known[&txid]).filter(|coin| self.is_own(*coin));
            for parent in parents.map(|coin| coin.txid) {
                if !self.sent.contains(&parent) && !self.now.mined.contains_key(&parent) {
                    return false;
                }
                waiting.push(parent);
            }
        }
        true
    }

    /// Everything is mined, and an honest server says so.
    async fn end(&mut self, dice: &mut Dice) {
        for passed in 0..16 {
            self.mine(dice, if passed < 4 { 100 } else { 0 });
            self.sync(&self.now.clone(), Server::Honest).await;
        }
        for ((id, txid), row) in &self.rows {
            let expected = match self.now.mined.get(txid) {
                Some(height) => (TxOutcome::Success, Some(u64::from(*height))),
                None => (TxOutcome::Replaced, None),
            };
            assert!(
                *row == expected || self.lost.contains(txid) || !self.can_end(*txid),
                "{}: {txid} at {id} ended as {row:?}",
                self.name
            );
        }
        if self.lost.is_empty() && self.sent.iter().all(|txid| self.can_end(*txid)) {
            for id in ADDRESS_IDS {
                assert!(!is_kept(&self.harness, id).await, "{}: at {id}", self.name);
            }
        }
    }
}

#[tokio::test]
async fn a_wallet_ends_up_right_whatever_its_server_was_like() {
    for params in [BITCOIN, DOGECOIN, LITECOIN] {
        for seed in 1..=WALKS {
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let mut world = World::new(&params, seed).await;
            for _ in 0..STEPS {
                world.step(&mut dice).await;
            }
            world.end(&mut dice).await;
        }
    }
}
