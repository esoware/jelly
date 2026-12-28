use std::collections::HashMap;

use bitcoin::{Script, Transaction, Txid};
use jelly_core::{Amount, AssetId, TxDirection, TxRecord, TxSource};

use crate::params::{BumpMethod, UtxoParams};
use crate::prevout::PrevoutMap;
use crate::utxo::{sum, value_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Confirmed {
    pub(crate) height: u32,
    pub(crate) unix_seconds: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TxSummary {
    direction: TxDirection,
    amount: Amount,
    /// The whole transaction's.
    fee: Option<Amount>,
    paid_fee: Option<Amount>,
    counterparty: Option<String>,
}

/// Each record is what its address lost or gained.
///
/// The fee goes to the owner of the wallet's first input, so the records add up to what
/// left the wallet. A payment from a stranger leaves no fee to the wallet at all.
fn summarize(
    params: &UtxoParams,
    tx: &Transaction,
    script_pubkey: &Script,
    own_scripts: &[&Script],
    prevouts: &PrevoutMap,
) -> TxSummary {
    let mut ours_in = Amount::ZERO;
    let mut sender = None;
    let mut payer: Option<&Script> = None;
    let mut has_other_payer = false;
    let mut has_stranger = false;
    // It spends the last one's first output and the peg-ins, whose addresses nobody has keys for.
    let is_hogex = params.is_hogex(tx);

    for previous in tx.input.iter().filter_map(|txin| prevouts.get(txin.previous_output)) {
        let locking = params.locking(previous.script_pubkey.as_script()).script;
        if locking == script_pubkey {
            ours_in = sum([ours_in, value_of(previous)]);
        } else if sender.is_none() && !is_hogex {
            sender = params.address_of(previous.script_pubkey.as_script());
        }
        if own_scripts.contains(&locking) {
            payer.get_or_insert(locking);
            has_other_payer |= locking != script_pubkey;
        } else {
            has_stranger = true;
        }
    }

    let mut ours_out = Amount::ZERO;
    let mut to_others = Amount::ZERO;
    let mut recipient = None;
    let mut stranger = None;
    for txout in &tx.output {
        let value = value_of(txout);
        let locking = params.locking(txout.script_pubkey.as_script()).script;
        if locking == script_pubkey {
            ours_out = sum([ours_out, value]);
        } else {
            to_others = sum([to_others, value]);
            if recipient.is_none() {
                recipient = params.address_of(txout.script_pubkey.as_script());
            }
            if stranger.is_none() && !own_scripts.contains(&locking) {
                stranger = params.address_of(txout.script_pubkey.as_script());
            }
        }
    }

    let fee = prevouts.fee_of(tx);
    // Strangers who fund a transaction with this wallet split its fee in a way it doesn't say,
    // so the wallet's share stays inside the amount.
    let is_shared = has_stranger && payer.is_some();
    let paid_fee = fee.filter(|_| payer == Some(script_pubkey) && !is_shared);
    let paid = stranger.or(recipient);

    let (direction, amount, counterparty) = if ours_in.is_zero() {
        (TxDirection::Incoming, ours_out, sender)
    } else if !has_other_payer && !is_shared {
        if to_others.is_zero() {
            (TxDirection::SelfTransfer, ours_out, None)
        } else {
            (TxDirection::Outgoing, to_others, paid)
        }
    } else {
        let cost = sum([ours_out, paid_fee.unwrap_or(Amount::ZERO)]);
        match ours_in.checked_sub(cost) {
            Some(lost) if !lost.is_zero() => (TxDirection::Outgoing, lost, paid),
            Some(_) => (TxDirection::SelfTransfer, ours_out, None),
            None => (TxDirection::Incoming, cost.saturating_sub(ours_in), sender),
        }
    };

    TxSummary { direction, amount, fee, paid_fee, counterparty }
}

/// Whether it only pays the wallet's own coins back, in one output to the address the first came
/// from. A child built to speed up a send does.
fn can_be_speed_up(
    params: &UtxoParams,
    tx: &Transaction,
    own_scripts: &[&Script],
    prevouts: &PrevoutMap,
) -> bool {
    let [output] = tx.output.as_slice() else { return false };
    let owners: Option<Vec<&Script>> = tx
        .input
        .iter()
        .map(|txin| {
            let previous = prevouts.get(txin.previous_output)?;
            Some(params.locking(previous.script_pubkey.as_script()).script)
        })
        .collect();
    owners.is_some_and(|owners| {
        owners.first() == Some(&params.locking(output.script_pubkey.as_script()).script)
            && owners.iter().all(|owner| own_scripts.contains(owner))
    })
}

/// A parent mined in the same block counts, since only a child of an unconfirmed parent
/// can share its block. A child built to speed up a send spends that send's change first.
fn unconfirmed_parent(
    tx: &Transaction,
    confirmed: Option<Confirmed>,
    heights: &HashMap<Txid, Option<u32>>,
) -> Option<Txid> {
    let parent = tx.input.first()?.previous_output.txid;
    let parent_height = *heights.get(&parent)?;
    (parent_height.is_none() || parent_height == confirmed.map(|at| at.height)).then_some(parent)
}

pub(crate) struct Viewpoint<'a> {
    pub(crate) address_id: i64,
    pub(crate) script_pubkey: &'a Script,
    pub(crate) own_scripts: &'a [&'a Script],
    pub(crate) heights: &'a HashMap<Txid, Option<u32>>,
}

/// Also returns the whole transaction's fee, which only the address that paid it records.
pub(crate) fn tx_record(
    params: &UtxoParams,
    viewpoint: &Viewpoint<'_>,
    tx: &Transaction,
    prevouts: &PrevoutMap,
    confirmed: Option<Confirmed>,
    tip_height: u32,
) -> (TxRecord, Option<Amount>) {
    let Viewpoint { address_id, script_pubkey, own_scripts, heights } = *viewpoint;
    let summary = summarize(params, tx, script_pubkey, own_scripts, prevouts);
    // Where Jelly replaces instead, one like that is a cancel.
    let can_be_speed_up = params.bump_method == Some(BumpMethod::ChildPaysForParent)
        && can_be_speed_up(params, tx, own_scripts, prevouts);
    let parent = if can_be_speed_up { unconfirmed_parent(tx, confirmed, heights) } else { None };
    let (direction, amount) = match parent {
        Some(_) => (TxDirection::SelfTransfer, Amount::ZERO),
        None => (summary.direction, summary.amount),
    };
    let mut builder = TxRecord::builder(
        AssetId::Native(params.chain),
        address_id,
        params.txid(tx.compute_txid()),
        direction,
        amount,
    )
    .source(TxSource::Whole);
    if !can_be_speed_up {
        builder = builder.not_a_speed_up();
    }
    if let Some(parent) = parent {
        builder = builder.pays_for(params.txid(parent));
    }
    if let Some(fee) = summary.paid_fee {
        builder = builder.fee(fee);
    }
    if let Some(counterparty) = summary.counterparty {
        builder = builder.counterparty(counterparty);
    }
    if let Some(at) = confirmed {
        builder =
            builder.confirmed_at(u64::from(at.height), at.unix_seconds, u64::from(tip_height));
    }
    (builder.build(), summary.fee)
}

#[cfg(test)]
mod tests {
    use bitcoin::{OutPoint, ScriptBuf};
    use jelly_core::ScriptKind;

    use super::*;
    use crate::fixtures::{BITCOIN, BITCOIN_CASH, LITECOIN};
    use crate::test_util::{
        TestKey, test_key, tx_paying, tx_spending, tx_spending_each, units, with_tokens,
    };

    fn pooled(
        funded: &[(&TestKey, u64)],
        outputs: &[(ScriptBuf, u64)],
    ) -> (Transaction, PrevoutMap) {
        let paying: Vec<(ScriptBuf, u64)> =
            funded.iter().map(|(key, value)| (key.script_pubkey(), *value)).collect();
        let funding = tx_paying(&paying);
        let spent: Vec<OutPoint> = (0u32..)
            .take(funded.len())
            .map(|vout| OutPoint { txid: funding.compute_txid(), vout })
            .collect();
        (tx_spending_each(&spent, outputs), PrevoutMap::index([&funding]))
    }

    fn of(
        params: &UtxoParams,
        tx: &Transaction,
        prevouts: &PrevoutMap,
        key: &TestKey,
        own: &[&TestKey],
    ) -> TxSummary {
        let scripts: Vec<ScriptBuf> = own.iter().map(|key| key.script_pubkey()).collect();
        let scripts: Vec<&Script> = scripts.iter().map(ScriptBuf::as_script).collect();
        summarize(params, tx, key.script_pubkey().as_script(), &scripts, prevouts)
    }

    #[test]
    fn the_records_of_a_pooled_send_add_up_to_the_payment() {
        let first = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let second = test_key(&BITCOIN, ScriptKind::P2tr, 3);
        let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 2);
        let (tx, prevouts) = pooled(
            &[(&first, 60_000), (&second, 70_000)],
            &[(theirs.script_pubkey(), 120_000), (first.script_pubkey(), 9_000)],
        );
        let own = [&first, &second];
        let paid = of(&BITCOIN, &tx, &prevouts, &first, &own);
        let joined = of(&BITCOIN, &tx, &prevouts, &second, &own);
        assert_eq!(
            (paid.direction, paid.amount, paid.fee),
            (TxDirection::Outgoing, units(50_000), Some(units(1_000)))
        );
        assert_eq!((joined.direction, joined.amount), (TxDirection::Outgoing, units(70_000)));
        assert_eq!(sum([paid.amount, joined.amount]), units(120_000));
        for summary in [&paid, &joined] {
            assert_eq!(summary.counterparty.as_deref(), Some(theirs.address()));
        }
    }

    #[test]
    fn a_transaction_strangers_also_fund_records_only_this_wallets_share() {
        let ours = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let stranger = test_key(&BITCOIN, ScriptKind::P2wpkh, 2);
        let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 3);
        let of_ours = |outputs: &[(ScriptBuf, u64)]| {
            let (tx, prevouts) = pooled(&[(&ours, 10_000), (&stranger, 90_000)], outputs);
            of(&BITCOIN, &tx, &prevouts, &ours, &[&ours])
        };
        let paid = of_ours(&[(theirs.script_pubkey(), 92_000), (ours.script_pubkey(), 3_000)]);
        assert_eq!(
            (paid.direction, paid.amount, paid.paid_fee),
            (TxDirection::Outgoing, units(7_000), None)
        );
        assert_eq!(paid.fee, Some(units(5_000)), "a replacement still has to outbid all of it");
        let gained = of_ours(&[(theirs.script_pubkey(), 64_000), (ours.script_pubkey(), 35_000)]);
        assert_eq!((gained.direction, gained.amount), (TxDirection::Incoming, units(25_000)));
        assert_eq!(gained.counterparty.as_deref(), Some(stranger.address()));
    }

    #[test]
    fn a_pooled_address_that_gains_on_balance_records_what_it_gained() {
        let first = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let second = test_key(&BITCOIN, ScriptKind::P2pkh, 4);
        let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 2);
        let (tx, prevouts) = pooled(
            &[(&first, 10_000), (&second, 200_000)],
            &[(theirs.script_pubkey(), 100_000), (first.script_pubkey(), 109_000)],
        );
        let own = [&first, &second];
        let gained = of(&BITCOIN, &tx, &prevouts, &first, &own);
        assert_eq!((gained.direction, gained.amount), (TxDirection::Incoming, units(100_000)));
        let lost = of(&BITCOIN, &tx, &prevouts, &second, &own);
        assert_eq!((lost.direction, lost.amount), (TxDirection::Outgoing, units(200_000)));
        assert_eq!(lost.amount.checked_sub(gained.amount), Some(units(100_000)));
    }

    #[test]
    fn change_to_another_of_our_addresses_is_its_income() {
        let change = test_key(&BITCOIN, ScriptKind::P2wpkh, 1);
        let spender = test_key(&BITCOIN, ScriptKind::P2pkh, 4);
        let theirs = test_key(&BITCOIN, ScriptKind::P2wpkh, 2);
        let (tx, prevouts) = pooled(
            &[(&spender, 130_000)],
            &[(change.script_pubkey(), 9_000), (theirs.script_pubkey(), 120_000)],
        );
        let own = [&change, &spender];
        let sent = of(&BITCOIN, &tx, &prevouts, &spender, &own);
        assert_eq!((sent.direction, sent.amount), (TxDirection::Outgoing, units(129_000)));
        assert_eq!(sent.counterparty.as_deref(), Some(theirs.address()));
        let received = of(&BITCOIN, &tx, &prevouts, &change, &own);
        assert_eq!((received.direction, received.amount), (TxDirection::Incoming, units(9_000)));
        assert_eq!(sent.amount.checked_sub(received.amount), Some(units(120_000)));
    }

    /// What the first of `own` records.
    fn child_record(
        params: &UtxoParams,
        child: &Transaction,
        prevouts: &PrevoutMap,
        own: &[&TestKey],
        parent_height: Option<u32>,
    ) -> TxRecord {
        let scripts: Vec<ScriptBuf> = own.iter().map(|key| key.script_pubkey()).collect();
        let own_scripts: Vec<&Script> = scripts.iter().map(ScriptBuf::as_script).collect();
        let viewpoint = Viewpoint {
            address_id: 7,
            script_pubkey: own_scripts[0],
            own_scripts: &own_scripts,
            heights: &HashMap::from([(child.input[0].previous_output.txid, parent_height)]),
        };
        let at = Confirmed { height: 102, unix_seconds: None };
        let (record, _) = tx_record(params, &viewpoint, child, prevouts, Some(at), 110);
        record
    }

    #[test]
    fn only_a_transaction_that_moves_something_rules_a_speed_up_out() {
        let first = test_key(&LITECOIN, ScriptKind::P2wpkh, 1);
        let second = test_key(&LITECOIN, ScriptKind::P2wpkh, 2);
        let (child, prevouts) =
            pooled(&[(&first, 60_000), (&second, 40_000)], &[(first.script_pubkey(), 99_000)]);
        let parent = child.input[0].previous_output.txid;
        let read = |own: &[&TestKey], parent_height: Option<u32>| {
            child_record(&LITECOIN, &child, &prevouts, own, parent_height)
        };
        let sped_up = read(&[&first, &second], Some(102));
        assert_eq!(sped_up.pays_for, Some(LITECOIN.txid(parent)));
        assert!(sped_up.can_be_speed_up);

        let apart = read(&[&first, &second], Some(100));
        assert_eq!(apart.pays_for, None);
        assert!(apart.can_be_speed_up, "its parent may have confirmed since");

        for deleted_the_other in [&first, &second] {
            let record = read(&[deleted_the_other], Some(102));
            assert_eq!((record.pays_for, record.can_be_speed_up), (None, false));
            assert!(!record.amount.is_zero(), "it is a payment");
        }
    }

    #[test]
    fn bug_combining_coins_is_no_speed_up_on_a_chain_that_has_none() {
        for params in [&BITCOIN, &BITCOIN_CASH] {
            let ours = test_key(params, ScriptKind::P2pkh, 1);
            let (combined, prevouts) =
                pooled(&[(&ours, 60_000), (&ours, 40_000)], &[(ours.script_pubkey(), 99_000)]);
            for parent_height in [None, Some(102)] {
                let record = child_record(params, &combined, &prevouts, &[&ours], parent_height);
                assert_eq!(
                    (record.direction, record.amount, record.pays_for, record.can_be_speed_up),
                    (TxDirection::SelfTransfer, units(99_000), None, false)
                );
                assert_eq!(record.fee, Some(units(1_000)));
            }
        }
    }

    #[test]
    fn bug_a_transfer_to_another_own_address_is_never_recorded_as_a_speed_up() {
        let from = test_key(&LITECOIN, ScriptKind::P2wpkh, 1);
        let to = test_key(&LITECOIN, ScriptKind::P2wpkh, 2);
        let (transfer, prevouts) = pooled(&[(&from, 60_000)], &[(to.script_pubkey(), 59_000)]);
        for (own, direction) in
            [([&from, &to], TxDirection::Outgoing), ([&to, &from], TxDirection::Incoming)]
        {
            for parent_height in [None, Some(102)] {
                let record = child_record(&LITECOIN, &transfer, &prevouts, &own, parent_height);
                assert_eq!(
                    (record.direction, record.amount, record.pays_for, record.can_be_speed_up),
                    (direction, units(59_000), None, false),
                    "it moves its amount, whatever its first coin's parent waits for"
                );
            }
        }
    }

    #[test]
    fn the_coins_riding_with_tokens_are_counted_and_the_sender_is_named() {
        let ours = test_key(&BITCOIN_CASH, ScriptKind::P2pkh, 1);
        let theirs = test_key(&BITCOIN_CASH, ScriptKind::P2pkh, 2);
        let funding = tx_paying(&[(with_tokens(&theirs.script_pubkey()), 5_000)]);
        let payment = tx_spending(
            &funding,
            0,
            &[(with_tokens(&ours.script_pubkey()), 800), (theirs.script_pubkey(), 3_000)],
        );
        let prevouts = PrevoutMap::index([&funding]);
        let own = [ours.script_pubkey()];
        let own: Vec<&Script> = own.iter().map(ScriptBuf::as_script).collect();
        let summary =
            summarize(&BITCOIN_CASH, &payment, ours.script_pubkey().as_script(), &own, &prevouts);
        assert_eq!(summary.direction, TxDirection::Incoming);
        assert_eq!(summary.amount, units(800));
        assert_eq!(summary.fee, Some(units(1_200)));
        assert_eq!(summary.counterparty.as_deref(), Some(theirs.address()));

        let spend = tx_spending(&payment, 0, &[(with_tokens(&theirs.script_pubkey()), 700)]);
        let prevouts = PrevoutMap::index([&payment]);
        let summary =
            summarize(&BITCOIN_CASH, &spend, ours.script_pubkey().as_script(), &own, &prevouts);
        assert_eq!(summary.direction, TxDirection::Outgoing);
        assert_eq!(summary.amount, units(700));
        assert_eq!(summary.counterparty.as_deref(), Some(theirs.address()));

        let on_bitcoin =
            summarize(&BITCOIN, &payment, ours.script_pubkey().as_script(), &own, &prevouts);
        assert_eq!(on_bitcoin.amount, Amount::ZERO);
    }
}
