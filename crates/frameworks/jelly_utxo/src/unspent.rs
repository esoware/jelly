use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use bitcoin::{OutPoint, Script, Transaction, Txid};
use jelly_core::Amount;
use jelly_electrum::Unspent;

use crate::cursor::CursorUtxo;
use crate::params::UtxoParams;
use crate::prevout::PrevoutMap;
use crate::script::SpendableScript;
use crate::slp;
use crate::utxo::{Origin, Utxo, value_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnspentRefusal {
    NoFundingTransaction,
    NoSuchOutput,
    WrongScript,
    WrongValue,
    Duplicate,
    Unsigned,
}

impl UnspentRefusal {
    const fn describe(self) -> &'static str {
        match self {
            Self::NoFundingTransaction => {
                "the server listed an unspent output whose transaction it didn't return"
            }
            Self::NoSuchOutput => "there's no such output in the funding transaction",
            Self::WrongScript => "the listed output doesn't pay this address",
            Self::WrongValue => "the listed value isn't what the funding transaction says",
            Self::Duplicate => "the same output was listed more than once",
            Self::Unsigned => {
                "the funding transaction spends the wallet's coins without its signature"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RefusedUnspent {
    outpoint: OutPoint,
    refusal: UnspentRefusal,
}

impl fmt::Display for RefusedUnspent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.outpoint, self.refusal.describe())
    }
}

pub(crate) struct Funding<'a> {
    pub(crate) params: &'a UtxoParams,
    pub(crate) txs: &'a BTreeMap<Txid, &'a Transaction>,
    pub(crate) prevouts: &'a PrevoutMap,
    pub(crate) own_scripts: Vec<&'a Script>,
    /// What spends the wallet's coins without its signature, by the height the history gives it.
    pub(crate) unsigned: &'a BTreeMap<Txid, Option<u32>>,
    /// What this round leaves to the next ones. A coin of it isn't wrong, only unread.
    pub(crate) later: &'a BTreeSet<Txid>,
    /// By the histories, whose heights were checked where the chain has a proof for them. The
    /// server's coin list gives heights too, but nothing checks those.
    pub(crate) heights: &'a HashMap<Txid, Option<u32>>,
}

impl Funding<'_> {
    fn is_own(&self, txid: Txid, tx: &Transaction) -> bool {
        !self.unsigned.contains_key(&txid)
            // BIP-431 lets only another version 3 transaction spend from one in the mempool.
            && tx.version.0 != 3
            && !tx.input.is_empty()
            && tx.input.iter().all(|txin| {
                self.prevouts.get(txin.previous_output).is_some_and(|txout| {
                    let locking = self.params.locking(txout.script_pubkey.as_script());
                    self.own_scripts.contains(&locking.script)
                })
            })
    }
}

/// Values come from the funding transactions, since a legacy input's sighash doesn't
/// commit to its value and an inflated prevout would turn into excess fee.
///
/// Spentness is still the server's word, but its token report isn't trusted.
pub(crate) fn verified_unspents(
    listed: &[Unspent],
    script: &SpendableScript,
    verified: &[CursorUtxo],
    funding: &Funding<'_>,
) -> (Vec<Utxo>, Vec<RefusedUnspent>) {
    let Funding { params, txs, unsigned, later, heights, .. } = *funding;
    let mut coins = Vec::with_capacity(listed.len());
    let mut refused = Vec::new();
    let verified: HashMap<OutPoint, &CursorUtxo> =
        verified.iter().map(|coin| (coin.outpoint, coin)).collect();
    let mut seen: BTreeSet<OutPoint> = BTreeSet::new();
    for entry in listed {
        let outpoint = entry.outpoint;
        let height = if params.block_proof.is_some() {
            heights.get(&outpoint.txid).copied().flatten()
        } else {
            entry.height
        };
        let mut refuse = |refusal| refused.push(RefusedUnspent { outpoint, refusal });
        if !seen.insert(outpoint) {
            refuse(UnspentRefusal::Duplicate);
            continue;
        }
        if unsigned.get(&outpoint.txid).is_some_and(|mined| mined.is_none() || height.is_none()) {
            refuse(UnspentRefusal::Unsigned);
            continue;
        }
        if let Some(known) = verified.get(&outpoint) {
            if Amount::from(entry.value.to_sat()) == known.value {
                coins.push(
                    Utxo::new(outpoint, known.value, script.clone(), height, known.origin)
                        .holding_tokens(known.has_tokens),
                );
            } else {
                refuse(UnspentRefusal::WrongValue);
            }
            continue;
        }
        let Some(&tx) = txs.get(&outpoint.txid) else {
            if !later.contains(&outpoint.txid) {
                refuse(UnspentRefusal::NoFundingTransaction);
            }
            continue;
        };
        let Some(txout) = tx.output.get(outpoint.vout as usize) else {
            refuse(UnspentRefusal::NoSuchOutput);
            continue;
        };
        let locking = params.locking(txout.script_pubkey.as_script());
        if locking.script != script.script_pubkey() {
            refuse(UnspentRefusal::WrongScript);
            continue;
        }
        if txout.value != entry.value {
            refuse(UnspentRefusal::WrongValue);
            continue;
        }
        let origin = if tx.is_coinbase() {
            Origin::Coinbase
        } else if outpoint.vout > 0 && params.is_hogex(tx) {
            Origin::Pegout
        } else if funding.is_own(outpoint.txid, tx) {
            Origin::Own
        } else {
            Origin::Ordinary
        };
        let has_tokens =
            locking.has_tokens || (params.has_slp_tokens && slp::carries_tokens(tx, outpoint.vout));
        coins.push(
            Utxo::new(outpoint, value_of(txout), script.clone(), height, origin)
                .holding_tokens(has_tokens),
        );
    }
    coins.sort_by_key(Utxo::outpoint);
    (coins, refused)
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;
    use std::sync::LazyLock;

    use bitcoin::consensus::deserialize;
    use bitcoin::transaction::Version;
    use bitcoin::{ScriptBuf, WitnessProgram, WitnessVersion};
    use serde::Deserialize;

    use super::*;
    use crate::cursor::SyncCursor;
    use crate::fixtures::{BITCOIN, BITCOIN_CASH, FUNDED_SAT, LITECOIN, RECEIVED_SAT, received};
    use crate::test_util::{
        MINED_AT, TestKey, fixture_txid, tx_paying, tx_spending, tx_spending_each, units,
    };

    const SENT_SAT: u64 = 50_000;
    const CHANGE_SAT: u64 = 120_000;

    static SIGNED: BTreeMap<Txid, Option<u32>> = BTreeMap::new();
    static NOTHING_LATER: BTreeSet<Txid> = BTreeSet::new();
    static NO_HEIGHTS: LazyLock<HashMap<Txid, Option<u32>>> = LazyLock::new(HashMap::new);

    fn by_txid<'a>(
        txs: impl IntoIterator<Item = &'a Transaction>,
    ) -> BTreeMap<Txid, &'a Transaction> {
        txs.into_iter().map(|tx| (tx.compute_txid(), tx)).collect()
    }

    fn funding<'a>(
        txs: &'a BTreeMap<Txid, &'a Transaction>,
        prevouts: &'a PrevoutMap,
        ours: &'a TestKey,
    ) -> Funding<'a> {
        Funding {
            params: &BITCOIN,
            txs,
            prevouts,
            own_scripts: vec![ours.script().script_pubkey()],
            unsigned: &SIGNED,
            later: &NOTHING_LATER,
            heights: &NO_HEIGHTS,
        }
    }

    #[test]
    fn a_server_that_lies_about_an_unspent_entry_is_caught() {
        let received = received();
        let txid = received.payment.compute_txid();
        let txs = by_txid([&received.payment, &received.funding]);

        let honest = Unspent {
            outpoint: OutPoint { txid, vout: 0 },
            value: bitcoin::Amount::from_sat(RECEIVED_SAT),
            height: Some(MINED_AT),
        };
        let prevouts = PrevoutMap::index(txs.values().copied());
        let funding = funding(&txs, &prevouts, &received.ours);
        let (kept, refused) =
            verified_unspents(from_ref(&honest), received.ours.script(), &[], &funding);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].value(), units(RECEIVED_SAT));
        assert!(refused.is_empty());

        let inflated = Unspent { value: bitcoin::Amount::from_sat(5_000_000), ..honest };
        let no_such_output = Unspent { outpoint: OutPoint { txid, vout: 9 }, ..honest };
        let not_ours = Unspent {
            outpoint: OutPoint { txid: received.funding.compute_txid(), vout: 0 },
            ..honest
        };
        let unknown = Unspent { outpoint: OutPoint { txid: fixture_txid(99), vout: 0 }, ..honest };
        let (kept, refused) = verified_unspents(
            &[inflated, no_such_output, not_ours, unknown],
            received.ours.script(),
            &[],
            &funding,
        );
        assert!(kept.is_empty(), "no unverifiable coin may reach selection");
        let reasons: Vec<UnspentRefusal> = refused.iter().map(|entry| entry.refusal).collect();
        assert_eq!(
            reasons,
            vec![
                UnspentRefusal::WrongValue,
                UnspentRefusal::NoSuchOutput,
                UnspentRefusal::WrongScript,
                UnspentRefusal::NoFundingTransaction,
            ]
        );
    }

    /// From Electron Cash's `test_transaction.py`.
    #[test]
    fn a_listed_output_with_a_non_minimal_push_does_not_pay_the_address() {
        let hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let script_of = |text: String| ScriptBuf::from(hex::decode(text).unwrap());
        let ours = SpendableScript::new(script_of(format!("76a914{hash}88ac"))).unwrap();
        let paying = tx_paying(&[(script_of(format!("76a94c14{hash}88ac")), RECEIVED_SAT)]);
        let txid = paying.compute_txid();
        let listed = Unspent {
            outpoint: OutPoint { txid, vout: 0 },
            value: bitcoin::Amount::from_sat(RECEIVED_SAT),
            height: Some(MINED_AT),
        };
        let txs = by_txid([&paying]);
        let prevouts = PrevoutMap::default();
        let funding = Funding {
            params: &BITCOIN,
            txs: &txs,
            prevouts: &prevouts,
            own_scripts: vec![ours.script_pubkey()],
            unsigned: &SIGNED,
            later: &NOTHING_LATER,
            heights: &NO_HEIGHTS,
        };
        let (kept, refused) = verified_unspents(from_ref(&listed), &ours, &[], &funding);
        assert!(kept.is_empty());
        assert_eq!(refused[0].refusal, UnspentRefusal::WrongScript);
    }

    #[test]
    fn an_outpoint_listed_twice_is_counted_once() {
        let received = received();
        let txid = received.payment.compute_txid();
        let txs = by_txid([&received.payment]);

        let entry = Unspent {
            outpoint: OutPoint { txid, vout: 0 },
            value: bitcoin::Amount::from_sat(RECEIVED_SAT),
            height: Some(MINED_AT),
        };
        let prevouts = PrevoutMap::index(txs.values().copied());
        let (kept, refused) = verified_unspents(
            &[entry, entry],
            received.ours.script(),
            &[],
            &funding(&txs, &prevouts, &received.ours),
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(
            Utxo::total(&kept),
            units(RECEIVED_SAT),
            "the balance is the coin, not two of it"
        );
        assert_eq!(
            refused.iter().map(|entry| entry.refusal).collect::<Vec<UnspentRefusal>>(),
            vec![UnspentRefusal::Duplicate]
        );
    }

    #[test]
    fn the_funding_transaction_says_which_coins_wait_to_mature() {
        let received = received();
        let mut coinbase = tx_paying(&[(received.ours.script_pubkey(), RECEIVED_SAT)]);
        coinbase.input[0].previous_output = OutPoint::null();
        assert!(coinbase.is_coinbase());
        let program = WitnessProgram::new(WitnessVersion::V8, &[0x11; 32]).unwrap();
        let hogex = tx_paying(&[
            (ScriptBuf::new_witness_program(&program), FUNDED_SAT),
            (received.ours.script_pubkey(), RECEIVED_SAT),
        ]);
        let payment = received.payment.compute_txid();
        let txs = by_txid([&coinbase, &hogex, &received.payment]);
        let listed = |txid, vout| Unspent {
            outpoint: OutPoint { txid, vout },
            value: bitcoin::Amount::from_sat(RECEIVED_SAT),
            height: Some(MINED_AT),
        };

        let entries = [
            listed(coinbase.compute_txid(), 0),
            listed(hogex.compute_txid(), 1),
            listed(payment, 0),
        ];
        let prevouts = PrevoutMap::index(txs.values().copied());
        for (params, pegged_out) in [(&*LITECOIN, Origin::Pegout), (&*BITCOIN, Origin::Ordinary)] {
            let funding = Funding { params, ..funding(&txs, &prevouts, &received.ours) };
            let (kept, refused) =
                verified_unspents(&entries, received.ours.script(), &[], &funding);
            assert!(refused.is_empty(), "{refused:?}");
            let origin_of =
                |txid| kept.iter().find(|coin| coin.outpoint().txid == txid).map(Utxo::origin);
            assert_eq!(origin_of(coinbase.compute_txid()), Some(Origin::Coinbase));
            assert_eq!(origin_of(hogex.compute_txid()), Some(pegged_out));
            assert_eq!(origin_of(payment), Some(Origin::Ordinary));
        }
    }

    /// A forged one an older version stored is in the cursor, so knowing a coin doesn't help it.
    #[test]
    fn a_coin_the_wallet_never_signed_for_counts_only_while_it_is_called_mined_and_is_not_own() {
        let received = received();
        let change = [(received.ours.script_pubkey(), CHANGE_SAT)];
        let forged = tx_spending(&received.payment, 0, &change);
        let txid = forged.compute_txid();
        let txs = by_txid([&forged]);
        let prevouts = PrevoutMap::index([&received.payment]);
        let outpoint = OutPoint { txid, vout: 0 };
        let value = bitcoin::Amount::from_sat(CHANGE_SAT);
        let known = CursorUtxo {
            outpoint,
            value: units(CHANGE_SAT),
            height: None,
            origin: Origin::Own,
            has_tokens: false,
        };
        for (in_history, height) in [(None, None), (None, Some(MINED_AT)), (Some(MINED_AT), None)] {
            let unsigned = BTreeMap::from([(txid, in_history)]);
            let funding =
                Funding { unsigned: &unsigned, ..funding(&txs, &prevouts, &received.ours) };
            for verified in [&[][..], from_ref(&known)] {
                let listed = Unspent { outpoint, value, height };
                let (kept, refused) = verified_unspents(
                    from_ref(&listed),
                    received.ours.script(),
                    verified,
                    &funding,
                );
                assert!(kept.is_empty(), "{in_history:?} {height:?}");
                assert_eq!(refused[0].refusal, UnspentRefusal::Unsigned);
            }
        }

        let unsigned = BTreeMap::from([(txid, Some(MINED_AT))]);
        let funding = Funding { unsigned: &unsigned, ..funding(&txs, &prevouts, &received.ours) };
        let listed = Unspent { outpoint, value, height: Some(MINED_AT) };
        let (kept, _) = verified_unspents(from_ref(&listed), received.ours.script(), &[], &funding);
        assert_eq!(kept[0].origin(), Origin::Ordinary, "a reorg would leave it untrusted");
    }

    const TOKEN_TRANSACTION: &str =
        include_str!("../tests/vectors/bitcoin_cash/token_transaction.json");

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct TokenTransaction {
        tx: String,
        token_vout: u32,
        value: u64,
        locking_script: String,
    }

    #[test]
    fn a_mainnet_token_coin_is_counted_and_held_back_from_spending() {
        let file: TokenTransaction = serde_json::from_str(TOKEN_TRANSACTION).unwrap();
        let tx: Transaction = deserialize(&hex::decode(&file.tx).unwrap()).unwrap();
        let txid = tx.compute_txid();
        let script =
            SpendableScript::new(ScriptBuf::from(hex::decode(&file.locking_script).unwrap()))
                .unwrap();
        let listed = Unspent {
            outpoint: OutPoint { txid, vout: file.token_vout },
            value: bitcoin::Amount::from_sat(file.value),
            height: Some(971_424),
        };
        let txs = by_txid([&tx]);
        let prevouts = PrevoutMap::default();
        let own_scripts = vec![script.script_pubkey()];

        let on_bitcoin_cash = Funding {
            params: &BITCOIN_CASH,
            txs: &txs,
            prevouts: &prevouts,
            own_scripts: own_scripts.clone(),
            unsigned: &SIGNED,
            later: &NOTHING_LATER,
            heights: &NO_HEIGHTS,
        };
        let (kept, refused) = verified_unspents(from_ref(&listed), &script, &[], &on_bitcoin_cash);
        assert!(refused.is_empty(), "{refused:?}");
        let coin = &kept[0];
        assert!(coin.has_tokens());
        assert_eq!(coin.value(), units(file.value));
        assert!(!coin.is_selectable(&BITCOIN_CASH, 980_000), "tokens are never spent");

        let cursor = SyncCursor::new(&kept, &[], Vec::new());
        let back = SyncCursor::decode(&cursor.encode()).expect("it decodes");
        assert_eq!(back.restore(&script), kept, "the flag survives a restart");
        let known = back.coins().to_vec();
        let (again, _) = verified_unspents(from_ref(&listed), &script, &known, &on_bitcoin_cash);
        assert_eq!(again, kept, "a coin an earlier pass verified keeps its flag");

        let on_bitcoin = Funding { params: &BITCOIN, ..on_bitcoin_cash };
        let (kept, refused) = verified_unspents(from_ref(&listed), &script, &[], &on_bitcoin);
        assert!(kept.is_empty());
        assert_eq!(
            refused.iter().map(|entry| entry.refusal).collect::<Vec<_>>(),
            [UnspentRefusal::WrongScript]
        );
    }

    const SLP_TRANSACTIONS: &str =
        include_str!("../tests/vectors/bitcoin_cash/slp_transactions.json");

    #[derive(Deserialize)]
    struct SlpTransactions {
        transactions: Vec<SlpTransaction>,
    }

    #[derive(Deserialize)]
    struct SlpTransaction {
        txid: String,
        tx: String,
    }

    #[test]
    fn a_mainnet_slp_output_is_held_and_the_change_beside_it_is_not() {
        let file: SlpTransactions = serde_json::from_str(SLP_TRANSACTIONS).unwrap();
        let send = file
            .transactions
            .iter()
            .find(|case| case.txid.starts_with("90b5bce5"))
            .expect("the SPICE send");
        let tx: Transaction = deserialize(&hex::decode(&send.tx).unwrap()).unwrap();
        let txid = tx.compute_txid();
        let script = SpendableScript::new(tx.output[2].script_pubkey.clone()).unwrap();
        assert_eq!(
            tx.output[3].script_pubkey.as_script(),
            script.script_pubkey(),
            "both pay one address"
        );
        let listed: Vec<Unspent> = [2u32, 3]
            .into_iter()
            .map(|vout| Unspent {
                outpoint: OutPoint { txid, vout },
                value: tx.output[vout as usize].value,
                height: Some(600_000),
            })
            .collect();
        let txs = by_txid([&tx]);
        let prevouts = PrevoutMap::default();
        let on_bitcoin_cash = Funding {
            params: &BITCOIN_CASH,
            txs: &txs,
            prevouts: &prevouts,
            own_scripts: vec![script.script_pubkey()],
            unsigned: &SIGNED,
            later: &NOTHING_LATER,
            heights: &NO_HEIGHTS,
        };

        let (kept, refused) = verified_unspents(&listed, &script, &[], &on_bitcoin_cash);
        assert!(refused.is_empty(), "{refused:?}");
        let held: Vec<(u32, bool)> =
            kept.iter().map(|coin| (coin.outpoint().vout, coin.has_tokens())).collect();
        assert_eq!(held, [(2, true), (3, false)]);
        assert_eq!(Utxo::total(&kept), units(546 + 699_093), "both count");
        assert!(
            kept.iter().all(|coin| coin.is_selectable(&BITCOIN_CASH, 700_000) != coin.has_tokens())
        );

        let cursor = SyncCursor::new(&kept, &[], Vec::new());
        let back = SyncCursor::decode(&cursor.encode()).expect("it decodes");
        assert_eq!(back.restore(&script), kept, "the flag survives a restart");

        let without_slp = UtxoParams { has_slp_tokens: false, ..*BITCOIN_CASH };
        let plain = Funding { params: &without_slp, ..on_bitcoin_cash };
        let (kept, _) = verified_unspents(&listed, &script, &[], &plain);
        assert!(kept.iter().all(|coin| !coin.has_tokens()));
    }

    /// BIP-431 lets only another version 3 transaction spend its outputs before it confirms.
    #[test]
    fn bug_unconfirmed_change_of_a_version_3_transaction_is_not_trusted() {
        let received = received();
        for (version, is_trusted) in [(Version::TWO, true), (Version::non_standard(3), false)] {
            let outputs = [(received.ours.script_pubkey(), CHANGE_SAT)];
            let change = Transaction { version, ..tx_spending(&received.payment, 0, &outputs) };
            let txs = by_txid([&received.funding, &received.payment, &change]);
            let prevouts = PrevoutMap::index(txs.values().copied());
            let outpoint = OutPoint { txid: change.compute_txid(), vout: 0 };
            for height in [None, Some(MINED_AT)] {
                let value = bitcoin::Amount::from_sat(CHANGE_SAT);
                let (kept, _) = verified_unspents(
                    &[Unspent { outpoint, value, height }],
                    received.ours.script(),
                    &[],
                    &funding(&txs, &prevouts, &received.ours),
                );
                assert_eq!(kept[0].is_trusted(), is_trusted || height.is_some(), "{version}");
            }
        }
    }

    #[test]
    fn only_a_transaction_spending_the_wallets_own_coins_makes_trusted_change() {
        let received = received();
        let change = tx_spending(
            &received.payment,
            0,
            &[
                (received.theirs.script_pubkey(), SENT_SAT),
                (received.ours.script_pubkey(), CHANGE_SAT),
            ],
        );
        let txs = by_txid([&received.funding, &received.payment, &change]);
        let prevouts = PrevoutMap::index(txs.values().copied());
        let listed = |txid, vout, value| Unspent {
            outpoint: OutPoint { txid, vout },
            value: bitcoin::Amount::from_sat(value),
            height: None,
        };
        let (kept, refused) = verified_unspents(
            &[
                listed(received.payment.compute_txid(), 0, RECEIVED_SAT),
                listed(change.compute_txid(), 1, CHANGE_SAT),
            ],
            received.ours.script(),
            &[],
            &funding(&txs, &prevouts, &received.ours),
        );
        assert!(refused.is_empty(), "{refused:?}");
        let origin_of =
            |txid| kept.iter().find(|coin| coin.outpoint().txid == txid).map(Utxo::origin);
        assert_eq!(origin_of(received.payment.compute_txid()), Some(Origin::Ordinary));
        assert_eq!(origin_of(change.compute_txid()), Some(Origin::Own));
        assert_eq!(kept.iter().filter(|coin| coin.is_trusted()).count(), 1);

        let from_nothing = tx_spending_each(&[], &[(received.ours.script_pubkey(), CHANGE_SAT)]);
        let txid = from_nothing.compute_txid();
        let forged = by_txid([&from_nothing]);
        let (kept, _) = verified_unspents(
            &[listed(txid, 0, CHANGE_SAT)],
            received.ours.script(),
            &[],
            &funding(&forged, &prevouts, &received.ours),
        );
        assert_eq!(kept[0].origin(), Origin::Ordinary, "it spends none of the wallet's coins");

        let unread = PrevoutMap::index([&change]);
        let (kept, _) = verified_unspents(
            &[listed(change.compute_txid(), 1, CHANGE_SAT)],
            received.ours.script(),
            &[],
            &funding(&txs, &unread, &received.ours),
        );
        assert_eq!(kept[0].origin(), Origin::Ordinary);
    }
}
