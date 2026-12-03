use std::collections::BTreeMap;
use std::mem;

use jelly_core::{Amount, TxDetection, TxDirection, TxId, TxOutcome, TxRecord};
use monero_interface::ScannableBlock;
use monero_wallet::WalletOutput;
use monero_wallet::transaction::{Pruned, Transaction};

use crate::params::{ASSET, CHAIN};
use crate::sign::key_images_of;
use crate::state::{BlockRef, OwnedOutput, Recorded, ScanState};
use crate::subaddress::Subaddress;
use crate::watched::Watched;

const TARGET: &str = "jelly::monero::record";

pub(crate) struct Scanned {
    pub block: BlockRef,
    pub timestamp_secs: u64,
    pub outputs: Vec<(WalletOutput, [u8; 32])>,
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
    let mut receipts = record_receipts(state, &mut block);
    let mut records = record_spends(watched, state, &block, tip, &mut receipts);
    records.extend(payment_records(watched, &block, tip, &receipts));
    state.note_block(block.block);
    records
}

/// Amounts in piconero.
#[derive(Debug, Default)]
struct Receipts {
    /// Keyed by account because a spend nets only against what came back to its own
    /// account. A payment to another of this wallet's accounts leaves like any other.
    received_by_txid_and_account: BTreeMap<([u8; 32], u32), u128>,
    payments: BTreeMap<([u8; 32], Subaddress), u128>,
}

fn record_receipts(state: &mut ScanState, block: &mut Scanned) -> Receipts {
    let mut receipts = Receipts::default();
    for (output, key_image) in mem::take(&mut block.outputs) {
        let amount = output.commitment().amount;
        let txid = output.transaction();
        let owned =
            OwnedOutput::new(output, block.block.height, block.timestamp_secs, key_image, None);
        let subaddress = owned.subaddress();
        let received_key = (txid, subaddress.major);
        match state.record_output(owned) {
            Recorded::Fresh => {
                add_to_total(&mut receipts.received_by_txid_and_account, received_key, amount);
                *receipts.payments.entry((txid, subaddress)).or_default() += u128::from(amount);
            }
            // A rescanned block. A spend in it still nets against this output.
            Recorded::Again => {
                add_to_total(&mut receipts.received_by_txid_and_account, received_key, amount);
            }
            Recorded::Burnt => tracing::warn!(
                target: TARGET,
                height = block.block.height,
                "ignoring a monero output whose key was already seen (the burning bug)"
            ),
        }
    }
    receipts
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
        records.push(
            TxRecord::builder(
                ASSET,
                address_id,
                TxId::new(CHAIN, hex::encode(txid)),
                TxDirection::Incoming,
                Amount::from_base_units(amount),
            )
            .confirmed_at(block.block.height, timestamp_of(block.timestamp_secs), tip)
            .outcome(TxOutcome::Success)
            .detection(TxDetection::Full)
            .build(),
        );
    }
    records
}

/// A send of ours stays under the subaddress the engine filed it under when it went
/// out, or the engine's row never resolves.
///
/// Change goes to the account's primary address, so it comes out of
/// `receipts.payments` and nets against the spend instead.
fn record_spends(
    watched: &Watched,
    state: &mut ScanState,
    block: &Scanned,
    tip: u64,
    receipts: &mut Receipts,
) -> Vec<TxRecord> {
    let mut records = Vec::new();
    for spending in &block.spends {
        let mut spent_piconero = 0;
        let mut funded_by: Option<(Subaddress, u64)> = None;
        for image in &spending.key_images {
            let Some(position) = state.mark_spent(image, spending.txid, block.block.height) else {
                continue;
            };
            let output = &state.outputs()[position];
            let amount = output.amount();
            spent_piconero += u128::from(amount);
            if funded_by.is_none_or(|(_, largest)| amount > largest) {
                funded_by = Some((output.subaddress(), amount));
            }
        }
        if spent_piconero == 0 {
            continue;
        }
        let subaddress = state
            .sent_from(&spending.txid)
            .or_else(|| funded_by.map(|(subaddress, _)| subaddress))
            .unwrap_or(Subaddress::PRIMARY);
        receipts.payments.remove(&(spending.txid, subaddress.account_primary()));
        let Some(address_id) = watched.attribute(subaddress) else {
            tracing::warn!(
                target: TARGET,
                height = block.block.height,
                "a monero spend was detected on an account with no watched address"
            );
            continue;
        };
        let returned_piconero = receipts
            .received_by_txid_and_account
            .get(&(spending.txid, subaddress.major))
            .copied()
            .unwrap_or_default();
        // A block a node made up can return more than it spent.
        let net_piconero = spent_piconero
            .saturating_sub(returned_piconero)
            .saturating_sub(u128::from(spending.fee_piconero));
        let direction =
            if net_piconero == 0 { TxDirection::SelfTransfer } else { TxDirection::Outgoing };
        records.push(
            TxRecord::builder(
                ASSET,
                address_id,
                TxId::new(CHAIN, hex::encode(spending.txid)),
                direction,
                Amount::from_base_units(net_piconero),
            )
            .fee(Amount::from(spending.fee_piconero))
            .confirmed_at(block.block.height, timestamp_of(block.timestamp_secs), tip)
            .outcome(TxOutcome::Success)
            .detection(TxDetection::Full)
            .build(),
        );
    }
    records
}

fn add_to_total(totals: &mut BTreeMap<([u8; 32], u32), u128>, key: ([u8; 32], u32), amount: u64) {
    *totals.entry(key).or_default() += u128::from(amount);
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
