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

impl Unread<'_> {
    fn skip(&mut self, count: usize) -> Option<()> {
        self.0 = self.0.get(count..)?;
        Some(())
    }

    fn number(&mut self, width: usize) -> Option<usize> {
        let (digits, rest) = self.0.split_at_checked(width)?;
        self.0 = rest;
        Some(digits.iter().fold(0, |number, digit| (number << 8) | usize::from(*digit)))
    }
}

fn check(bytes: &[u8]) -> Option<()> {
    let mut unread = Unread(bytes);
    unread.skip(4)?;
    let flags = unread.number(1)?;
    let has_index = flags & 0x80 != 0;
    let width = flags & 7;
    let offset_width = unread.number(1)?;
    let cell_count = unread.number(width)?;
    let root_count = unread.number(width)?;
    unread.skip(width)?;
    unread.skip(offset_width)?;
    let root = unread.number(width)?;
    if has_index {
        unread.skip(cell_count.checked_mul(offset_width)?)?;
    }
    if root_count != 1 || root >= cell_count || cell_count > MAX_CELLS {
        return None;
    }
    // A cell refers only to later ones, so one pass finds how deep each is nested.
    let mut depths = vec![0u16; cell_count];
    for index in 0..cell_count {
        let descriptor = unread.number(1)?;
        let data_bytes = unread.number(1)?.div_ceil(2);
        let reference_count = descriptor & 7;
        let has_hashes = descriptor & 0x10 != 0;
        let level_mask = descriptor >> 5;
        if reference_count > 4 {
            return None;
        }
        if has_hashes {
            let hash_count = (0..3).filter(|level| (level_mask >> level) & 1 == 1).count() + 1;
            unread.skip(hash_count * LEVEL_BYTES)?;
        }
        unread.skip(data_bytes)?;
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

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::Value;
    use tonlib_core::cell::CellBuilder;
    use tonlib_core::tlb_types::tlb::TLB as _;

    use super::*;

    /// A chain of empty cells `depth` references long.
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

    #[test]
    fn a_mainnet_bag_cut_or_changed_at_any_byte_is_refused_or_read_but_never_panics() {
        let rows: Value =
            serde_json::from_str(include_str!("../tests/fixtures/usdt_owner.json")).unwrap();
        let bytes = STANDARD.decode(rows[3]["data"].as_str().unwrap()).unwrap();
        root(&bytes).unwrap();
        for index in 0..bytes.len() {
            let _ = root(&bytes[..index]);
            for flip in [0x01, 0x10, 0x80, 0xff] {
                let mut changed = bytes.clone();
                changed[index] ^= flip;
                let _ = root(&changed);
            }
        }
    }
}
