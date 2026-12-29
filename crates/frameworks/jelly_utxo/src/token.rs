use bitcoin::VarInt;
use bitcoin::consensus::Decodable as _;

const PREFIX_TOKEN: u8 = 0xef;

const CATEGORY_BYTES: usize = 32;

const HAS_COMMITMENT_LENGTH: u8 = 0x40;
const HAS_AMOUNT: u8 = 0x10;

pub(crate) fn locking_script(script: &[u8]) -> Option<&[u8]> {
    let (&PREFIX_TOKEN, rest) = script.split_first()? else {
        return None;
    };
    let (&bitfield, mut rest) = rest.get(CATEGORY_BYTES..)?.split_first()?;
    if bitfield & HAS_COMMITMENT_LENGTH != 0 {
        let length = VarInt::consensus_decode(&mut rest).ok()?;
        rest = rest.get(usize::try_from(length.0).ok()?..)?;
    }
    if bitfield & HAS_AMOUNT != 0 {
        VarInt::consensus_decode(&mut rest).ok()?;
    }
    Some(rest)
}

#[cfg(test)]
mod tests {
    use bitcoin::consensus::deserialize;
    use bitcoin::{Script, Transaction};
    use serde::Deserialize;

    use super::*;
    use crate::fixtures::BITCOIN_CASH;

    const VECTORS: &str = include_str!("../tests/vectors/bitcoin_cash/token_prefixes.json");

    #[derive(Deserialize)]
    struct File {
        valid: Vec<String>,
        invalid: Vec<Invalid>,
    }

    #[derive(Deserialize)]
    struct Invalid {
        prefix: String,
        why: String,
    }

    #[test]
    fn every_published_prefix_is_stepped_over_to_the_script_behind_it() {
        let file: File = serde_json::from_str(VECTORS).unwrap();
        assert_eq!(file.valid.len(), 63);
        let script = hex::decode("76a914751e76e8199196d454941c45d1b3a323f1433bd688ac").unwrap();
        for prefix in &file.valid {
            let mut bytes = hex::decode(prefix).unwrap();
            bytes.extend_from_slice(&script);
            assert_eq!(locking_script(&bytes), Some(script.as_slice()), "{prefix}");
        }
    }

    /// No node mines such an output, so reading some of these as tokens only errs on the side of
    /// holding a coin back.
    #[test]
    fn an_invalid_prefix_never_leaves_a_plain_coin_of_the_script_behind_it() {
        let file: File = serde_json::from_str(VECTORS).unwrap();
        assert_eq!(file.invalid.len(), 55);
        let script = hex::decode("76a914751e76e8199196d454941c45d1b3a323f1433bd688ac").unwrap();
        for case in &file.invalid {
            let mut bytes = hex::decode(&case.prefix).unwrap();
            bytes.extend_from_slice(&script);
            let locking = BITCOIN_CASH.locking(Script::from_bytes(&bytes));
            let is_plain = locking.script.as_bytes() == script && !locking.has_tokens;
            assert!(!is_plain, "{}: {}", case.prefix, case.why);
        }
    }

    const MAINNET: &str = include_str!("../tests/vectors/bitcoin_cash/token_transaction.json");

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Mainnet {
        tx: String,
        token_vout: usize,
        locking_script: String,
    }

    #[test]
    fn a_mainnet_token_output_steps_over_to_its_p2pkh_script() {
        let file: Mainnet = serde_json::from_str(MAINNET).unwrap();
        let tx: Transaction = deserialize(&hex::decode(&file.tx).unwrap()).unwrap();
        let output = &tx.output[file.token_vout];
        assert_eq!(output.script_pubkey.as_bytes()[0], PREFIX_TOKEN);
        assert_eq!(
            locking_script(output.script_pubkey.as_bytes()).map(hex::encode),
            Some(file.locking_script)
        );
    }

    #[test]
    fn a_script_without_a_prefix_has_no_token_locking_script() {
        let script = hex::decode("76a914751e76e8199196d454941c45d1b3a323f1433bd688ac").unwrap();
        assert_eq!(locking_script(&script), None);
        assert_eq!(locking_script(&[]), None);
    }

    #[test]
    fn a_prefix_cut_short_does_not_parse() {
        let mut bytes = vec![PREFIX_TOKEN];
        bytes.extend_from_slice(&[0xbb; CATEGORY_BYTES]);
        assert_eq!(locking_script(&bytes), None, "no bitfield");
        bytes.push(HAS_COMMITMENT_LENGTH | 0x20);
        bytes.push(0x05);
        bytes.extend_from_slice(&[0xcc; 4]);
        assert_eq!(locking_script(&bytes), None, "a commitment shorter than its length");
        bytes.truncate(1 + CATEGORY_BYTES);
        bytes.extend_from_slice(&[HAS_AMOUNT, 0xfd, 0x01]);
        assert_eq!(locking_script(&bytes), None, "a two-byte integer with one byte");
    }
}
