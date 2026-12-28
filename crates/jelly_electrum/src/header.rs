use bitcoin::consensus::deserialize;
use bitcoin::{CompactTarget, Target, block};

const HEADER_BYTES: usize = 80;

/// Set when the parent chain's proof of work follows the 80 bytes. Namecoin's `AuxPoW`
/// defined it and Dogecoin adopted it.
const AUXPOW_VERSION_BIT: i32 = 1 << 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tip {
    pub height: u32,
    pub unix_seconds: u32,
}

/// Whether the header shows the work it claims, and claims at least what a real one would.
pub(crate) fn has_work(header: &block::Header, max_target: CompactTarget) -> bool {
    let target = header.target();
    target <= Target::from_compact(max_target) && header.validate_pow(target).is_ok()
}

/// A bare 80 bytes passes even on a merge-mined chain, since `ElectrumX` drops the proof
/// under a checkpoint.
pub(crate) fn header_from_hex(text: &str, is_merge_mined: bool) -> Option<block::Header> {
    let bytes = hex::decode(text.trim()).ok()?;
    let (fields, proof) = bytes.split_at_checked(HEADER_BYTES)?;
    let header: block::Header = deserialize(fields).ok()?;
    let has_proof = is_merge_mined && header.version.to_consensus() & AUXPOW_VERSION_BIT != 0;
    (proof.is_empty() || has_proof).then_some(header)
}

pub(crate) fn is_linked(heights: &[u32], headers: &[block::Header]) -> bool {
    heights.array_windows().zip(headers.array_windows()).all(
        |([lower, height], [parent, header])| {
            lower.checked_add(1) != Some(*height) || header.prev_blockhash == parent.block_hash()
        },
    )
}

#[cfg(test)]
mod tests {
    use bitcoin::consensus::serialize;

    use super::*;

    /// Mainnet block 100, from Electrum's `TestVerifyHeader`.
    const BLOCK_100: &str = "0100000095194b8567fe2e8bbda931afd01a7acd399b9325cb54683e64129bcd00000000660802c98f18fd34fd16d61c63cf447568370124ac5f3be626c2e1c3c9f0052d19a76949ffff001d33f3c25d";

    #[test]
    fn a_header_needs_the_work_it_claims_and_enough_of_it() {
        let header = header_from_hex(BLOCK_100, false).expect("a header");
        let easiest = CompactTarget::from_consensus(0x1d00_ffff);
        assert!(has_work(&header, easiest));
        assert!(!has_work(&block::Header { nonce: 42, ..header }, easiest));
        let harder = CompactTarget::from_consensus(0x1d00_eeee);
        assert!(!has_work(&block::Header { bits: harder, ..header }, easiest));
        assert!(!has_work(&header, harder), "it claims less than the chain asks for");
        let anything = CompactTarget::from_consensus(0x207f_ffff);
        assert!(!has_work(&block::Header { bits: anything, ..header }, easiest));
    }

    const MERGE_MINED: &str = include_str!("../tests/vectors/auxpow_header.json");

    fn merge_mined() -> (String, String) {
        let file: serde_json::Value = serde_json::from_str(MERGE_MINED).unwrap();
        let text =
            |key: &str| file.get(key).and_then(serde_json::Value::as_str).unwrap().to_owned();
        (text("hex"), text("hash"))
    }

    #[test]
    fn a_merge_mined_header_reads_as_its_eighty_bytes() {
        let (hex_text, hash) = merge_mined();
        assert!(hex_text.len() > HEADER_BYTES * 2, "the proof follows the header");
        let header = header_from_hex(&hex_text, true).unwrap();
        assert_eq!(header.block_hash().to_string(), hash);
        assert_ne!(header.version.to_consensus() & AUXPOW_VERSION_BIT, 0);
    }

    #[test]
    fn a_header_without_the_auxpow_bit_must_end_at_eighty_bytes() {
        let (hex_text, _) = merge_mined();
        let mut bytes = hex::decode(&hex_text).unwrap();
        let mut header: block::Header = deserialize(&bytes[..HEADER_BYTES]).unwrap();
        header.version =
            block::Version::from_consensus(header.version.to_consensus() & !AUXPOW_VERSION_BIT);
        bytes[..HEADER_BYTES].copy_from_slice(&serialize(&header));
        assert_eq!(header_from_hex(&hex::encode(&bytes), true), None);
        let fields = &bytes[..HEADER_BYTES];
        assert!(header_from_hex(&hex::encode(fields), true).is_some());
    }
}
