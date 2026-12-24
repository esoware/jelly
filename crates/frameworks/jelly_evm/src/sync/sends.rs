use std::collections::{BTreeMap, BTreeSet};

use alloy::primitives::{Address, B256};
use jelly_core::{
    AssetId, TxConfirmation, TxId, TxRecord, TxRetraction, WalletEvent, confirmations,
};

use super::balances::Explained;
use super::{PassInputs, TARGET, name_placeholder};
use crate::client::{Place, Recheck, Sighting};
use crate::cursor::ScanCursor;
use crate::error::EvmError;
use crate::ledger::{InFlight, Observation, Tracked};
use crate::params::EvmParams;
use crate::rpc::{Execution, Landing, Receipt};
use crate::watched::{Watched, address_of};
use crate::{record, sent_set};

/// Every node still finds a transaction this recent. Past it, silence may only mean that the
/// node forgot, as 48 Club's does within ten days on BNB Smart Chain.
const FOUND_FOR_SECS: u64 = 3_600;

const fn found_for_blocks(params: &EvmParams) -> u64 {
    FOUND_FOR_SECS * 1_000 / params.block_millis
}

/// The depth past which reth's full node keeps a transaction but not its receipt.
const RECEIPT_BLOCKS: u32 = 10_064;

fn spent_by(tracked: &Tracked, receipt: &Receipt) -> Explained {
    let Some(fee) = receipt.fee_wei() else { return Explained::Wholly };
    let value = match receipt.execution() {
        Execution::Unknown => return Explained::Wholly,
        Execution::Reverted => 0,
        Execution::Succeeded => {
            let is_native = matches!(tracked.asset, AssetId::Native(_));
            if is_native && tracked.to != tracked.from { tracked.amount.base_units() } else { 0 }
        }
    };
    fee.checked_add(value).map_or(Explained::Wholly, Explained::Spent)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Spend {
    pub(super) address_id: i64,
    pub(super) nonce: u64,
    pub(super) spent: Option<Explained>,
}

/// Coin one of the wallet's own sends moved to another of its addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Credit {
    pub(super) address_id: i64,
    pub(super) wei: u128,
    txid: TxId,
}

#[derive(Debug, Default)]
pub(super) struct Polled {
    pub(super) spends: Vec<Spend>,
    pub(super) credits: Vec<Credit>,
}

/// A settlement stays persisted until a loaded cursor's checkpoint covers its record and the
/// cursor's native nonce includes its spend.
///
/// The event queue accepting a record doesn't mean it's stored, and a balance read can lag the node
/// that gave the receipt.
pub(super) async fn poll_sends(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    tip: u64,
    cursors: &mut BTreeMap<i64, ScanCursor>,
) -> Result<Polled, EvmError> {
    let mut changed = BTreeSet::new();
    let recovery = {
        let mut ledger = inputs.ledger.lock();
        let owners: BTreeSet<Address> =
            ledger.settlements().iter().map(|entry| entry.tracked.from).collect();
        for owner in owners {
            let committed = address_of(watched, owner).and_then(|id| cursors.get(&id));
            if let Some(cursor) = committed
                && ledger.acknowledge(owner, cursor.settled_through, cursor.native_nonce)
            {
                changed.insert(owner);
            }
        }
        ledger.settlements().to_vec()
    };
    let mut recovered_spends = Vec::new();
    for entry in recovery {
        changed.insert(entry.tracked.from);
        let Some(address_id) = address_of(watched, entry.tracked.from) else { continue };
        let cursor = cursors.entry(address_id).or_default();
        if cursor.settled_through < entry.checkpoint {
            let mut record = match &entry.receipt {
                Some(receipt) => record::of_receipt(&entry.tracked, address_id, receipt, tip),
                None => record::of_replaced(&entry.tracked, address_id, entry.txid),
            };
            cursor.claim(entry.tracked.from, &mut record);
            inputs.events.emit(WalletEvent::TxDetected(record)).await;
            if entry.receipt.as_ref().is_none_or(has_reverted)
                && let Some(retraction) = income_retraction(watched, &entry.tracked, entry.txid)
            {
                inputs.events.emit(WalletEvent::TxRetracted(retraction)).await;
            }
        }
        if let Some(receipt) = &entry.receipt {
            recovered_spends.push(Spend {
                address_id,
                nonce: entry.tracked.nonce,
                spent: Some(spent_by(&entry.tracked, receipt)),
            });
        }
    }
    let in_flight = inputs.ledger.lock().watching();
    let txids: Vec<B256> = in_flight.iter().map(|entry| entry.txid).collect();
    let mut receipts = inputs.client.receipts(&txids).await?;
    let recheck = recheck(inputs, &in_flight, &receipts, tip).await;
    if let Some(found) = &recheck {
        for (entry, receipt) in in_flight.iter().zip(&mut receipts) {
            if let Some(Sighting { has_receipt: false, place: Place::Block(landing), .. }) =
                found.sighting(entry.txid)
                && confirmations(Some(landing.height), tip) > RECEIPT_BLOCKS
            {
                *receipt = Some(Receipt::unstated(entry.txid, landing));
            }
        }
    }

    let Verdicts {
        spends,
        mut credits,
        mut touched,
        records,
        retractions,
        dropped,
        depths,
        landings,
        replaced,
        retired,
        resends,
        unmined,
    } = judge(inputs, watched, &in_flight, &receipts, recheck.as_ref(), tip);
    for mut record in records {
        name_placeholder(cursors, watched, &mut record);
        // The placeholder it names is a change a judged balance already holds.
        if record.replaces.is_some() {
            credits.retain(|credit| {
                credit.address_id != record.address_id || credit.txid != record.txid
            });
        }
        inputs.events.emit(WalletEvent::TxDetected(record)).await;
    }
    for retraction in retractions {
        inputs.events.emit(WalletEvent::TxRetracted(retraction)).await;
    }
    for txid in dropped {
        inputs.events.emit(WalletEvent::TxDropped(txid)).await;
    }
    for depth in depths {
        inputs.events.emit(WalletEvent::TxConfirmed(depth)).await;
    }
    resend(inputs, &resends).await;
    {
        let mut ledger = inputs.ledger.lock();
        for (txid, landing) in landings {
            ledger.land(txid, landing);
        }
        if let Some(found) = &recheck {
            let step_blocks = found_for_blocks(inputs.params) / 4;
            touched.extend(
                unmined
                    .into_iter()
                    .filter_map(|txid| ledger.mark_unmined(txid, found.at_block, step_blocks)),
            );
        }
        for (txid, receipt) in retired
            .into_iter()
            .map(|(txid, receipt)| (txid, Some(receipt)))
            .chain(replaced.into_iter().map(|txid| (txid, None)))
        {
            let Some(tracked) = ledger.entry(txid) else { continue };
            let Some(address_id) = address_of(watched, tracked.from) else { continue };
            let committed = cursors.get(&address_id).map_or(0, |cursor| cursor.settled_through);
            ledger.retire(txid, receipt, committed)?;
        }
        for entry in ledger.settlements() {
            if let Some(address_id) = address_of(watched, entry.tracked.from) {
                let cursor = cursors.entry(address_id).or_default();
                cursor.settled_through = cursor.settled_through.max(entry.checkpoint);
            }
        }
    }
    changed.extend(touched);
    for owner in changed {
        sent_set::store(inputs.cursors, inputs.ledger, inputs.writing, watched, owner).await?;
    }
    recovered_spends.extend(spends);
    Ok(Polled { spends: recovered_spends, credits })
}

/// Reads nonces at the confirmation depth, so a nonce counts as taken only where a
/// receipt would have retired the send that took it.
async fn recheck(
    inputs: &PassInputs<'_>,
    in_flight: &[InFlight],
    receipts: &[Option<Receipt>],
    tip: u64,
) -> Option<Recheck> {
    let unresolved: Vec<InFlight> = in_flight
        .iter()
        .zip(receipts)
        .filter(|(_, receipt)| receipt.as_ref().and_then(Receipt::landing).is_none())
        .map(|(entry, _)| *entry)
        .collect();
    if unresolved.is_empty() {
        return None;
    }
    let mut owners: Vec<Address> = unresolved.iter().map(|entry| entry.from).collect();
    owners.sort_unstable();
    owners.dedup();
    let txids: Vec<B256> = unresolved.iter().map(|entry| entry.txid).collect();
    let target = u64::from(inputs.params.confirmations_target.max(1));
    let at_block = tip.saturating_sub(target - 1);
    match inputs.client.recheck(&owners, at_block, &txids).await {
        Ok(found) => Some(found),
        Err(error) => {
            tracing::warn!(
                target: TARGET,
                %error,
                "the unresolved sends could not be rechecked; they stay pending this pass"
            );
            None
        }
    }
}

/// A refusal is expected once another transaction took the nonce. The next pass
/// judges the send either way.
async fn resend(inputs: &PassInputs<'_>, txids: &[B256]) {
    for txid in txids {
        let raw = inputs.ledger.lock().resend(*txid);
        let Some(raw) = raw else { continue };
        match inputs.client.send_raw(raw.as_ref()).await {
            Ok(_) => tracing::info!(
                target: TARGET,
                %txid,
                "a node didn't know a pending send, so its signed bytes went out again"
            ),
            Err(error) => tracing::debug!(
                target: TARGET,
                %txid,
                %error,
                "a pending send a node didn't know was refused when it went out again"
            ),
        }
    }
}

/// Held back from the ledger until its records are delivered.
#[derive(Debug, Default)]
struct Verdicts {
    spends: Vec<Spend>,
    credits: Vec<Credit>,
    touched: BTreeSet<Address>,
    records: Vec<TxRecord>,
    retractions: Vec<TxRetraction>,
    dropped: Vec<TxId>,
    depths: Vec<TxConfirmation>,
    landings: Vec<(B256, Option<Landing>)>,
    replaced: BTreeSet<B256>,
    retired: Vec<(B256, Receipt)>,
    resends: Vec<B256>,
    unmined: Vec<B256>,
}

fn has_reverted(receipt: &Receipt) -> bool {
    receipt.execution() == Execution::Reverted
}

/// Takes back the row [`record::of_own_income`] made at the recipient, for a payment that never
/// arrived.
fn income_retraction(watched: &[Watched], tracked: &Tracked, txid: B256) -> Option<TxRetraction> {
    if !matches!(tracked.asset, AssetId::Native(_)) || tracked.to == tracked.from {
        return None;
    }
    let address_id = address_of(watched, tracked.to)?;
    Some(TxRetraction { address_id, txid: TxId::new(tracked.asset.chain(), txid.to_string()) })
}

/// Whether a node that doesn't find `tracked` would, had it been mined.
fn would_be_found(
    tracked: &Tracked,
    params: &EvmParams,
    now_unix_secs: Option<i64>,
    tip: u64,
) -> bool {
    let since_signed = now_unix_secs
        .zip(tracked.signed_unix_secs)
        .and_then(|(now, signed)| u64::try_from(now.checked_sub(signed)?).ok());
    let since_unmined = tracked.unmined_height.and_then(|height| tip.checked_sub(height));
    since_signed.is_some_and(|secs| secs <= FOUND_FOR_SECS)
        || since_unmined.is_some_and(|blocks| blocks <= found_for_blocks(params))
}

fn judge(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    in_flight: &[InFlight],
    receipts: &[Option<Receipt>],
    recheck: Option<&Recheck>,
    tip: u64,
) -> Verdicts {
    let chain = inputs.params.chain;
    let target = inputs.params.confirmations_target;
    let unix_secs = inputs.clock.now_secs().ok();
    let ledger = inputs.ledger.lock();
    let landed_deep: BTreeSet<(Address, u64)> = in_flight
        .iter()
        .zip(receipts)
        .filter_map(|(entry, receipt)| {
            let height = receipt.as_ref()?.landing()?.height;
            let tracked = ledger.entry(entry.txid)?;
            (confirmations(Some(height), tip) >= target).then_some((tracked.from, tracked.nonce))
        })
        .collect();
    let mut verdicts = Verdicts::default();
    for (entry, receipt) in in_flight.iter().zip(receipts) {
        let Some(address_id) = address_of(watched, entry.from) else { continue };
        let Some(tracked) = ledger.entry(entry.txid) else { continue };
        let observed = tracked.observe(receipt.as_ref());
        if let Observation::Landed { receipt, landing, should_report } = observed {
            let depth = confirmations(Some(landing.height), tip);
            if should_report || depth >= target {
                verdicts.records.push(record::of_receipt(tracked, address_id, receipt, tip));
            }
            if should_report
                && receipt.execution() == Execution::Succeeded
                && matches!(tracked.asset, AssetId::Native(_))
                && tracked.to != tracked.from
                && let Some(recipient_id) = address_of(watched, tracked.to)
            {
                let mined_secs =
                    unix_secs.map(|now| inputs.params.made_at(landing.height, tip, now));
                let income = record::of_own_income(tracked, recipient_id, receipt, mined_secs, tip);
                verdicts.credits.push(Credit {
                    address_id: recipient_id,
                    wei: tracked.amount.base_units(),
                    txid: income.txid.clone(),
                });
                verdicts.records.push(income);
            }
            if should_report && has_reverted(receipt) {
                verdicts.retractions.extend(income_retraction(watched, tracked, entry.txid));
            }
            verdicts.depths.push(TxConfirmation {
                txid: TxId::new(chain, entry.txid.to_string()),
                confirmations: depth,
            });
            verdicts.landings.push((entry.txid, Some(landing)));
            if depth >= target {
                verdicts.retired.push((entry.txid, receipt.clone()));
            }
            verdicts.touched.insert(entry.from);
            verdicts.spends.push(Spend {
                address_id,
                nonce: tracked.nonce,
                spent: Some(spent_by(tracked, receipt)),
            });
            continue;
        }
        let sighting = recheck.and_then(|found| found.sighting(entry.txid));
        let place = sighting.filter(|sighting| !sighting.has_receipt).map(|found| found.place);
        let is_nonce_taken = recheck
            .and_then(|found| found.nonce_of(tracked.from))
            .is_some_and(|nonce| nonce > tracked.nonce);
        let is_forgotten = is_nonce_taken
            && place == Some(Place::Nowhere)
            && !would_be_found(tracked, inputs.params, unix_secs, tip);
        let is_still_mined = is_forgotten || matches!(place, Some(Place::Block(_)));
        if observed == Observation::Unlanded && !is_still_mined {
            tracing::warn!(
                target: TARGET,
                txid = %entry.txid,
                "an inclusion was reorganized away and the transaction is pending again"
            );
            verdicts.dropped.push(TxId::new(chain, entry.txid.to_string()));
            verdicts.landings.push((entry.txid, None));
            verdicts.touched.insert(entry.from);
        }
        let is_unmined = matches!(place, Some(Place::Mempool | Place::Nowhere)) && !is_forgotten;
        if landed_deep.contains(&(tracked.from, tracked.nonce)) || (is_nonce_taken && is_unmined) {
            if verdicts.replaced.insert(entry.txid) {
                verdicts.records.push(record::of_replaced(tracked, address_id, entry.txid));
                verdicts.retractions.extend(income_retraction(watched, tracked, entry.txid));
            }
            verdicts.touched.insert(entry.from);
            continue;
        }
        if !is_nonce_taken && recheck.is_some() {
            verdicts.unmined.push(entry.txid);
            if place == Some(Place::Nowhere) {
                verdicts.resends.push(entry.txid);
            }
        }
        // The balance reflects whatever took the nonce, and no node may ever say what that was.
        let spent = is_forgotten.then_some(Explained::Wholly);
        verdicts.spends.push(Spend { address_id, nonce: tracked.nonce, spent });
    }
    verdicts
}

#[cfg(test)]
mod tests {
    use jelly_core::{Amount, ChainId, TokenId};

    use super::*;
    use crate::fee::FeePair;
    use crate::fixtures::address;
    use crate::payload::Intent;

    #[test]
    fn a_landing_accounts_for_its_fee_and_only_the_native_value_it_paid_away() {
        let send = |asset: AssetId, to: Address| {
            let amount = Amount::from_base_units(1_000);
            let intent = Intent { from: address(1), asset, to, amount, is_send_max: false };
            Tracked::held(intent, 0, FeePair::new(0, 0).expect("a pair"), 0)
        };
        let receipt = |status: Option<u8>| Receipt {
            transaction_hash: B256::ZERO,
            status,
            gas_used: Some(21_000),
            effective_gas_price: Some(10),
            l1_fee: None,
            block_number: Some(100),
            block_hash: None,
            logs: None,
        };
        let native = AssetId::Native(ChainId::Ethereum);
        let paid = send(native, address(2));
        assert_eq!(spent_by(&paid, &receipt(Some(1))), Explained::Spent(211_000));
        assert_eq!(spent_by(&paid, &receipt(Some(0))), Explained::Spent(210_000), "a revert");
        assert_eq!(
            spent_by(&send(native, address(1)), &receipt(Some(1))),
            Explained::Spent(210_000),
            "a send to itself gets its value back"
        );
        assert_eq!(
            spent_by(
                &send(AssetId::Token(TokenId::UsdtErc20.into()), address(2)),
                &receipt(Some(1))
            ),
            Explained::Spent(210_000),
            "a token transfer moves no native value"
        );
        assert_eq!(spent_by(&paid, &receipt(None)), Explained::Wholly, "an unstated outcome");
    }
}
