use std::collections::{BTreeMap, BTreeSet};
use std::mem;

use jelly_core::{Amount, TxDirection, TxId, TxRecord, TxRecordBuilder};
use monero_interface::ScannableBlock;
use monero_wallet::transaction::{Pruned, Transaction};

use crate::params::{ASSET, CHAIN};
use crate::pool::Unmined;
use crate::sign::key_images_of;
use crate::state::{BlockRef, OwnedOutput, Recorded, ScanState};
use crate::subaddress::Subaddress;
use crate::watched::Watched;

const TARGET: &str = "jelly::monero::record";

pub(crate) struct Scanned {
    pub block: BlockRef,
    pub timestamp_secs: u64,
    pub outputs: Vec<OwnedOutput>,
    pub spends: Vec<SpendingTx>,
}

pub(crate) struct SpendingTx {
    txid: [u8; 32],
    key_images: Vec<[u8; 32]>,
    fee_piconero: u64,
}

pub(crate) fn spends_in(block: &ScannableBlock) -> Vec<SpendingTx> {
    let mut spends = Vec::with_capacity(block.transactions.len());
    for (txid, transaction) in block.block.transactions.iter().zip(&block.transactions) {
        let key_images = key_images_of::<Pruned>(transaction);
        if key_images.is_empty() {
            continue;
        }
        spends.push(SpendingTx {
            txid: *txid,
            key_images,
            fee_piconero: pruned_fee_of(transaction),
        });
    }
    spends
}

pub(crate) fn record_block(
    watched: &Watched,
    state: &mut ScanState,
    mut block: Scanned,
    tip: u64,
) -> Vec<TxRecord> {
    let mut receipts = record_receipts(watched, state, &mut block);
    let mut records = record_spends(watched, state, &block, tip, &mut receipts);
    records.extend(payment_records(watched, &block, tip, &receipts));
    records
}

/// What a pool shows of one transaction. Its outputs can't be spent yet, so they join no balance,
/// and the coins it spends stay reserved until a block or the pool lets go of it.
pub(crate) fn record_unmined(
    watched: &Watched,
    state: &mut ScanState,
    txid: [u8; 32],
    scanned: &Scanned,
) -> Vec<TxRecord> {
    // The engine has a row for a send of this wallet since it went out.
    if state.sends().sent_from(&txid).is_some() || state.has_mined(&txid) {
        return Vec::new();
    }
    let mut pays: BTreeMap<[u8; 32], u64> = BTreeMap::new();
    let mut receipts = Receipts::default();
    for owned in &scanned.outputs {
        let image = owned.key_image();
        let counted =
            pays.get(&image).copied().unwrap_or_default().max(state.counted_under(&image, &txid));
        let added = owned.amount().saturating_sub(counted);
        if added > 0 {
            pays.insert(image, owned.amount());
            receipts.add((txid, owned.subaddress()), added);
        }
    }
    let mut spends = BTreeSet::new();
    let mut records = Vec::new();
    for spending in &scanned.spends {
        let mut funding = Vec::new();
        for image in &spending.key_images {
            if let Some(coin) = state.unspent(image) {
                spends.insert(*image);
                funding.push((coin.subaddress(), coin.amount()));
            }
        }
        let record = spend_record(watched, state, spending, &funding, &mut receipts);
        records.extend(record.map(TxRecordBuilder::build));
    }
    if pays.is_empty() && spends.is_empty() {
        return Vec::new();
    }
    for (&(txid, subaddress), &amount) in &receipts.payments {
        let Some(address_id) = watched.address_id_of(subaddress) else { continue };
        records.push(payment_record(address_id, txid, amount).build());
    }
    let mut address_ids =
        state.unmined().get(&txid).map_or_else(BTreeSet::new, |known| known.address_ids.clone());
    records.retain(|record| address_ids.insert(record.address_id));
    let seen_at_height = state.tip_height();
    state.note_unmined(txid, Unmined { seen_at_height, address_ids, spends, pays });
    records
}

/// For addresses the scan passed unwatched, as after a restore, or under an id since deleted.
pub(crate) fn late_payment_records(
    watched: &Watched,
    state: &mut ScanState,
    tip: u64,
) -> Vec<TxRecord> {
    let unreported = state.take_unreported(watched);
    if unreported.is_empty() {
        return Vec::new();
    }
    let mut funding: BTreeMap<[u8; 32], (Subaddress, u64)> = BTreeMap::new();
    for output in state.outputs() {
        if let Some(spend) = output.spend() {
            let largest = funding.entry(spend.txid).or_insert((Subaddress::PRIMARY, 0));
            if output.amount() > largest.1 {
                *largest = (output.subaddress(), output.amount());
            }
        }
    }
    let mut payments: BTreeMap<([u8; 32], Subaddress), (&OwnedOutput, u128)> = BTreeMap::new();
    for (position, amount) in unreported {
        let output = &state.outputs()[position];
        let txid = output.output().transaction();
        let subaddress = output.subaddress();
        let sender = state
            .sends()
            .sent_from(&txid)
            .or_else(|| funding.get(&txid).map(|&(subaddress, _)| subaddress));
        if sender.is_some_and(|sender| is_home(watched, sender, subaddress)) {
            continue;
        }
        payments.entry((txid, subaddress)).or_insert((output, 0)).1 += u128::from(amount);
    }
    payments
        .into_iter()
        .filter_map(|((txid, subaddress), (output, amount))| {
            let address_id = watched.address_id_of(subaddress)?;
            let mined_at = timestamp_of(output.timestamp_secs());
            let record = payment_record(address_id, txid, amount);
            Some(record.confirmed_at(output.height(), mined_at, tip).build())
        })
        .collect()
}

/// Amounts in piconero.
#[derive(Debug, Default)]
struct Receipts {
    received: BTreeMap<([u8; 32], Subaddress), u128>,
    payments: BTreeMap<([u8; 32], Subaddress), u128>,
}

impl Receipts {
    fn add(&mut self, key: ([u8; 32], Subaddress), amount_piconero: u64) {
        *self.received.entry(key).or_default() += u128::from(amount_piconero);
        *self.payments.entry(key).or_default() += u128::from(amount_piconero);
    }
}

fn record_receipts(watched: &Watched, state: &mut ScanState, block: &mut Scanned) -> Receipts {
    let mut receipts = Receipts::default();
    for owned in mem::take(&mut block.outputs) {
        let amount = owned.amount();
        // Every sweep leaves the wallet an empty change output, and anyone can send it one.
        if amount == 0 {
            continue;
        }
        let subaddress = owned.subaddress();
        let key = (owned.output().transaction(), subaddress);
        let owned = owned.with_reported_to(watched.address_id_of(subaddress));
        let received = match state.record_output(owned) {
            Recorded::Fresh => amount,
            Recorded::Raised { by } => by,
            Recorded::Known { amount: 0 } => continue,
            Recorded::Known { amount } => amount,
            Recorded::Burnt => {
                tracing::warn!(
                    target: TARGET,
                    height = block.block.height,
                    "ignoring a monero output whose key was already seen (the burning bug)"
                );
                continue;
            }
        };
        receipts.add(key, received);
    }
    receipts
}

/// Change goes to the account's primary address, and the store keeps one row per address
/// and transaction.
fn is_home(watched: &Watched, sender: Subaddress, subaddress: Subaddress) -> bool {
    subaddress == sender
        || subaddress == sender.account_primary()
        || watched
            .attribute(sender)
            .is_some_and(|address_id| watched.address_id_of(subaddress) == Some(address_id))
}

fn payment_records(
    watched: &Watched,
    block: &Scanned,
    tip: u64,
    receipts: &Receipts,
) -> Vec<TxRecord> {
    let mut records = Vec::new();
    for (&(txid, subaddress), &amount) in &receipts.payments {
        let Some(address_id) = watched.address_id_of(subaddress) else { continue };
        let mined_at = timestamp_of(block.timestamp_secs);
        let record = payment_record(address_id, txid, amount);
        records.push(record.confirmed_at(block.block.height, mined_at, tip).build());
    }
    records
}

fn payment_record(address_id: i64, txid: [u8; 32], amount: u128) -> TxRecordBuilder {
    TxRecord::builder(
        ASSET,
        address_id,
        TxId::new(CHAIN, hex::encode(txid)),
        TxDirection::Incoming,
        Amount::from_base_units(amount),
    )
}

fn record_spends(
    watched: &Watched,
    state: &mut ScanState,
    block: &Scanned,
    tip: u64,
    receipts: &mut Receipts,
) -> Vec<TxRecord> {
    let mut records = Vec::new();
    for spending in &block.spends {
        let mut funding = Vec::new();
        for image in &spending.key_images {
            let Some(position) = state.mark_spent(image, spending.txid, block.block.height) else {
                continue;
            };
            let coin = &state.outputs()[position];
            funding.push((coin.subaddress(), coin.amount()));
        }
        let Some(record) = spend_record(watched, state, spending, &funding, receipts) else {
            continue;
        };
        let mined_at = timestamp_of(block.timestamp_secs);
        records.push(record.confirmed_at(block.block.height, mined_at, tip).build());
    }
    records
}

/// A send of ours stays under the subaddress the engine filed it under when it went
/// out, or the engine's row never resolves.
///
/// What it paid the account's other subaddresses stays in the amount sent, because the
/// engine takes their incoming rows off it.
fn spend_record(
    watched: &Watched,
    state: &ScanState,
    spending: &SpendingTx,
    funding: &[(Subaddress, u64)],
    receipts: &mut Receipts,
) -> Option<TxRecordBuilder> {
    let mut funder = (Subaddress::PRIMARY, 0);
    for &coin in funding {
        if coin.1 > funder.1 {
            funder = coin;
        }
    }
    if funder.1 == 0 {
        return None;
    }
    let subaddress = state.sends().sent_from(&spending.txid).unwrap_or(funder.0);
    receipts
        .payments
        .retain(|&(txid, paid), _| txid != spending.txid || !is_home(watched, subaddress, paid));
    let Some(address_id) = watched.attribute(subaddress) else {
        tracing::warn!(
            target: TARGET,
            "a monero spend was detected on an account with no watched address"
        );
        return None;
    };
    let mut returned_piconero = 0;
    let mut moved_piconero = 0;
    for (&(txid, paid), &received) in &receipts.received {
        if txid != spending.txid || paid.major != subaddress.major {
            continue;
        }
        if is_home(watched, subaddress, paid) {
            returned_piconero += received;
        } else {
            moved_piconero += received;
        }
    }
    let spent_piconero: u128 = funding.iter().map(|&(_, amount)| u128::from(amount)).sum();
    // A block a node made up can return more than it spent.
    let left_piconero = spent_piconero
        .saturating_sub(returned_piconero)
        .saturating_sub(u128::from(spending.fee_piconero));
    let (direction, amount_piconero) = if left_piconero > moved_piconero {
        (TxDirection::Outgoing, left_piconero)
    } else if moved_piconero > 0 {
        (TxDirection::SelfTransfer, moved_piconero)
    } else {
        (TxDirection::SelfTransfer, returned_piconero)
    };
    let record = TxRecord::builder(
        ASSET,
        address_id,
        TxId::new(CHAIN, hex::encode(spending.txid)),
        direction,
        Amount::from_base_units(amount_piconero),
    );
    Some(record.fee(Amount::from(spending.fee_piconero)))
}

const fn pruned_fee_of(transaction: &Transaction<Pruned>) -> u64 {
    match transaction {
        Transaction::V2 { proofs: Some(proofs), .. } => proofs.base.fee,
        Transaction::V2 { proofs: None, .. } | Transaction::V1 { .. } => 0,
    }
}

fn timestamp_of(block_time_secs: u64) -> Option<i64> {
    i64::try_from(block_time_secs).ok()
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, test_util::WatchedAddressBuilder};
    use monero_wallet::{WalletOutput, ed25519::Point};

    use super::*;
    use crate::fixtures::PUBLIC_SPEND;

    const FUNDING_IMAGE: [u8; 32] = [0x5e; 32];

    /// Bytes in the order of `WalletOutput::write`.
    fn output(txid: [u8; 32], index: u8, amount: u64, minor: u32) -> OwnedOutput {
        let mut bytes = txid.to_vec();
        bytes.extend_from_slice(&u64::from(index).to_le_bytes());
        bytes.extend_from_slice(&u64::from(index).to_le_bytes());
        bytes.extend_from_slice(&Point::biased_hash([index; 32]).compress().to_bytes());
        bytes.extend_from_slice(&[0; 64]);
        bytes.extend_from_slice(&amount.to_le_bytes());
        bytes.push(0);
        bytes.push(u8::from(minor > 0));
        if minor > 0 {
            bytes.extend_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&minor.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 0]);
        let output = WalletOutput::read(&mut bytes.as_slice()).expect("the output decodes");
        let key_image = if index == 0 { FUNDING_IMAGE } else { [index; 32] };
        OwnedOutput::new(output, 100, 0, key_image, None)
    }

    #[test]
    fn bug_an_output_worth_nothing_is_no_payment() {
        let row = WatchedAddressBuilder::new(7, ChainId::Monero, "4AAA").subaddress(0, 0).build();
        let watched = Watched::from([row].as_slice());
        let mut state = ScanState::new(PUBLIC_SPEND, 0, (1, 1));
        let block = Scanned {
            block: BlockRef { height: 200, hash: [1; 32] },
            timestamp_secs: 0,
            outputs: vec![output([0xbb; 32], 1, 0, 0)],
            spends: Vec::new(),
        };
        let records = record_block(&watched, &mut state, block, 200);
        assert!(records.is_empty(), "expected no payment of zero in the history, got {records:?}");
        assert!(state.outputs().is_empty(), "and no coin to offer");
    }

    #[test]
    fn a_second_output_under_a_key_shows_only_its_excess_and_goes_once_another_one_counts() {
        let row = WatchedAddressBuilder::new(7, ChainId::Monero, "4AAA").subaddress(0, 0).build();
        let watched = Watched::from([row].as_slice());
        let mut state = ScanState::new(PUBLIC_SPEND, 0, (1, 1));
        state.record_output(output([0xaa; 32], 0, 10_000, 0).with_reported_to(Some(7)));
        let paying = |txid: [u8; 32], amount| Scanned {
            block: BlockRef { height: 200, hash: [1; 32] },
            timestamp_secs: 0,
            outputs: vec![output(txid, 0, amount, 0)],
            spends: Vec::new(),
        };
        let mut shown = |txid: [u8; 32], amount| -> Vec<u128> {
            let records = record_unmined(&watched, &mut state, txid, &paying(txid, amount));
            assert!(records.iter().all(|record| record.height.value().is_none()));
            records.iter().map(|record| record.amount.base_units()).collect()
        };
        assert_eq!(shown([0xbb; 32], 12_000), [2_000]);
        assert_eq!(shown([0xbb; 32], 12_000), [0; 0], "it has a row already");
        assert_eq!(shown([0xcc; 32], 12_500), [500]);
        assert_eq!(shown([0xdd; 32], 9_000), [0; 0]);

        record_block(&watched, &mut state, paying([0xcc; 32], 12_500), 200);
        let pooled = BTreeSet::from([[0xbb; 32]]);
        assert_eq!(state.settle_unmined(&pooled), [], "one is mined and one still waits");
        record_block(&watched, &mut state, paying([0xbb; 32], 12_000), 200);
        assert_eq!(state.settle_unmined(&pooled), [([0xbb; 32], 7)], "a block has it for nothing");
        assert!(state.unmined().is_empty());
    }

    #[test]
    fn bug_a_payment_beside_one_to_its_own_subaddress_keeps_what_the_stranger_got() {
        let watched = Watched::from(
            [(7, 0), (8, 1)]
                .map(|(id, minor)| {
                    WatchedAddressBuilder::new(id, ChainId::Monero, "4AAA")
                        .subaddress(0, minor)
                        .build()
                })
                .as_slice(),
        );
        let mut state = ScanState::new(PUBLIC_SPEND, 0, (1, 2));
        state.record_output(output([0xaa; 32], 0, 10_000, 0));

        // wallet2 can open the exported seed words and pay several addresses in one transaction.
        let txid = [0xbb; 32];
        let block = Scanned {
            block: BlockRef { height: 200, hash: [1; 32] },
            timestamp_secs: 0,
            outputs: vec![output(txid, 1, 3_000, 1), output(txid, 2, 1_900, 0)],
            spends: vec![SpendingTx { txid, key_images: vec![FUNDING_IMAGE], fee_piconero: 100 }],
        };
        let records = record_block(&watched, &mut state, block, 200);
        let total = |direction: TxDirection| -> u128 {
            records
                .iter()
                .filter(|record| record.direction == direction)
                .map(|record| record.amount.base_units())
                .sum()
        };
        // The engine's `entry_of_group` shows the outgoing rows less the incoming ones.
        assert_eq!(
            total(TxDirection::Outgoing) - total(TxDirection::Incoming),
            5_000,
            "expected Activity to show the 5000 piconero a stranger got beside the 3000 the wallet \
             paid its own subaddress, got {records:?}"
        );
    }
}
