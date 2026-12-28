use monero_epee::{Array, Epee, EpeeEntry, EpeeError, HEADER, Type, VERSION};
use monero_interface::InterfaceError;
use monero_wallet::io::VarInt;

pub(crate) const ROUTE: &str = "get_output_distribution.bin";

/// Two million outputs fit in three bytes, and no block holds as many.
const MAX_COUNT_BYTES: usize = 3;

pub(crate) fn answer_limit(height: u64) -> usize {
    usize::try_from(height).unwrap_or(usize::MAX).saturating_add(1).saturating_mul(MAX_COUNT_BYTES)
}

/// What wallet2 sends. The library asks for eight bytes a block instead of one or two.
///
/// Always from block zero, because monerod caches one distribution and another start evicts it
/// for every wallet on the node.
pub(crate) fn request(height: u64) -> Vec<u8> {
    let fields = [
        ("amounts", Type::Uint8 as u8 | Array::Array as u8, vec![1 << 2, 0]),
        ("compress", Type::Bool as u8, vec![1]),
        ("cumulative", Type::Bool as u8, vec![0]),
        ("from_height", Type::Uint64 as u8, 0u64.to_le_bytes().to_vec()),
        ("to_height", Type::Uint64 as u8, height.to_le_bytes().to_vec()),
    ];
    let mut request = HEADER.to_vec();
    request.push(VERSION);
    let field_count = u8::try_from(fields.len()).expect("five fields");
    request.push(field_count << 2);
    for (name, kind, value) in fields {
        request.push(u8::try_from(name.len()).expect("a short name"));
        request.extend_from_slice(name.as_bytes());
        request.push(kind);
        request.extend_from_slice(&value);
    }
    request
}

/// The outputs on the chain through each block, from the first block with a `RingCT` output to
/// `height`.
pub(crate) fn read(answer: &[u8], height: u64) -> Result<Vec<u64>, InterfaceError> {
    let Counts { base, start_height, mut compressed } = counts_in(answer)?;
    let block_count = height
        .checked_sub(start_height)
        .and_then(|blocks| blocks.checked_add(1))
        .ok_or_else(|| unusable("the distribution starts past the height asked for"))?;
    let mut cumulative = Vec::with_capacity(compressed.len());
    let mut total = base;
    while !compressed.is_empty() {
        let count = <u64 as VarInt>::read(&mut compressed)
            .map_err(|_| unusable("an output count does not decode"))?;
        total = total
            .checked_add(count)
            .ok_or_else(|| unusable("the output counts add up to too much"))?;
        cumulative.push(total);
    }
    if cumulative.len() as u64 != block_count {
        return Err(unusable("the distribution does not count every block"));
    }
    Ok(cumulative)
}

struct Counts<'a> {
    base: u64,
    start_height: u64,
    /// One varint a block.
    compressed: &'a [u8],
}

fn counts_in(answer: &[u8]) -> Result<Counts<'_>, InterfaceError> {
    let mut epee = Epee::new(answer).map_err(undecodable)?;
    let mut root = epee.entry().and_then(EpeeEntry::fields).map_err(undecodable)?;
    while let Some(field) = root.next() {
        let (name, value) = field.map_err(undecodable)?;
        if name.consume() != b"distributions" {
            continue;
        }
        // `fields` refuses an array of any length but one.
        let mut fields = value.fields().map_err(undecodable)?;
        let (mut amount, mut base, mut start_height, mut compressed) = (None, None, None, None);
        while let Some(field) = fields.next() {
            let (name, value) = field.map_err(undecodable)?;
            match name.consume() {
                b"amount" => amount = Some(value.to_u64().map_err(undecodable)?),
                b"base" => base = Some(value.to_u64().map_err(undecodable)?),
                b"start_height" => start_height = Some(value.to_u64().map_err(undecodable)?),
                b"compressed_data" => {
                    compressed = Some(value.to_str().map_err(undecodable)?.consume());
                }
                _ => {}
            }
        }
        return match (amount, base, start_height, compressed) {
            (Some(0), Some(base), Some(start_height), Some(compressed)) => {
                Ok(Counts { base, start_height, compressed })
            }
            _ => Err(unusable("the answer is not a compressed distribution of RingCT outputs")),
        };
    }
    Err(unusable("the answer holds no distribution"))
}

fn undecodable(error: EpeeError) -> InterfaceError {
    InterfaceError::InvalidInterface(format!("the distribution does not decode: {error:?}"))
}

fn unusable(what: &str) -> InterfaceError {
    InterfaceError::InvalidInterface(what.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// monerod's answer, with the fields in the order it writes them.
    fn answer(
        distributions: usize,
        amount: u64,
        base: u64,
        start_height: u64,
        data: (&str, &[u8]),
    ) -> Vec<u8> {
        fn field(encoded: &mut Vec<u8>, name: &str, kind: u8, value: &[u8]) {
            encoded.push(u8::try_from(name.len()).unwrap());
            encoded.extend_from_slice(name.as_bytes());
            encoded.push(kind);
            encoded.extend_from_slice(value);
        }
        fn length(value: usize) -> [u8; 4] {
            ((u32::try_from(value).unwrap() << 2) | 2).to_le_bytes()
        }
        let (name, counts) = data;
        let mut encoded = HEADER.to_vec();
        encoded.extend_from_slice(&[VERSION, 2 << 2]);
        let kind = Type::Object as u8 | Array::Array as u8;
        field(&mut encoded, "distributions", kind, &length(distributions));
        for _ in 0..distributions {
            encoded.push(6 << 2);
            field(&mut encoded, "amount", Type::Uint64 as u8, &amount.to_le_bytes());
            field(&mut encoded, "base", Type::Uint64 as u8, &base.to_le_bytes());
            field(&mut encoded, "binary", Type::Bool as u8, &[1]);
            field(&mut encoded, "compress", Type::Bool as u8, &[1]);
            let text = [&length(counts.len())[..], counts].concat();
            field(&mut encoded, name, Type::String as u8, &text);
            field(&mut encoded, "start_height", Type::Uint64 as u8, &start_height.to_le_bytes());
        }
        field(&mut encoded, "status", Type::String as u8, b"\x08OK");
        encoded
    }

    fn data(counts: &[u8]) -> (&str, &[u8]) {
        ("compressed_data", counts)
    }

    fn compressed(counts: &[u64]) -> Vec<u8> {
        let mut encoded = Vec::new();
        for count in counts {
            VarInt::write(count, &mut encoded).unwrap();
        }
        encoded
    }

    #[test]
    fn a_compressed_distribution_adds_up_to_the_same_counts() {
        // monero's `tests/unit_tests/output_distribution.cpp`.
        for (counts, base, cumulative) in [
            (vec![0, 1, 5, 1, 4], 0, vec![0, 1, 6, 7, 11]),
            (vec![0, 1, 5, 1, 4], 20, vec![20, 21, 26, 27, 31]),
            (vec![127, 128, 16_383, 16_384], 0, vec![127, 255, 16_638, 33_022]),
            (vec![u64::MAX - 1, 1], 0, vec![u64::MAX - 1, u64::MAX]),
        ] {
            let start = 100;
            let height = start + counts.len() as u64 - 1;
            let answer = answer(1, 0, base, start, data(&compressed(&counts)));
            assert_eq!(read(&answer, height).unwrap(), cumulative, "{counts:?} from {base}");
        }
    }

    #[test]
    fn a_distribution_that_does_not_hold_what_was_asked_for_is_refused() {
        let five = compressed(&[0, 1, 5, 1, 4]);
        let too_much = compressed(&[u64::MAX, 1, 0, 0, 0]);
        let plain = [0; 40];
        for (case, answer) in [
            ("one block short", answer(1, 0, 0, 99, data(&five))),
            ("one block over", answer(1, 0, 0, 101, data(&five))),
            ("cut inside a count", answer(1, 0, 0, 100, data(&[0, 1, 5, 1, 0x84]))),
            ("a count padded with a zero byte", answer(1, 0, 0, 100, data(&[0, 1, 5, 1, 0x84, 0]))),
            ("a sum past the end of a u64", answer(1, 0, 0, 100, data(&too_much))),
            ("a start past the height", answer(1, 0, 0, 105, data(&[]))),
            ("another amount", answer(1, 1, 0, 100, data(&five))),
            ("no distribution", answer(0, 0, 0, 100, data(&five))),
            ("two distributions", answer(2, 0, 0, 100, data(&five))),
            ("not compressed", answer(1, 0, 0, 100, ("distribution", &plain))),
        ] {
            assert!(
                matches!(read(&answer, 104), Err(InterfaceError::InvalidInterface(_))),
                "{case}"
            );
        }
        let whole = answer(1, 0, 0, 100, data(&five));
        assert_eq!(read(&whole, 104).unwrap(), [0, 1, 6, 7, 11]);
        let counts_at = whole.windows(5).position(|bytes| bytes == five).unwrap();
        for end in [12, counts_at, counts_at + 3] {
            assert!(read(&whole[..end], 104).is_err(), "cut at byte {end}");
        }
    }

    #[test]
    fn the_request_is_the_one_wallet2_sends() {
        let request = request(0x0102);
        let mut epee = Epee::new(request.as_slice()).unwrap();
        let mut fields = epee.entry().unwrap().fields().unwrap();
        let mut names = Vec::new();
        while let Some(field) = fields.next() {
            let (name, value) = field.unwrap();
            let name = String::from_utf8(name.consume().to_vec()).unwrap();
            match name.as_str() {
                "amounts" => assert_eq!(value.to_u8().unwrap(), 0),
                "compress" => assert!(value.to_bool().unwrap()),
                "cumulative" => assert!(!value.to_bool().unwrap()),
                "from_height" => assert_eq!(value.to_u64().unwrap(), 0),
                "to_height" => assert_eq!(value.to_u64().unwrap(), 0x0102),
                other => panic!("nothing asks for {other}"),
            }
            names.push(name);
        }
        assert_eq!(names, ["amounts", "compress", "cumulative", "from_height", "to_height"]);
    }
}
