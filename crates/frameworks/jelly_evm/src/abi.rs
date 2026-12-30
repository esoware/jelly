use std::str;

use alloy::primitives::{Address, B256, Bytes, U256, address};
use alloy::sol;
use alloy::sol_types::{SolCall as _, SolEvent as _, SolInterface as _};
use jelly_core::TxCall;

use crate::error::EvmError;

sol! {
    interface IERC20 {
        function balanceOf(address owner) external view returns (uint256);
        function transfer(address to, uint256 value) external returns (bool);
        function decimals() external view returns (uint256);
        function name() external view returns (string);
        function symbol() external view returns (string);
        event Transfer(address indexed from, address indexed to, uint256 value);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the generated constructor takes all eight event fields"
)]
mod bor {
    alloy::sol! {
        /// Bor's system contract at `0x1010`. It logs every native coin movement,
        /// internal ones included, with itself as `token`. Its own `transfer` logs the payment
        /// once more, with POL's contract on Ethereum as `token`.
        interface IBorNativeToken {
            event LogTransfer(
                address indexed token,
                address indexed from,
                address indexed to,
                uint256 amount,
                uint256 input1,
                uint256 input2,
                uint256 output1,
                uint256 output2
            );
        }
    }
}

sol! {
    /// What moves tokens or lets someone else move them. The wallet builds only a transfer.
    interface ITokenCall {
        function transfer(address to, uint256 value);
        function transferFrom(address from, address to, uint256 value);
        function approve(address spender, uint256 value);
        function setApprovalForAll(address operator, bool approved);
    }
}

sol! {
    interface IWeth9 {
        event Deposit(address indexed dst, uint256 wad);
        event Withdrawal(address indexed src, uint256 wad);
    }
}

sol! {
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }
        struct Call3Result {
            bool success;
            bytes returnData;
        }
        function aggregate3(Call3[] calldata calls) external payable returns (Call3Result[] memory returnData);
        function getEthBalance(address addr) external view returns (uint256 balance);
        function getCurrentBlockTimestamp() external view returns (uint256 timestamp);
    }
}

sol! {
    interface IGasPriceOracle {
        function getL1FeeUpperBound(uint256 unsignedTxSize) external view returns (uint256);
        function getOperatorFee(uint256 gasUsed) external view returns (uint256);
    }
}

pub(crate) use IMulticall3::Call3Result;
pub(crate) use ITokenCall::ITokenCallCalls as TokenCall;

pub(crate) const TRANSFER_TOPIC: B256 = IERC20::Transfer::SIGNATURE_HASH;

pub(crate) const DEPOSIT_TOPIC: B256 = IWeth9::Deposit::SIGNATURE_HASH;

pub(crate) const WITHDRAWAL_TOPIC: B256 = IWeth9::Withdrawal::SIGNATURE_HASH;

pub(crate) const NATIVE_TRANSFER_TOPIC: B256 = bor::IBorNativeToken::LogTransfer::SIGNATURE_HASH;

pub(crate) const BOR_NATIVE_TOKEN: Address = address!("0x0000000000000000000000000000000000001010");

/// Deployed at this address on every supported network.
pub(crate) const MULTICALL3: Address = address!("0xcA11bde05977b3631167028862bE2a173976CA11");

pub(crate) const GAS_PRICE_ORACLE: Address = address!("0x420000000000000000000000000000000000000F");

/// Optimism's ETH from before Bedrock. It still answers with native balances but refuses transfers.
pub(crate) const LEGACY_ETH: Address = address!("0xDeadDeAddeAddEAddeadDEaDDEAdDeaDDeAD0000");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Transfer {
    pub(crate) from: Address,
    pub(crate) to: Address,
    pub(crate) value: U256,
}

pub(crate) fn balance_of_calldata(owner: Address) -> Vec<u8> {
    IERC20::balanceOfCall { owner }.abi_encode()
}

/// The wallet never builds an approval, because an allowance outlives the send.
pub(crate) fn transfer_calldata(to: Address, value: U256) -> Vec<u8> {
    IERC20::transferCall { to, value }.abi_encode()
}

/// Validated, because a contract may read an address with other bytes above it differently.
pub(crate) fn decode_token_call(calldata: &[u8]) -> Option<TokenCall> {
    TokenCall::abi_decode_validate(calldata).ok()
}

pub(crate) fn permission_call(calldata: &[u8]) -> Option<TxCall> {
    let is_granted = match decode_token_call(calldata)? {
        TokenCall::transfer(_) | TokenCall::transferFrom(_) => return None,
        TokenCall::approve(call) => !call.value.is_zero(),
        TokenCall::setApprovalForAll(call) => call.approved,
    };
    Some(if is_granted { TxCall::Approval } else { TxCall::Revocation })
}

pub(crate) fn decimals_calldata() -> Vec<u8> {
    IERC20::decimalsCall {}.abi_encode()
}

pub(crate) fn name_calldata() -> Vec<u8> {
    IERC20::nameCall {}.abi_encode()
}

pub(crate) fn symbol_calldata() -> Vec<u8> {
    IERC20::symbolCall {}.abi_encode()
}

/// Read as a full word, so a contract that answers more than a `uint8` is refused rather than
/// truncated.
pub(crate) fn decode_decimals(returned: &[u8]) -> Option<u8> {
    u8::try_from(IERC20::decimalsCall::abi_decode_returns(returned).ok()?).ok()
}

/// Tokens from before ERC-20 settled, such as MKR, answer a zero-padded `bytes32`.
pub(crate) fn decode_label(returned: &[u8]) -> Option<String> {
    if let Ok(text) = IERC20::nameCall::abi_decode_returns(returned) {
        return Some(text);
    }
    let word: &[u8; 32] = returned.try_into().ok()?;
    let end = word.iter().position(|byte| *byte == 0).unwrap_or(word.len());
    str::from_utf8(&word[..end]).ok().map(str::to_owned)
}

pub(crate) fn eth_balance_calldata(owner: Address) -> Vec<u8> {
    IMulticall3::getEthBalanceCall { addr: owner }.abi_encode()
}

pub(crate) fn block_time_calldata() -> Vec<u8> {
    IMulticall3::getCurrentBlockTimestampCall {}.abi_encode()
}

/// `None` where the contract isn't deployed.
pub(crate) fn decode_block_time(returned: &[u8]) -> Option<u64> {
    let unix_secs = IMulticall3::getCurrentBlockTimestampCall::abi_decode_returns(returned).ok()?;
    unix_secs.try_into().ok()
}

pub(crate) fn aggregate3_calldata(calls: Vec<IMulticall3::Call3>) -> Vec<u8> {
    IMulticall3::aggregate3Call { calls }.abi_encode()
}

/// A failed entry is an unknown balance, not a zero one.
pub(crate) fn call3(target: Address, call_data: Vec<u8>) -> IMulticall3::Call3 {
    IMulticall3::Call3 { target, allowFailure: true, callData: Bytes::from(call_data) }
}

pub(crate) fn decode_balance(returned: &[u8]) -> Result<U256, EvmError> {
    IERC20::balanceOfCall::abi_decode_returns(returned)
        .map_err(|source| EvmError::AbiDecode { what: "balanceOf", source })
}

/// The oracle adds the signature's size itself.
pub(crate) fn l1_fee_upper_bound_calldata(unsigned_tx_size: usize) -> Vec<u8> {
    IGasPriceOracle::getL1FeeUpperBoundCall { unsignedTxSize: U256::from(unsigned_tx_size) }
        .abi_encode()
}

pub(crate) fn decode_l1_fee(returned: &[u8]) -> Result<U256, EvmError> {
    IGasPriceOracle::getL1FeeUpperBoundCall::abi_decode_returns(returned)
        .map_err(|source| EvmError::AbiDecode { what: "getL1FeeUpperBound", source })
}

pub(crate) fn operator_fee_calldata(gas: u64) -> Vec<u8> {
    IGasPriceOracle::getOperatorFeeCall { gasUsed: U256::from(gas) }.abi_encode()
}

pub(crate) fn decode_operator_fee(returned: &[u8]) -> Result<U256, EvmError> {
    IGasPriceOracle::getOperatorFeeCall::abi_decode_returns(returned)
        .map_err(|source| EvmError::AbiDecode { what: "getOperatorFee", source })
}

pub(crate) fn decode_aggregate3(returned: &[u8]) -> Result<Vec<Call3Result>, EvmError> {
    IMulticall3::aggregate3Call::abi_decode_returns(returned)
        .map_err(|source| EvmError::AbiDecode { what: "aggregate3", source })
}

/// `None` for a malformed log or another event with the same topic zero.
pub(crate) fn decode_transfer(topics: &[B256], data: &[u8]) -> Option<Transfer> {
    let IERC20::Transfer { from, to, value } =
        IERC20::Transfer::decode_raw_log(topics.iter().copied(), data).ok()?;
    Some(Transfer { from, to, value })
}

pub(crate) fn decode_weth9(contract: Address, topics: &[B256], data: &[u8]) -> Option<Transfer> {
    let topics = topics.iter().copied();
    if let Ok(wrap) = IWeth9::Deposit::decode_raw_log(topics.clone(), data) {
        return Some(Transfer { from: contract, to: wrap.dst, value: wrap.wad });
    }
    let unwrap = IWeth9::Withdrawal::decode_raw_log(topics, data).ok()?;
    Some(Transfer { from: unwrap.src, to: contract, value: unwrap.wad })
}

pub(crate) fn decode_native_transfer(topics: &[B256], data: &[u8]) -> Option<Transfer> {
    let log =
        bor::IBorNativeToken::LogTransfer::decode_raw_log(topics.iter().copied(), data).ok()?;
    let is_movement = log.token == BOR_NATIVE_TOKEN;
    is_movement.then_some(Transfer { from: log.from, to: log.to, value: log.amount })
}

#[cfg(test)]
mod tests {
    use alloy::hex;
    use alloy::primitives::keccak256;

    use super::*;

    #[test]
    fn the_generated_selectors_are_the_published_ones() {
        assert_eq!(hex::encode(IERC20::balanceOfCall::SELECTOR), "70a08231");
        assert_eq!(hex::encode(IERC20::transferCall::SELECTOR), "a9059cbb");
        assert_eq!(hex::encode(IMulticall3::aggregate3Call::SELECTOR), "82ad56cb");
        assert_eq!(hex::encode(IMulticall3::getEthBalanceCall::SELECTOR), "4d2301cc");
        assert_eq!(hex::encode(IMulticall3::getCurrentBlockTimestampCall::SELECTOR), "0f28c97d");
        assert_eq!(
            hex::encode(TRANSFER_TOPIC),
            "ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
        );
        assert_eq!(
            hex::encode(NATIVE_TRANSFER_TOPIC),
            "e6497e3ee548a3372136af2fcb0696db31fc6cf20260707645068bd3fe97f3c4"
        );
    }

    #[test]
    fn a_transfer_calldata_is_a_selector_and_two_padded_words() {
        let to: Address = "0x5041ed759Dd4aFc3a72b8192C143F72f4724081A".parse().expect("address");
        let data = transfer_calldata(to, U256::from(1_000_000u64));
        assert_eq!(data.len(), 4 + 32 + 32);
        assert_eq!(
            hex::encode(&data),
            "a9059cbb\
             0000000000000000000000005041ed759dd4afc3a72b8192c143f72f4724081a\
             00000000000000000000000000000000000000000000000000000000000f4240"
        );
    }

    /// `transfer` and `transferFrom` as `MetaMask`'s recipient tests spell them.
    #[test]
    fn calls_that_move_tokens_or_let_others_move_them_decode_to_whom_they_name() {
        const FROM: &str = "0987654321098765432109876543210987654321";
        const TO: &str = "1234cccccccccccccccccccccccccccccccc9abc";
        const HUNDRED: &str = "0000000000000000000000000000000000000000000000000000000000000064";
        let named = |calldata: &[u8]| {
            let (kind, from, to, value) = match decode_token_call(calldata)? {
                TokenCall::transfer(call) => ("transfer", None, call.to, call.value),
                TokenCall::transferFrom(call) => ("transfer", Some(call.from), call.to, call.value),
                TokenCall::approve(call) => ("approval", None, call.spender, call.value),
                TokenCall::setApprovalForAll(call) => {
                    ("approval for all", None, call.operator, U256::from(call.approved))
                }
            };
            Some((kind, from.map(hex::encode), hex::encode(to), value))
        };
        let word = |text: &str| format!("{text:0>64}");
        for (text, kind, from, value) in [
            (format!("a9059cbb{}{HUNDRED}", word(TO)), "transfer", None, 100),
            (format!("23b872dd{}{}{HUNDRED}", word(FROM), word(TO)), "transfer", Some(FROM), 100),
            (format!("095ea7b3{}{HUNDRED}", word(TO)), "approval", None, 100),
            (format!("a22cb465{}{}", word(TO), word("1")), "approval for all", None, 1),
        ] {
            let expected = (kind, from.map(str::to_owned), TO.to_owned(), U256::from(value));
            let data = hex::decode(&text).expect("hex");
            assert_eq!(named(&data), Some(expected.clone()), "{text}");
            for length in 0..data.len() {
                assert_eq!(named(&data[..length]), None, "{length} bytes of {text}");
            }
            let trailed = [data.clone(), vec![0xff; 40]].concat();
            assert_eq!(named(&trailed), Some(expected), "a contract ignores the rest");
            let mut dirty = data;
            dirty[4] = 1;
            assert_eq!(named(&dirty), None, "a byte above the address in {text}");
        }
        assert_eq!(named(&hex::decode("d0e30db0").expect("hex")), None);
    }

    #[test]
    fn an_approval_is_told_from_a_transfer_and_from_taking_it_back() {
        const SPENDER: &str = "1234cccccccccccccccccccccccccccccccc9abc";
        let call = |selector: &str, word: &str| {
            hex::decode(format!("{selector}{SPENDER:0>64}{word:0>64}ff")).expect("hex")
        };
        for (calldata, expected) in [
            (call("095ea7b3", "64"), Some(TxCall::Approval)),
            (call("095ea7b3", "0"), Some(TxCall::Revocation)),
            (call("a22cb465", "1"), Some(TxCall::Approval)),
            (call("a22cb465", "0"), Some(TxCall::Revocation)),
            (call("a9059cbb", "64"), None),
        ] {
            assert_eq!(permission_call(&calldata), expected, "a contract ignores the last byte");
        }
    }

    #[test]
    fn a_transfer_log_decodes_from_its_topics_and_data() {
        let from: Address = "0x5041ed759Dd4aFc3a72b8192C143F72f4724081A".parse().expect("address");
        let to: Address = "0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045".parse().expect("address");
        let topics = [TRANSFER_TOPIC, from.into_word(), to.into_word()];
        let data = U256::from(2_500_000u64).to_be_bytes::<32>();
        let decoded = decode_transfer(&topics, &data).expect("a transfer");
        assert_eq!(decoded.from, from);
        assert_eq!(decoded.to, to);
        assert_eq!(decoded.value, U256::from(2_500_000u64));

        assert!(decode_transfer(&topics[..2], &data).is_none(), "a transfer has three topics");
        assert!(decode_transfer(&topics, &[]).is_none(), "a transfer carries a value word");
    }

    #[test]
    fn a_label_reads_as_a_string_or_as_padded_bytes() {
        let string = IERC20::nameCall::abi_encode_returns(&String::from("Pepe"));
        assert_eq!(decode_label(&string).as_deref(), Some("Pepe"));
        let mut word = [0u8; 32];
        word[..3].copy_from_slice(b"MKR");
        assert_eq!(decode_label(&word).as_deref(), Some("MKR"));
        for unreadable in [&[][..], &[0xff; 32], &[1; 20]] {
            assert_eq!(decode_label(unreadable), None);
        }
    }

    /// The mainnet answers of MATIC and MKR that `MetaMask`'s ERC-20 tests record. A proxy without
    /// the function answers nothing.
    #[test]
    fn a_recorded_symbol_reads_in_either_shape() {
        for (answered, symbol) in [
            (
                "0000000000000000000000000000000000000000000000000000000000000020\
                 0000000000000000000000000000000000000000000000000000000000000005\
                 4d41544943000000000000000000000000000000000000000000000000000000",
                Some("MATIC"),
            ),
            ("4d4b520000000000000000000000000000000000000000000000000000000000", Some("MKR")),
            ("", None),
        ] {
            let answered = hex::decode(answered).expect("hex");
            assert_eq!(decode_label(&answered).as_deref(), symbol);
        }
    }

    #[test]
    fn decimals_wider_than_a_byte_are_refused_rather_than_truncated() {
        let answered = |value: u64| U256::from(value).to_be_bytes::<32>();
        assert_eq!(decode_decimals(&answered(18)), Some(18));
        assert_eq!(decode_decimals(&answered(256 + 18)), None);
        assert_eq!(decode_decimals(&[]), None, "an address with no code answers nothing");
    }

    /// From Polygon block 95,473,283. The four words after the amount are both
    /// parties' balances before and after.
    #[test]
    fn a_recorded_native_transfer_log_decodes_its_parties_and_amount() {
        let topics: Vec<B256> = [
            "0xe6497e3ee548a3372136af2fcb0696db31fc6cf20260707645068bd3fe97f3c4",
            "0x0000000000000000000000000000000000000000000000000000000000001010",
            "0x000000000000000000000000950fcaf1914105544c05645a912a2003151352a0",
            "0x000000000000000000000000377bc465c0d292d4547ddeef11eaa8ce695ae6fe",
        ]
        .iter()
        .map(|topic| topic.parse().expect("a topic"))
        .collect();
        let data = hex::decode(
            "000000000000000000000000000000000000000000000000007b358c80cc177c\
             000000000000000000000000000000000000000000000002acae04bced9af4b6\
             0000000000000000000000000000000000000000000000000000000000000000\
             000000000000000000000000000000000000000000000002ac32cf306ccedd3a\
             000000000000000000000000000000000000000000000000007b358c80cc177c",
        )
        .expect("hex");
        let decoded = decode_native_transfer(&topics, &data).expect("a native transfer");
        let address = |text: &str| text.parse::<Address>().expect("an address");
        assert_eq!(decoded.from, address("0x950fcaf1914105544c05645a912a2003151352a0"));
        assert_eq!(decoded.to, address("0x377bc465c0d292d4547ddeef11eaa8ce695ae6fe"));
        assert_eq!(decoded.value, U256::from(34_680_299_707_963_260u128));
        assert_eq!(topics[0], NATIVE_TRANSFER_TOPIC);
        assert_eq!(topics[1], BOR_NATIVE_TOKEN.into_word());

        assert!(decode_native_transfer(&topics[..3], &data).is_none(), "the recipient is missing");
        assert!(decode_native_transfer(&topics, &data[..32]).is_none(), "the balances are missing");
        assert!(decode_transfer(&topics, &data).is_none(), "it is not an erc-20 transfer");
    }

    #[test]
    fn the_oracle_is_asked_for_the_l1_fee_of_an_unsigned_transaction_by_its_size() {
        assert_eq!(
            hex::encode(l1_fee_upper_bound_calldata(120)),
            format!("f1c7a58b{:064x}", 120),
            "getL1FeeUpperBound(uint256)"
        );
        let answered =
            hex::decode("000000000000000000000000000000000000000000000000000000003a0752bb")
                .unwrap();
        assert_eq!(decode_l1_fee(&answered).unwrap(), U256::from(973_558_459u64));
        assert!(decode_l1_fee(&[]).is_err(), "an empty answer is no fee");
    }

    #[test]
    fn the_oracle_is_asked_for_the_operator_fee_of_a_gas_limit() {
        assert_eq!(
            hex::encode(operator_fee_calldata(21_000)),
            format!("{}{:064x}", hex::encode(&keccak256("getOperatorFee(uint256)")[..4]), 21_000),
        );
        let answered = U256::from(7u64).to_be_bytes::<32>();
        assert_eq!(decode_operator_fee(&answered).unwrap(), U256::from(7u64));
        assert!(decode_operator_fee(&[]).is_err(), "an empty answer is no fee");
    }
}
