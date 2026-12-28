use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use alloy::primitives::{Address, B256};
use jelly_core::{AssetId, TxId, TxRecord, TxRetraction, WalletEvent, confirmations};

use super::balances::Explained;
use super::{Carried, PassInputs, TARGET, name_placeholder, store_cursor};
use crate::client::{Found, Place};
use crate::cursor::ScanCursor;
use crate::error::EvmError;
use crate::ledger::{InFlight, Observation, Tracked};
use crate::params::EvmParams;
use crate::record;
use crate::rpc::{Execution, Landing, Receipt};
use crate::sent_set::{self, TakenNonce};
use crate::watched::{Watched, address_of};

/// Every node still finds a transaction this recent. Past it, silence may only mean that the
/// node forgot, as 48 Club's does within ten days on BNB Smart Chain.
const FOUND_FOR_SECS: u64 = 86_400;

const UNMINED_STEP_SECS: u64 = 900;

/// Pocket Network's gateway gives each call of a batch to a node of its own and accepts one about
/// 45 seconds behind, so a node that counts a payment can sit beside others that don't have it yet.
const REPLACED_AFTER: Duration = Duration::from_mins(5);

/// Geth finds a transaction for 2,350,000 blocks by default, which is five days on Base. A send first
/// missed while it could be found counts as missing for this long after.
const MISSED_FOR_SECS: u64 = 3 * 86_400;

impl TakenNonce {
    /// A node that trails the first one still counts the nonce as free, which says nothing.
    const fn is_disproved(self, at_block: u64, place: &Place, is_nonce_taken: bool) -> bool {
        match place {
            Place::Unknown => false,
            Place::Block(_) | Place::Mined(_) => true,
            Place::Nowhere | Place::Mempool => !is_nonce_taken && at_block >= self.at_block,
        }
    }
}

/// The depth past which reth's full node keeps a transaction but not its receipt.
const RECEIPT_BLOCKS: u32 = 10_064;

fn spent_by(tracked: &Tracked, receipt: &Receipt) -> Explained {
    let Some(fee) = receipt.fee_wei() else { return Explained::Wholly };
    let value = match receipt.execution() {
        Execution::Unknown => return Explained::Wholly,
        Execution::Reverted => 0,
        Execution::Succeeded => {
            let is_native = matches!(tracked.intent().asset, AssetId::Native(_));
            if is_native && tracked.intent().to != tracked.intent().from {
                tracked.intent().amount.base_units()
            } else {
                0
            }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Credit {
    pub(super) address_id: i64,
    pub(super) wei: u128,
    pub(super) txid: B256,
}

impl Credit {
    fn of(watched: &[Watched], tracked: &Tracked, receipt: &Receipt) -> Option<Self> {
        if receipt.execution() != Execution::Succeeded
            || !matches!(tracked.intent().asset, AssetId::Native(_))
            || tracked.intent().to == tracked.intent().from
        {
            return None;
        }
        Some(Self {
            address_id: address_of(watched, tracked.intent().to)?,
            wei: tracked.intent().amount.base_units(),
            txid: receipt.transaction_hash,
        })
    }

    /// The recipient's cursor commits its mark after the row and loses it before the row loses its
    /// block, so the mark proves the row is stored.
    fn is_stored(&self, cursors: &BTreeMap<i64, ScanCursor>) -> bool {
        cursors.get(&self.address_id).is_some_and(|cursor| cursor.own_income.contains(&self.txid))
    }

    fn income(
        &self,
        inputs: &PassInputs<'_>,
        tracked: &Tracked,
        receipt: &Receipt,
        tip: u64,
    ) -> TxRecord {
        let mined_secs = receipt
            .landing()
            .zip(inputs.clock.now_secs().ok())
            .map(|(landing, now)| inputs.params.made_at(landing.height, tip, now));
        record::of_own_income(tracked, self.address_id, receipt, mined_secs, tip)
    }
}

#[derive(Debug, Default)]
pub(super) struct Polled {
    pub(super) spends: Vec<Spend>,
    pub(super) credits: Vec<Credit>,
}

/// A settlement stays persisted until a loaded cursor's checkpoint covers its record, the cursor's
/// native nonce includes its spend, and a recipient of the same wallet has stored the income.
///
/// The event queue accepting a record doesn't mean it's stored, and a balance read can lag the node
/// that gave the receipt.
pub(super) async fn poll_sends(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    tip: u64,
    cursors: &mut BTreeMap<i64, ScanCursor>,
    carried: &mut Carried,
) -> Result<Polled, EvmError> {
    let mut changed = BTreeSet::new();
    let recovery = {
        let mut ledger = inputs.ledger.lock();
        let owners: BTreeSet<Address> =
            ledger.settlements().iter().map(|entry| entry.tracked.intent().from).collect();
        for owner in owners {
            let committed = address_of(watched, owner).and_then(|id| cursors.get(&id));
            if let Some(cursor) = committed
                && ledger.acknowledge(owner, cursor.settled_through, cursor.native_nonce, |entry| {
                    let receipt = entry.receipt.as_ref();
                    receipt
                        .and_then(|receipt| Credit::of(watched, &entry.tracked, receipt))
                        .is_none_or(|credit| credit.is_stored(cursors))
                })
            {
                changed.insert(owner);
            }
        }
        ledger.settlements().to_vec()
    };
    let mut recovered_spends = Vec::new();
    let mut recovered_income = Vec::new();
    let mut credits = Vec::new();
    for entry in recovery {
        changed.insert(entry.tracked.intent().from);
        let Some(address_id) = address_of(watched, entry.tracked.intent().from) else { continue };
        let cursor = cursors.entry(address_id).or_default();
        if cursor.settled_through < entry.checkpoint {
            let mut record = match &entry.receipt {
                Some(receipt) => record::of_receipt(&entry.tracked, address_id, receipt, tip),
                None => record::of_replaced(&entry.tracked, address_id, entry.txid),
            };
            cursor.claim(entry.tracked.intent().from, &mut record);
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
                nonce: entry.tracked.nonce(),
                spent: Some(spent_by(&entry.tracked, receipt)),
            });
            if let Some(credit) = Credit::of(watched, &entry.tracked, receipt)
                && !credit.is_stored(cursors)
            {
                recovered_income.push(credit.income(inputs, &entry.tracked, receipt, tip));
                credits.push(credit);
            }
        }
    }
    let in_flight = inputs.ledger.lock().watching();
    let sent: Vec<TxRecord> = {
        let ledger = inputs.ledger.lock();
        let of_sent = |entry: &InFlight| {
            let address_id = address_of(watched, entry.from)?;
            Some(record::of_sent(ledger.entry(entry.txid)?, address_id, entry.txid))
        };
        let answered = in_flight.iter().filter(|entry| !ledger.is_in_first_attempt(entry.txid));
        answered.filter_map(of_sent).collect()
    };
    for record in sent {
        inputs.events.emit(WalletEvent::TxDetected(record)).await;
    }
    carried.replaced_at.retain(|txid, _| in_flight.iter().any(|entry| entry.txid == *txid));
    let found = find(inputs, &in_flight, tip).await;
    let Verdicts {
        spends,
        credits: new_credits,
        mut touched,
        records,
        retractions,
        dropped,
        confirmed,
        taken_nonces,
        landings,
        retired,
        mut resends,
        unmined,
    } = match &found {
        Some(found) => judge(inputs, watched, cursors, &in_flight, found, carried, tip),
        None => unjudged(inputs, watched, &in_flight),
    };
    credits.extend(new_credits);
    for mut record in recovered_income.into_iter().chain(records) {
        name_placeholder(cursors, watched, &mut record);
        // The placeholder it names is a change a judged balance already holds.
        if record.replaces.is_some() {
            let counted = credits.extract_if(.., |credit| {
                let is_same_tx = credit.txid.to_string() == record.txid.value();
                is_same_tx && credit.address_id == record.address_id
            });
            let cursor = cursors.entry(record.address_id).or_default();
            cursor.own_income.extend(counted.map(|credit| credit.txid));
        }
        inputs.events.emit(WalletEvent::TxDetected(record)).await;
    }
    for retraction in retractions {
        inputs.events.emit(WalletEvent::TxRetracted(retraction)).await;
    }
    for txid in dropped {
        carried.expected.remove(&txid);
        for (address_id, cursor) in cursors.iter_mut() {
            if cursor.own_income.remove(&txid) {
                store_cursor(inputs, *address_id, cursor).await?;
            }
        }
        let txid = TxId::new(inputs.params.chain, txid.to_string());
        inputs.events.emit(WalletEvent::TxDropped(txid)).await;
    }
    for txid in confirmed {
        inputs.events.emit(WalletEvent::TxConfirmed(txid)).await;
    }
    {
        let mut ledger = inputs.ledger.lock();
        for (txid, taken) in taken_nonces {
            ledger.note_taken_nonce(txid, taken);
        }
        for (txid, landing) in landings {
            ledger.land(txid, landing);
        }
        if let Some(found) = &found {
            let step_blocks = inputs.params.blocks_in(UNMINED_STEP_SECS);
            for (txid, is_in_mempool) in unmined {
                let marked = ledger.mark_unmined(txid, found.at_block, step_blocks);
                let Some((owner, was_marked)) = marked else { continue };
                touched.insert(owner);
                // A rollup's replica keeps a copy of what it passed on, even once its sequencer
                // lost it.
                if was_marked && is_in_mempool {
                    resends.push(txid);
                }
            }
        }
        for (txid, receipt) in retired {
            let Some(tracked) = ledger.entry(txid) else { continue };
            let Some(address_id) = address_of(watched, tracked.intent().from) else { continue };
            let committed = cursors.get(&address_id).map_or(0, |cursor| cursor.settled_through);
            ledger.retire(txid, receipt, committed);
        }
        for entry in ledger.settlements() {
            if let Some(address_id) = address_of(watched, entry.tracked.intent().from) {
                let cursor = cursors.entry(address_id).or_default();
                cursor.settled_through = cursor.settled_through.max(entry.checkpoint);
            }
        }
        for cursor in cursors.values_mut() {
            cursor.own_income.retain(|txid| ledger.was_sent(*txid));
        }
    }
    resend(inputs, &resends).await;
    changed.extend(touched);
    for owner in changed {
        sent_set::store(inputs.cursors, inputs.ledger, inputs.writing, watched, owner).await?;
    }
    recovered_spends.extend(spends);
    Ok(Polled { spends: recovered_spends, credits })
}

/// Reads nonces at the confirmation depth, so a nonce counts as taken only where a
/// receipt would have retired the send that took it.
///
/// `None` when no endpoint gives even the receipts, which must not cost the pass its balances.
async fn find(inputs: &PassInputs<'_>, in_flight: &[InFlight], tip: u64) -> Option<Found> {
    if in_flight.is_empty() {
        return None;
    }
    let owners: BTreeSet<Address> = in_flight.iter().map(|entry| entry.from).collect();
    let owners: Vec<Address> = owners.into_iter().collect();
    let txids: Vec<B256> = in_flight.iter().map(|entry| entry.txid).collect();
    let target = u64::from(inputs.params.confirmations_target.max(1));
    let at_block = tip.saturating_sub(target - 1);
    let mut found = match inputs.client.find(&owners, at_block, &txids).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(
                target: TARGET,
                %error,
                "the pending sends could not be looked up; those without a receipt stay as they are"
            );
            let receipts = inputs.client.receipts(&txids, 0).await.ok()?;
            let place_of = |receipt: Option<Receipt>| {
                let mined = receipt.filter(|receipt| receipt.landing().is_some());
                mined.map_or(Place::Unknown, |receipt| Place::Mined(Box::new(receipt)))
            };
            let places = receipts.into_iter().map(place_of).collect();
            Found { at_block, nonces: Vec::new(), places }
        }
    };
    for (txid, place) in txids.iter().zip(&mut found.places) {
        if let Place::Block(landing) = *place
            && confirmations(Some(landing.height), tip) > RECEIPT_BLOCKS
        {
            let receipt = inputs.client.old_receipt(*txid).await;
            let receipt = receipt.unwrap_or_else(|_| Receipt::unstated(*txid, landing));
            *place = Place::Mined(Box::new(receipt));
        }
    }
    Some(found)
}

/// Defers the judgment of a balance that already counts one of the sends.
fn unjudged(inputs: &PassInputs<'_>, watched: &[Watched], in_flight: &[InFlight]) -> Verdicts {
    let ledger = inputs.ledger.lock();
    let spends = in_flight.iter().filter_map(|entry| {
        let address_id = address_of(watched, entry.from)?;
        Some(Spend { address_id, nonce: ledger.entry(entry.txid)?.nonce(), spent: None })
    });
    Verdicts { spends: spends.collect(), ..Verdicts::default() }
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
                "the signed bytes of a pending send went out again"
            ),
            Err(error) => tracing::debug!(
                target: TARGET,
                %txid,
                %error,
                "a pending send was refused when it went out again"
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
    dropped: Vec<B256>,
    confirmed: Vec<TxId>,
    taken_nonces: Vec<(B256, Option<TakenNonce>)>,
    landings: Vec<(B256, Option<Landing>)>,
    retired: Vec<(B256, Option<Receipt>)>,
    resends: Vec<B256>,
    /// Each with whether a node still holds it.
    unmined: Vec<(B256, bool)>,
}

fn has_reverted(receipt: &Receipt) -> bool {
    receipt.execution() == Execution::Reverted
}

/// Takes back the row [`record::of_own_income`] made for a payment that never arrived.
fn income_retraction(watched: &[Watched], tracked: &Tracked, txid: B256) -> Option<TxRetraction> {
    if !matches!(tracked.intent().asset, AssetId::Native(_))
        || tracked.intent().to == tracked.intent().from
    {
        return None;
    }
    let address_id = address_of(watched, tracked.intent().to)?;
    Some(TxRetraction {
        address_id,
        txid: TxId::new(tracked.intent().asset.chain(), txid.to_string()),
    })
}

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
        || since_unmined.is_some_and(|blocks| blocks <= params.blocks_in(FOUND_FOR_SECS))
}

fn judge(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    cursors: &BTreeMap<i64, ScanCursor>,
    in_flight: &[InFlight],
    found: &Found,
    carried: &mut Carried,
    tip: u64,
) -> Verdicts {
    let Carried { replaced_at, indexing_by_address, .. } = carried;
    let chain = inputs.params.chain;
    let target = inputs.params.confirmations_target;
    let unix_secs = inputs.clock.now_secs().ok();
    let ledger = inputs.ledger.lock();
    let polled = || in_flight.iter().zip(&found.places);
    let landed_deep: BTreeSet<(Address, u64)> = polled()
        .filter_map(|(entry, place)| {
            let Place::Mined(receipt) = place else { return None };
            let height = receipt.landing()?.height;
            let tracked = ledger.entry(entry.txid)?;
            (confirmations(Some(height), tip) >= target)
                .then_some((tracked.intent().from, tracked.nonce()))
        })
        .collect();
    let mut verdicts = Verdicts::default();
    for (entry, place) in polled() {
        let Some(address_id) = address_of(watched, entry.from) else { continue };
        let Some(tracked) = ledger.entry(entry.txid) else { continue };
        let receipt = match place {
            Place::Mined(receipt) => Some(receipt.as_ref()),
            Place::Unknown | Place::Nowhere | Place::Mempool | Place::Block(_) => None,
        };
        let observed = tracked.observe(receipt);
        if let Observation::Landed { receipt, landing, should_report } = observed {
            replaced_at.remove(&entry.txid);
            if tracked.taken_nonce.is_some() {
                verdicts.taken_nonces.push((entry.txid, None));
            }
            let depth = confirmations(Some(landing.height), tip);
            if should_report || depth >= target {
                verdicts.records.push(record::of_receipt(tracked, address_id, receipt, tip));
            }
            if let Some(credit) = Credit::of(watched, tracked, receipt)
                && (should_report || !credit.is_stored(cursors))
            {
                verdicts.records.push(credit.income(inputs, tracked, receipt, tip));
                verdicts.credits.push(credit);
            }
            if should_report && has_reverted(receipt) {
                verdicts.retractions.extend(income_retraction(watched, tracked, entry.txid));
            }
            verdicts.confirmed.push(TxId::new(chain, entry.txid.to_string()));
            verdicts.landings.push((entry.txid, Some(landing)));
            if depth >= target {
                verdicts.retired.push((entry.txid, Some(receipt.clone())));
            }
            verdicts.touched.insert(entry.from);
            verdicts.spends.push(Spend {
                address_id,
                nonce: tracked.nonce(),
                spent: Some(spent_by(tracked, receipt)),
            });
            continue;
        }
        let is_nonce_taken =
            found.nonce_of(tracked.intent().from).is_some_and(|nonce| nonce > tracked.nonce());
        let mut taken_nonce = tracked
            .taken_nonce
            .filter(|taken| !taken.is_disproved(found.at_block, place, is_nonce_taken));
        if taken_nonce.is_none() {
            replaced_at.remove(&entry.txid);
        }
        let missed_for = inputs.params.blocks_in(MISSED_FOR_SECS);
        let can_be_found = taken_nonce.map_or_else(
            || would_be_found(tracked, inputs.params, unix_secs, tip),
            |taken| taken.can_be_found && taken.at_block.abs_diff(found.at_block) <= missed_for,
        );
        let is_forgotten = is_nonce_taken && *place == Place::Nowhere && !can_be_found;
        let is_still_mined = is_forgotten || matches!(place, Place::Block(_));
        if observed == Observation::Unlanded && !is_still_mined {
            tracing::warn!(
                target: TARGET,
                txid = %entry.txid,
                "an inclusion was reorganized away and the transaction is pending again"
            );
            verdicts.dropped.push(entry.txid);
            verdicts.landings.push((entry.txid, None));
            verdicts.touched.insert(entry.from);
        }
        let mut is_replaced = landed_deep.contains(&(tracked.intent().from, tracked.nonce()));
        if is_nonce_taken && !is_still_mined {
            let taken =
                *taken_nonce.get_or_insert(TakenNonce { at_block: found.at_block, can_be_found });
            let replaced_after = inputs.params.blocks_in(REPLACED_AFTER.as_secs());
            // Across a restart only the chain says how long it has been, because a clock can jump.
            let has_waited = replaced_at.get(&entry.txid).map_or_else(
                || found.at_block.saturating_sub(taken.at_block) >= replaced_after,
                |until| until.is_expired(inputs.clock),
            );
            replaced_at
                .entry(entry.txid)
                .or_insert_with(|| inputs.clock.deadline_in(REPLACED_AFTER));
            is_replaced |= has_waited;
        }
        if taken_nonce != tracked.taken_nonce {
            verdicts.taken_nonces.push((entry.txid, taken_nonce));
            verdicts.touched.insert(entry.from);
        }
        if is_forgotten {
            let mined = indexing_by_address
                .get(&address_id)
                .and_then(|state| state.mined_at(tracked.nonce()));
            is_replaced |= mined.is_some_and(|txid| txid != entry.txid);
        }
        if is_replaced {
            verdicts.retired.push((entry.txid, None));
            verdicts.records.push(record::of_replaced(tracked, address_id, entry.txid));
            verdicts.retractions.extend(income_retraction(watched, tracked, entry.txid));
            verdicts.touched.insert(entry.from);
            continue;
        }
        if !is_nonce_taken && *place != Place::Unknown {
            verdicts.unmined.push((entry.txid, *place == Place::Mempool));
            if *place == Place::Nowhere {
                verdicts.resends.push(entry.txid);
            }
        }
        // The balance reflects whatever took the nonce, and no node may ever say what that was.
        let spent = is_forgotten.then_some(Explained::Wholly);
        verdicts.spends.push(Spend { address_id, nonce: tracked.nonce(), spent });
    }
    verdicts
}

#[cfg(test)]
mod tests {
    use alloy::consensus::TxEip1559;
    use jelly_core::{Amount, ChainId, TokenId};

    use super::*;
    use crate::fixtures::address;
    use crate::payload::{EvmPayload, Intent};

    #[test]
    fn a_landing_accounts_for_its_fee_and_only_the_native_value_it_paid_away() {
        let send = |asset: AssetId, to: Address| {
            let amount = Amount::from_base_units(1_000);
            let intent = Intent { from: address(1), asset, to, amount, is_send_max: false };
            Tracked::held(EvmPayload::new(TxEip1559::default(), intent))
        };
        let receipt = |status: Option<u8>| Receipt {
            status,
            gas_used: Some(21_000),
            effective_gas_price: Some(10),
            ..Receipt::unstated(B256::ZERO, Landing { height: 100, block_hash: None })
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
