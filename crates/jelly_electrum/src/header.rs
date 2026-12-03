use bitcoin::block;
use bitcoin::consensus::deserialize;

const HEADER_BYTES: usize = 80;

/// Set when the parent chain's proof of work follows the 80 bytes. Namecoin's `AuxPoW`
/// defined it and Dogecoin adopted it.
const AUXPOW_VERSION_BIT: i32 = 1 << 8;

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
    fn trailing_bytes_are_refused_on_a_chain_that_is_not_merge_mined() {
        let (hex_text, _) = merge_mined();
        assert_eq!(header_from_hex(&hex_text, false), None);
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

    #[test]
    fn a_short_header_is_refused() {
        let (hex_text, _) = merge_mined();
        let short = hex_text.get(..(HEADER_BYTES - 1) * 2).unwrap();
        assert_eq!(header_from_hex(short, true), None);
        assert_eq!(header_from_hex("not hex", true), None);
    }
}
