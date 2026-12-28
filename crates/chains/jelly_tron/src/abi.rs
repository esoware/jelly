use alloy_primitives::{Address, B256, U256};
use alloy_sol_types::abi::AbiDecoderConfig;
use alloy_sol_types::{SolCall as _, SolEvent as _, sol};

use crate::address;
use crate::error::TronError;

sol! {
    interface ITRC20 {
        function balanceOf(address owner) external view returns (uint256);
        function transfer(address to, uint256 value) external returns (bool);
        function decimals() external view returns (uint256);
        function name() external view returns (string);
        function symbol() external view returns (string);
        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

pub(crate) const TRANSFER_SIGNATURE: &str = ITRC20::transferCall::SIGNATURE;
pub(crate) const BALANCE_OF_SIGNATURE: &str = ITRC20::balanceOfCall::SIGNATURE;
pub(crate) const DECIMALS_SIGNATURE: &str = ITRC20::decimalsCall::SIGNATURE;
pub(crate) const NAME_SIGNATURE: &str = ITRC20::nameCall::SIGNATURE;
pub(crate) const SYMBOL_SIGNATURE: &str = ITRC20::symbolCall::SIGNATURE;

const SELECTOR_BYTES: usize = ITRC20::transferCall::SELECTOR.len();
const WORD_BYTES: usize = 32;
pub(crate) const TRANSFER_CALL_BYTES: usize = SELECTOR_BYTES + 2 * WORD_BYTES;

const LEGACY_PREFIX_AT: usize = SELECTOR_BYTES + WORD_BYTES - address::TAIL_BYTES - 1;

/// Refuses trailing bytes and nonzero padding.
const STRICT: AbiDecoderConfig = AbiDecoderConfig::new().strict(true);

fn transfer_call(to: &address::Body, amount: u128) -> ITRC20::transferCall {
    ITRC20::transferCall { to: Address::from(to.tail()), value: U256::from(amount) }
}

pub(crate) fn encode_transfer(to: &address::Body, amount: u128) -> Vec<u8> {
    transfer_call(to, amount).abi_encode()
}

/// Without the selector, since `triggerconstantcontract` takes the signature separately.
pub(crate) fn transfer_args(to: &address::Body, amount: u128) -> String {
    let mut args = Vec::new();
    transfer_call(to, amount).abi_encode_raw(&mut args);
    hex::encode(args)
}

pub(crate) fn balance_of_args(owner: &address::Body) -> String {
    let mut args = Vec::new();
    ITRC20::balanceOfCall { owner: Address::from(owner.tail()) }.abi_encode_raw(&mut args);
    hex::encode(args)
}

/// Also accepts older `TronWeb` calldata, which leaves `0x41` in the last pad byte.
/// The VM reads only the low 20 bytes.
pub(crate) fn decode_transfer(data: &[u8]) -> Result<(address::Body, u128), TronError> {
    let mut calldata = data.to_vec();
    if let Some(pad) = calldata.get_mut(LEGACY_PREFIX_AT)
        && *pad == address::PREFIX
    {
        *pad = 0;
    }
    let call = ITRC20::transferCall::abi_decode_with_config(&calldata, STRICT)
        .map_err(|_| TronError::Foreign { detail: "calldata that is not a TRC-20 transfer" })?;
    let amount =
        u128::try_from(call.value).map_err(|_| TronError::Overflow { what: "the token amount" })?;
    Ok((address::Body::from_tail(&call.to.into_array()), amount))
}

pub(crate) fn decode_transfer_log(
    topics: &[String],
    data: &str,
) -> Option<(address::Body, address::Body, U256)> {
    let topics: Vec<B256> = topics.iter().map(|topic| topic.parse().ok()).collect::<Option<_>>()?;
    let log = ITRC20::Transfer::decode_raw_log(topics, &returned(data)?).ok()?;
    let body = |address: Address| address::Body::from_tail(&address.into_array());
    Some((body(log.from), body(log.to), log.value))
}

pub(crate) fn decode_balance(word_hex: &str) -> Option<u128> {
    let balance =
        ITRC20::balanceOfCall::abi_decode_returns_with_config(&returned(word_hex)?, STRICT).ok()?;
    u128::try_from(balance).ok()
}

/// Read as a full word, so a contract that answers more than a `uint8` is refused rather than
/// truncated.
pub(crate) fn decode_decimals(word_hex: &str) -> Option<u8> {
    let decimals =
        ITRC20::decimalsCall::abi_decode_returns_with_config(&returned(word_hex)?, STRICT).ok()?;
    u8::try_from(decimals).ok()
}

/// A contract copied from one older than ERC-20, such as MKR, answers a zero-padded `bytes32`.
pub(crate) fn decode_label(returned_hex: &str) -> Option<String> {
    let returned = returned(returned_hex)?;
    if let Ok(text) = ITRC20::nameCall::abi_decode_returns(&returned) {
        return Some(text);
    }
    let word: [u8; WORD_BYTES] = returned.try_into().ok()?;
    let end = word.iter().position(|byte| *byte == 0).unwrap_or(word.len());
    str::from_utf8(&word[..end]).ok().map(str::to_owned)
}

fn returned(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim();
    hex::decode(trimmed.strip_prefix("0x").unwrap_or(trimmed)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::body;
    use crate::test_util::RECIPIENT;

    fn recipient() -> address::Body {
        body(RECIPIENT)
    }

    #[test]
    fn the_signatures_and_selectors_are_the_published_ones() {
        for (signature, selector, pinned) in [
            (TRANSFER_SIGNATURE, ITRC20::transferCall::SELECTOR, "a9059cbb"),
            (BALANCE_OF_SIGNATURE, ITRC20::balanceOfCall::SELECTOR, "70a08231"),
            (DECIMALS_SIGNATURE, ITRC20::decimalsCall::SELECTOR, "313ce567"),
            (NAME_SIGNATURE, ITRC20::nameCall::SELECTOR, "06fdde03"),
            (SYMBOL_SIGNATURE, ITRC20::symbolCall::SELECTOR, "95d89b41"),
        ] {
            assert_eq!(hex::encode(selector), pinned, "{signature}");
        }
    }

    #[test]
    fn bug_a_label_is_read_as_text_or_as_a_padded_word_and_nonsense_as_nothing() {
        let word = |label: &str| format!("{:0<64}", hex::encode(label));
        let number = |value: u32| format!("{value:064x}");
        let text = [number(32), number(10), word("Tether USD")].concat();
        for (returned, label) in [
            (text, "Tether USD"),
            (word("MKR"), "MKR"),
            (word("Legacy Token"), "Legacy Token"),
            (word("LEG"), "LEG"),
            ("00".repeat(32), ""),
            ("00".repeat(40), ""),
            (number(4_096), ""),
            ([number(32), number(4_096)].concat(), ""),
        ] {
            assert_eq!(decode_label(&returned).unwrap_or_default(), label, "{returned}");
        }
    }

    #[test]
    fn an_argument_word_is_the_tail_left_padded_with_zeros() {
        assert_eq!(
            balance_of_args(&recipient()),
            "000000000000000000000000e28b3cfd4e0e909077821478e9fcb86b84be786e"
        );
    }

    #[test]
    fn calldata_round_trips_through_both_paddings_this_build_may_meet() {
        let standard = encode_transfer(&recipient(), 1_500_000);
        assert_eq!(standard.len(), TRANSFER_CALL_BYTES);
        assert_eq!(decode_transfer(&standard).expect("standard"), (recipient(), 1_500_000));
        assert_eq!(
            transfer_args(&recipient(), 1_500_000),
            hex::encode(&standard[SELECTOR_BYTES..])
        );

        let mut legacy = standard.clone();
        legacy[15] = 0x41;
        assert_eq!(decode_transfer(&legacy).expect("the older padding"), (recipient(), 1_500_000));

        let mut broken = standard;
        broken[8] = 0x11;
        assert!(
            matches!(decode_transfer(&broken), Err(TronError::Foreign { .. })),
            "a word that is not an address is refused"
        );
    }

    #[test]
    fn a_word_wider_than_the_amount_type_is_refused_rather_than_truncated() {
        let mut wide = encode_transfer(&recipient(), 1);
        wide[SELECTOR_BYTES + WORD_BYTES] = 1;
        assert!(matches!(decode_transfer(&wide), Err(TronError::Overflow { .. })));

        let mut word = [0u8; WORD_BYTES];
        word[0] = 1;
        assert_eq!(decode_balance(&hex::encode(word)), None);
        assert_eq!(decode_balance(&hex::encode(&word[..31])), None);
        assert_eq!(decode_balance(&hex::encode([0u8; WORD_BYTES + 1])), None);
        let widest = U256::from(u128::MAX).to_be_bytes::<WORD_BYTES>();
        assert_eq!(decode_balance(&hex::encode(widest)), Some(u128::MAX));
        assert_eq!(
            decode_balance("0x0000000000000000000000000000000000000000000000000000000000000007"),
            Some(7)
        );
        assert_eq!(decode_balance("not hex"), None);
    }

    #[test]
    fn calldata_of_the_wrong_length_or_selector_is_refused() {
        let is_refused =
            |calldata: &[u8]| matches!(decode_transfer(calldata), Err(TronError::Foreign { .. }));
        assert!(is_refused(&[]));
        let standard = encode_transfer(&recipient(), 1);
        assert!(is_refused(&standard[..TRANSFER_CALL_BYTES - 1]));
        let mut long = standard.clone();
        long.push(0);
        assert!(is_refused(&long));
        let mut wrong = standard;
        wrong[0] = 0xff;
        assert!(is_refused(&wrong));
    }
}
