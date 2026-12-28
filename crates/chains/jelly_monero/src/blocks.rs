use std::collections::BTreeMap;
use std::io;
use std::iter::once;

use monero_epee::{Epee, EpeeEntry, Type};
use monero_interface::{PrunedTransactionWithPrunableHash, UnvalidatedScannableBlock};
use monero_wallet::block::Block;
use monero_wallet::transaction::{PotentiallyPruned, Pruned, Transaction};

use crate::epee;

pub(crate) const ROUTE: &str = "get_blocks.bin";

/// As much as the library takes.
pub(crate) const ANSWER_BYTES: usize = 100 * 1024 * 1024;

/// monerod takes a `start` of zero for none at all.
pub(crate) fn request(start: u64, count: u64) -> Vec<u8> {
    epee::request(&[
        ("prune", Type::Bool as u8, &[1]),
        ("start_height", Type::Uint64 as u8, &start.to_le_bytes()),
        ("max_block_count", Type::Uint64 as u8, &count.to_le_bytes()),
    ])
}

/// Nothing in it is checked yet.
pub(crate) struct ReadBlock {
    block: Block,
    transactions: Vec<ReadTransaction>,
    first_ringct_output: Option<u64>,
}

struct ReadTransaction {
    transaction: Transaction<Pruned>,
    prunable_hash: Option<[u8; 32]>,
}

impl ReadTransaction {
    const fn needs_hash(&self) -> bool {
        matches!(self.transaction, Transaction::V2 { proofs: Some(_), .. })
    }
}

impl ReadBlock {
    /// The transactions that can't be checked against their ids without another request. Nodes
    /// of 2026 send zeros for the hash, which monero issue 10120 reports.
    pub(crate) fn unhashed(&self) -> impl Iterator<Item = [u8; 32]> {
        self.block
            .transactions
            .iter()
            .zip(&self.transactions)
            .filter(|(_, read)| read.needs_hash() && read.prunable_hash.is_none())
            .map(|(&txid, _)| txid)
    }

    /// `None` while a hash is missing.
    pub(crate) fn complete(
        self,
        hashes: &BTreeMap<[u8; 32], [u8; 32]>,
    ) -> Option<UnvalidatedScannableBlock> {
        let mut transactions = Vec::with_capacity(self.transactions.len());
        for (read, txid) in self.transactions.into_iter().zip(&self.block.transactions) {
            let hash = if read.needs_hash() {
                Some(read.prunable_hash.or_else(|| hashes.get(txid).copied())?)
            } else {
                // The library puts none beside a transaction that has none.
                matches!(read.transaction, Transaction::V2 { .. }).then_some([0; 32])
            };
            transactions.push(PrunedTransactionWithPrunableHash::new(read.transaction, hash)?);
        }
        Some(UnvalidatedScannableBlock {
            block: self.block,
            transactions,
            output_index_for_first_ringct_output: self.first_ringct_output,
        })
    }
}

/// `None` for an answer in another shape.
///
/// Reads no more than `most` blocks. monerod before 0.18.4.3 sends as many as fit, however few
/// were asked for.
pub(crate) fn read(answer: &[u8], most: u64) -> Option<Vec<ReadBlock>> {
    let most = usize::try_from(most).ok()?;
    let mut blocks = Vec::new();
    let mut indexes = Vec::new();
    let mut epee = Epee::new(answer).ok()?;
    let mut root = epee.entry().ok()?.fields().ok()?;
    while let Some(field) = root.next() {
        let (name, value) = field.ok()?;
        match name.consume() {
            b"blocks" => {
                let mut entries = value.iterate().ok()?;
                while blocks.len() < most
                    && let Some(entry) = entries.next()
                {
                    blocks.push(block_in(entry.ok()?)?);
                }
            }
            b"output_indices" => {
                let mut entries = value.iterate().ok()?;
                while indexes.len() < most
                    && let Some(entry) = entries.next()
                {
                    indexes.push(indexes_in(entry.ok()?)?);
                }
            }
            _ => {}
        }
    }
    if blocks.len() != indexes.len() {
        return None;
    }
    blocks
        .into_iter()
        .zip(indexes)
        .map(|((block, transactions), indexes)| {
            let outputs = outputs_in(&block, &transactions);
            let has_index_each =
                outputs.iter().map(|&(_, count)| count).eq(indexes.iter().map(Vec::len));
            // A transaction of version 1 counts its outputs apart, by amount.
            let mut ringct = outputs.iter().zip(&indexes).filter(|((is_ringct, _), _)| *is_ringct);
            let first_ringct_output = ringct.find_map(|(_, indexes)| indexes.first().copied());
            has_index_each.then_some(ReadBlock { block, transactions, first_ringct_output })
        })
        .collect()
}

fn block_in<'answer>(
    entry: EpeeEntry<'answer, '_, &'answer [u8]>,
) -> Option<(Block, Vec<ReadTransaction>)> {
    let mut block = None;
    let mut transactions = Vec::new();
    let mut fields = entry.fields().ok()?;
    while let Some(field) = fields.next() {
        let (name, value) = field.ok()?;
        match name.consume() {
            b"block" => {
                block = Some(whole(value.to_str().ok()?.consume(), |bytes| Block::read(bytes))?);
            }
            b"txs" => {
                let mut entries = value.iterate().ok()?;
                while let Some(entry) = entries.next() {
                    transactions.push(transaction_in(entry.ok()?)?);
                }
            }
            _ => {}
        }
    }
    let block = block.filter(|block: &Block| block.transactions.len() == transactions.len())?;
    Some((block, transactions))
}

fn transaction_in<'answer>(
    entry: EpeeEntry<'answer, '_, &'answer [u8]>,
) -> Option<ReadTransaction> {
    let mut transaction = None;
    let mut prunable_hash = None;
    let mut fields = entry.fields().ok()?;
    while let Some(field) = fields.next() {
        let (name, value) = field.ok()?;
        match name.consume() {
            b"blob" => {
                let blob = value.to_str().ok()?.consume();
                transaction = Some(whole(blob, |bytes| Transaction::<Pruned>::read(bytes))?);
            }
            b"prunable_hash" => {
                let hash = value.to_fixed_len_str(32).ok()?.consume();
                prunable_hash = Some(<[u8; 32]>::try_from(hash).ok()?);
            }
            _ => {}
        }
    }
    let prunable_hash = prunable_hash.filter(|hash| *hash != [0; 32]);
    Some(ReadTransaction { transaction: transaction?, prunable_hash })
}

/// Refuses bytes left over.
fn whole<T>(encoded: &[u8], read: impl FnOnce(&mut &[u8]) -> io::Result<T>) -> Option<T> {
    let mut left = encoded;
    let value = read(&mut left).ok()?;
    left.is_empty().then_some(value)
}

/// The indexes of a block's outputs, by transaction, the miner's first. monerod leaves out an
/// array that would be empty.
fn indexes_in<'answer>(entry: EpeeEntry<'answer, '_, &'answer [u8]>) -> Option<Vec<Vec<u64>>> {
    let mut by_transaction = Vec::new();
    let mut fields = entry.fields().ok()?;
    while let Some(field) = fields.next() {
        let (name, value) = field.ok()?;
        if name.consume() != b"indices" {
            continue;
        }
        let mut transactions = value.iterate().ok()?;
        while let Some(transaction) = transactions.next() {
            let mut indexes = Vec::new();
            let mut fields = transaction.ok()?.fields().ok()?;
            while let Some(field) = fields.next() {
                let (name, value) = field.ok()?;
                if name.consume() != b"indices" {
                    continue;
                }
                let mut outputs = value.iterate().ok()?;
                while let Some(index) = outputs.next() {
                    indexes.push(index.ok()?.to_u64().ok()?);
                }
            }
            by_transaction.push(indexes);
        }
    }
    Some(by_transaction)
}

/// Whether each transaction has `RingCT` outputs, and how many outputs, the miner's first.
fn outputs_in(block: &Block, transactions: &[ReadTransaction]) -> Vec<(bool, usize)> {
    fn outputs<P: PotentiallyPruned>(transaction: &Transaction<P>) -> (bool, usize) {
        (matches!(transaction, Transaction::V2 { .. }), transaction.prefix().outputs.len())
    }
    once(outputs(block.miner_transaction()))
        .chain(transactions.iter().map(|read| outputs(&read.transaction)))
        .collect()
}

#[cfg(test)]
mod tests {
    use monero_wallet::ed25519::CompressedPoint;
    use monero_wallet::transaction::{Input, Output, Timelock, TransactionPrefix};

    use super::*;
    use crate::fixtures::{AnsweredBlock, blocks_answer};
    use crate::pool::block_around;

    fn prefix(outputs: usize) -> TransactionPrefix {
        let key = CompressedPoint::from([1; 32]);
        let output = Output { amount: Some(5), key, view_tag: None };
        TransactionPrefix {
            additional_timelock: Timelock::None,
            inputs: vec![Input::ToKey { amount: Some(5), key_offsets: vec![1], key_image: key }],
            outputs: vec![output; outputs],
            extra: Vec::new(),
        }
    }

    fn answered(indexes: Vec<Vec<u64>>) -> AnsweredBlock {
        let old = Transaction::<Pruned>::V1 { prefix: prefix(2), signatures: () };
        let block = block_around([7; 32], old.clone(), 1_700_000).block;
        AnsweredBlock {
            block: block.serialize(),
            transactions: vec![(old.serialize(), [0; 32])],
            indexes,
        }
    }

    #[test]
    fn a_transaction_of_version_one_has_no_hash_and_no_ringct_output() {
        let answer = blocks_answer(&[answered(vec![Vec::new(), vec![90, 91]])]);
        let mut read = read(&answer, 10).expect("the answer reads");
        assert_eq!(read[0].unhashed().count(), 0, "the library checks it whole");
        let block = read.remove(0).complete(&BTreeMap::new()).expect("nothing is missing");
        assert_eq!(block.transactions.len(), 1);
        assert_eq!(block.output_index_for_first_ringct_output, None, "90 is of another count");
    }

    #[test]
    fn an_answer_whose_indexes_do_not_fit_its_outputs_is_not_read() {
        for (case, indexes) in [
            ("one output short", vec![Vec::new(), vec![90]]),
            ("one output over", vec![Vec::new(), vec![90, 91, 92]]),
            ("an index for a miner without outputs", vec![vec![89], vec![90, 91]]),
            ("one transaction short", vec![Vec::new()]),
            ("one transaction over", vec![Vec::new(), vec![90, 91], Vec::new()]),
        ] {
            assert!(read(&blocks_answer(&[answered(indexes)]), 10).is_none(), "{case}");
        }
        let mut other = answered(vec![Vec::new(), vec![90, 91]]);
        other.transactions.clear();
        assert!(read(&blocks_answer(&[other]), 10).is_none(), "a transaction is missing");
        let mut longer = answered(vec![Vec::new(), vec![90, 91]]);
        longer.block.push(0);
        assert!(read(&blocks_answer(&[longer]), 10).is_none(), "a byte is left over");
    }
}
