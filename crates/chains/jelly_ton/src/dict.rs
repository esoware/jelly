//! Follows the way to one key. A dictionary can share its branches, so a few cells can spell more
//! keys than anyone could read. The layout is block.tlb's `Hashmap`.

use std::iter::repeat_with;
use std::sync::Arc;

use tonlib_core::cell::{ArcCell, Cell, CellParser, TonCellError};

/// What the leaf of `key` holds.
pub(crate) fn find(root: &ArcCell, key: &[bool]) -> Result<Option<Cell>, TonCellError> {
    let mut node = Arc::clone(root);
    let mut rest = key;
    loop {
        let mut parser = node.parser();
        let label = read_label(&mut parser, rest.len())?;
        let Some(after) = rest.strip_prefix(label.as_slice()) else {
            return Ok(None);
        };
        let Some((is_right, after)) = after.split_first() else {
            return parser.load_remaining().map(Some);
        };
        let left = parser.next_reference()?;
        let right = parser.next_reference()?;
        node = if *is_right { right } else { left };
        rest = after;
    }
}

/// Reads an `HmLabel ~n m`, where `limit` is `m`.
fn read_label(parser: &mut CellParser<'_>, limit: usize) -> Result<Vec<bool>, TonCellError> {
    // `#<= m` takes as many bits as `m` itself.
    let length_bits = (0..usize::BITS).take_while(|bit| (limit >> bit) > 0).count();
    let mut repeated = None;
    let length = if parser.load_bit()? {
        if parser.load_bit()? {
            repeated = Some(parser.load_bit()?);
        }
        usize::from(parser.load_u16(length_bits)?)
    } else {
        parser.load_unary_length()?
    };
    if length > limit {
        return Err(TonCellError::InvalidCellData(String::from(
            "a dictionary label is longer than the rest of its keys",
        )));
    }
    repeat_with(|| repeated.map_or_else(|| parser.load_bit(), Ok)).take(length).collect()
}

/// The most significant bit first.
pub(crate) fn bits(bytes: &[u8]) -> Vec<bool> {
    bytes.iter().flat_map(|byte| (0..8).rev().map(move |bit| (byte >> bit) & 1 == 1)).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tonlib_core::cell::CellBuilder;

    use super::*;

    #[test]
    fn every_key_of_a_dictionary_is_found_and_no_other() {
        // Sparse, dense, and lone keys give labels of all three forms.
        for keys in [vec![5], vec![0, 1, 2, 3, 255, 65_535], (0..300).collect::<Vec<u16>>()] {
            let entries: HashMap<u16, u16> = keys.iter().map(|key| (*key, !key)).collect();
            let mut builder = CellBuilder::new();
            let write =
                |builder: &mut CellBuilder, value: u16| builder.store_u16(16, value).map(|_| ());
            builder.store_dict_data(16, write, entries.clone()).unwrap();
            let root = builder.build().unwrap().to_arc();
            for key in (0..400u16).chain([65_535]) {
                let found = find(&root, &bits(&key.to_be_bytes())).unwrap();
                let value = found.map(|leaf| leaf.parser().load_u16(16).unwrap());
                assert_eq!(value, entries.get(&key).copied(), "{key} of {keys:?}");
            }
        }
    }
}
