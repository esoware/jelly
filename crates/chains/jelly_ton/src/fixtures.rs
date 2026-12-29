use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::{Index, select};
use tonlib_core::cell::{ArcCell, Cell};
use tonlib_core::types::TonAddress;

use crate::address::TonDestination;
use crate::tx::AccountTx;

const MAX_CELL_BITS: usize = 1_023;

pub(crate) fn address(text: &str) -> TonAddress {
    TonDestination::parse(text).unwrap().address
}

/// Fixtures are real mainnet history from toncenter's `getTransactions`, newest first.
pub(crate) fn rows(text: &str) -> Vec<AccountTx> {
    serde_json::from_str(text).unwrap()
}

/// One of the recorded trees with the bits or the references of one of its cells changed. Only
/// what a cell can hold comes out.
pub(crate) fn changed_cells(recordings: Vec<ArcCell>) -> impl Strategy<Value = ArcCell> {
    let path = vec(0..5usize, 0..6);
    let change = (0..7u8, any::<Index>(), 1..=64usize);
    (select(recordings), path, change)
        .prop_filter_map("no cell holds it", |(cell, path, change)| changed(&cell, &path, change))
}

fn changed(cell: &Cell, path: &[usize], change: (u8, Index, usize)) -> Option<ArcCell> {
    let mut bits: Vec<bool> = crate::dict::bits(cell.data());
    bits.truncate(cell.bit_len());
    let mut references = cell.references().to_vec();
    let (kind, at, count) = change;
    if let Some((next, rest)) = path.split_first()
        && let Some(child) = references.get_mut(*next)
    {
        *child = changed(child, rest, change)?;
    } else if kind < 5 {
        let at = at.index(bits.len() + 1);
        let end = bits.len().min(at + count);
        match kind {
            0 => bits[at..end].iter_mut().take(1).for_each(|bit| *bit = !*bit),
            1 => bits[at..end].fill(true),
            2 => bits[at..end].fill(false),
            3 => drop(bits.drain(at..end)),
            _ => drop(bits.splice(at..at, vec![true; count])),
        }
    } else if kind == 5 {
        references.pop()?;
    } else {
        references.insert(0, references.last().cloned()?);
    }
    if bits.len() > MAX_CELL_BITS || references.len() > 4 {
        return None;
    }
    let bytes = bits.chunks(8).map(|byte| {
        byte.iter().enumerate().fold(0, |byte, (index, bit)| byte | (u8::from(*bit) << (7 - index)))
    });
    let cell = Cell::new(bytes.collect(), bits.len(), references, cell.is_exotic());
    cell.ok().map(Cell::to_arc)
}
