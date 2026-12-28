//! tonlib-core trusts the counts and indices in a bag of cells, which come from the node. Its
//! layout is <https://github.com/ton-blockchain/ton/blob/master/crypto/tl/boc.tlb>.

use tonlib_core::cell::{ArcCell, BagOfCells};

use crate::error::TonError;

/// TVM's `CellTraits::max_depth`.
const MAX_DEPTH: u16 = 1024;
/// `max_acc_state_cells` in mainnet's `size_limits_config`. A message holds an eighth of it.
const MAX_CELLS: usize = 1 << 16;
/// A level's hash and depth.
const LEVEL_BYTES: usize = 34;

pub(crate) fn root(bytes: &[u8]) -> Result<ArcCell, TonError> {
    check(bytes).ok_or(TonError::Protocol)?;
    Ok(BagOfCells::parse(bytes)?.single_root()?)
}

struct Unread<'a>(&'a [u8]);

impl<'a> Unread<'a> {
    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count)?;
        self.0 = rest;
        Some(taken)
    }

    fn number(&mut self, width: usize) -> Option<usize> {
        let digits = self.take(width)?;
        Some(digits.iter().fold(0, |number, digit| (number << 8) | usize::from(*digit)))
    }
}

fn check(bytes: &[u8]) -> Option<()> {
    let mut unread = Unread(bytes);
    unread.take(4)?;
    let flags = unread.number(1)?;
    let has_index = flags & 0x80 != 0;
    let width = flags & 7;
    let offset_width = unread.number(1)?;
    let cell_count = unread.number(width)?;
    let root_count = unread.number(width)?;
    unread.take(width)?;
    unread.take(offset_width)?;
    let root = unread.number(width)?;
    if has_index {
        unread.take(cell_count.checked_mul(offset_width)?)?;
    }
    if root_count != 1 || root >= cell_count || cell_count > MAX_CELLS {
        return None;
    }
    // A cell may refer only to later ones.
    let mut depths = vec![0u16; cell_count];
    for index in 0..cell_count {
        let descriptor = unread.number(1)?;
        let half_bytes = unread.number(1)?;
        let reference_count = descriptor & 7;
        let is_exotic = descriptor & 8 != 0;
        let has_hashes = descriptor & 0x10 != 0;
        let level_mask = descriptor >> 5;
        if reference_count > 4 {
            return None;
        }
        if has_hashes {
            let hash_count = (0..3).filter(|level| (level_mask >> level) & 1 == 1).count() + 1;
            unread.take(hash_count * LEVEL_BYTES)?;
        }
        let data = unread.take(half_bytes.div_ceil(2))?;
        if is_exotic && (half_bytes % 2 != 0 || has_excess_depth(data)) {
            return None;
        }
        let depth = depths[index] + 1;
        for _ in 0..reference_count {
            let child = unread.number(width)?;
            if child <= index || depth > MAX_DEPTH {
                return None;
            }
            let child_depth = depths.get_mut(child)?;
            *child_depth = depth.max(*child_depth);
        }
    }
    Some(())
}

/// An exotic cell is whole bytes that end in the depths it states, one for each hash. tonlib-core
/// counts on from them unchecked.
fn has_excess_depth(data: &[u8]) -> bool {
    let (_, pairs) = data.as_rchunks();
    let mut depths = pairs.iter().rev().take(data.len() / LEVEL_BYTES);
    depths.any(|depth| u16::from_be_bytes(*depth) > MAX_DEPTH)
}

#[cfg(test)]
mod tests {
    use std::thread;

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::Value;
    use tonlib_core::cell::CellBuilder;
    use tonlib_core::tlb_types::tlb::TLB as _;

    use super::*;

    fn chain(depth: u16) -> Vec<u8> {
        let mut cell = CellBuilder::new().build().unwrap();
        for _ in 0..depth {
            cell = CellBuilder::new().store_child(cell).unwrap().build().unwrap();
        }
        cell.to_boc(true).unwrap()
    }

    #[test]
    fn a_bag_is_read_down_to_the_depth_tvm_allows_and_no_deeper() {
        assert_eq!(root(&chain(MAX_DEPTH)).unwrap().cell_depth(), MAX_DEPTH);
        root(&chain(MAX_DEPTH + 1)).unwrap_err();
    }

    /// Each cell but the last refers to the next one this many times.
    fn repeating(cell_count: u16, references: u8) -> Vec<u8> {
        let mut bag = vec![0xb5, 0xee, 0x9c, 0x72, 2, 2];
        for field in [cell_count, 1, 0, 0, 0] {
            bag.extend(field.to_be_bytes());
        }
        for next in 1..cell_count {
            bag.extend([references, 0]);
            bag.extend(next.to_be_bytes().repeat(usize::from(references)));
        }
        bag.extend([0, 0]);
        bag
    }

    #[test]
    fn shared_references_do_not_multiply_the_work_and_a_long_chain_needs_little_stack() {
        assert_eq!(root(&repeating(MAX_DEPTH + 1, 4)).unwrap().cell_depth(), MAX_DEPTH);
        let refused = thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| root(&repeating(4_095, 1)).is_err())
            .unwrap();
        assert!(refused.join().unwrap());
    }

    #[test]
    fn a_pruned_branch_that_states_a_depth_tvm_never_allows_is_refused() {
        let under_a_cell = |data: &[u8], descriptor: usize| {
            let mut bag = vec![0xb5, 0xee, 0x9c, 0x72, 1, 1, 2, 1, 0, 0, 0, 1, 0, 1, 8];
            bag.push(u8::try_from(descriptor).unwrap());
            bag.extend(data);
            root(&bag)
        };
        let pruned = |head: &[u8], depths: &[u16]| {
            let hashes = [0; 32].repeat(depths.len());
            let depths: Vec<u8> = depths.iter().flat_map(|depth| depth.to_be_bytes()).collect();
            let data = [head, &hashes, &depths].concat();
            under_a_cell(&data, data.len() * 2)
        };
        // A config proof leaves the level mask out.
        pruned(&[1], &[MAX_DEPTH]).unwrap();
        pruned(&[1, 1], &[MAX_DEPTH]).unwrap();
        pruned(&[1, 3], &[MAX_DEPTH, MAX_DEPTH]).unwrap();
        for depth in [u16::MAX, MAX_DEPTH + 1] {
            pruned(&[1], &[depth]).unwrap_err();
            pruned(&[1, 1], &[depth]).unwrap_err();
            pruned(&[1, 3], &[depth, 0]).unwrap_err();
            pruned(&[1, 3], &[0, depth]).unwrap_err();
        }
        // The same 280 bits with a completion tag in a byte of its own.
        let tagged = [&[1][..], &[0; 32], &[0xff, 0, 0x80]].concat();
        under_a_cell(&tagged, 71).unwrap_err();
    }

    #[test]
    fn a_mainnet_bag_cut_or_changed_at_any_byte_is_refused_or_read_but_never_panics() {
        let rows: Value =
            serde_json::from_str(include_str!("../tests/fixtures/usdt_owner.json")).unwrap();
        let bytes = STANDARD.decode(rows[3]["data"].as_str().unwrap()).unwrap();
        root(&bytes).unwrap();
        for index in 0..bytes.len() {
            let _ = root(&bytes[..index]);
            for flip in [0x01, 0x08, 0x10, 0x80, 0xff] {
                let mut changed = bytes.clone();
                changed[index] ^= flip;
                let _ = root(&changed);
            }
        }
    }
}
