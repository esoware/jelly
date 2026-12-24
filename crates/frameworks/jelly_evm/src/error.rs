use alloy::primitives::Address;
use alloy::sol_types;
use jelly_core::{
    AddressError, Amount, AssetId, ChainError, ChainId, CoreError, EndpointLabel, KeyError,
    KeyKind, Rejection,
};
use jelly_net::{NetError, Outcome, json_rpc_outcome};

use crate::broadcast::BroadcastRefusal;
use crate::etherscan::HistoryRefusal;
use crate::method::Method;

/// No variant carries key material, a URL or a query string, so `Debug` output is
/// safe to log.
#[derive(Debug, thiserror::Error)]
pub enum EvmError {
    #[error(transparent)]
    Net(NetError),
    #[error("{0}")]
    Rejected(Rejection),
    #[error("{endpoint}: {method} failed with rpc error {code}: {message}")]
    Rpc { endpoint: EndpointLabel, method: Method, code: i64, message: String },
    #[error("{endpoint}: {method} reverted: {message}")]
    Reverted { endpoint: EndpointLabel, method: Method, message: String },
    #[error("{endpoint}: the log window is wider than this endpoint allows")]
    LogWindowTooWide { endpoint: EndpointLabel },
    #[error("{endpoint}: the {method} answer cannot be used: {detail}")]
    Answer { endpoint: EndpointLabel, method: Method, detail: String },
    /// No `#[from]`, so no other [`CoreError`] passes as a storage failure.
    #[error("the cursor store failed")]
    Cursor(#[source] CoreError),
    #[error("stored EVM state is unreadable")]
    UnreadableState,
    #[error("the signing account has not been restored")]
    UnwatchedSigner,

    #[error("{} is not the network this adapter serves", chain.display_name())]
    ForeignChain { chain: ChainId },
    #[error("chain id {chain_id} is not the network this adapter serves")]
    ForeignChainId { chain_id: u64 },
    #[error("{} does not belong to {}", asset.key(), chain.display_name())]
    ForeignAsset { asset: AssetId, chain: ChainId },
    #[error("that fee selection does not belong to an evm network")]
    ForeignFeeSelection,
    #[error("This address is no longer available in this wallet.")]
    NotWatched { address_id: i64 },
    #[error("Choose one address to send from.")]
    NotOneSource,
    /// The codec's refusal never quotes its input.
    #[error("Enter a valid EVM address. {0}")]
    InvalidAddress(AddressError),
    #[error("Enter a 64-digit hexadecimal transaction ID.")]
    NotATxid,
    #[error("Transaction {txid} is not pending in this wallet.")]
    NotOurs { txid: String },
    #[error("Transaction {txid} is already confirmed and cannot be replaced.")]
    AlreadyConfirmed { txid: String },
    #[error(
        "{} needed and only {} available in {}",
        needed.format(asset.decimals()),
        available.format(asset.decimals()),
        asset.symbol()
    )]
    InsufficientFunds { asset: AssetId, needed: Amount, available: Amount },

    #[error("Enter a whole decimal or 0x-prefixed hexadecimal number for {field}.")]
    NotAnInteger { field: &'static str },
    #[error("Enter hexadecimal data for {field}.")]
    NotHex { field: &'static str },
    #[error("The value for {field} exceeds the {bits}-bit limit.")]
    IntegerTooWide { field: &'static str, bits: u32 },
    #[error("the {what} does not fit in {bits} bits")]
    ValueTooWide { what: &'static str, bits: u32 },
    #[error("The gas limit of {gas_limit} exceeds the network maximum of {cap_gas}.")]
    GasAboveCap { gas_limit: u64, cap_gas: u64 },
    #[error(
        "The priority fee of {tip_wei_per_gas} wei per gas exceeds the maximum fee of {cap_wei_per_gas} wei per gas."
    )]
    TipAboveCap { tip_wei_per_gas: u128, cap_wei_per_gas: u128 },
    #[error("The value for {field} is too large to calculate the fee.")]
    FeeOverflow { field: &'static str },
    #[error(
        "To replace nonce {nonce}, set at least {min_max_fee_per_gas} wei per gas for the maximum fee and {min_priority_fee_per_gas} wei per gas for the priority fee."
    )]
    ReplacementUnderpriced { nonce: u64, min_max_fee_per_gas: u128, min_priority_fee_per_gas: u128 },
    #[error(
        "The network expects this transaction to fail, so Jelly will not send it. Check the recipient, the amount, and any custom data."
    )]
    WouldFail,

    #[error("there is no contract at {address} on {}", chain.display_name())]
    NoContract { address: Address, chain: ChainId },
    #[error("the {what} answer does not decode")]
    AbiDecode {
        what: &'static str,
        #[source]
        source: sol_types::Error,
    },

    #[error("the unsigned transaction payload is not readable")]
    Payload {
        #[source]
        source: serde_json::Error,
    },

    #[error("the history api has no key")]
    HistoryKeyMissing,
    #[error("the history api refused the request: {0}")]
    HistoryRefused(HistoryRefusal),
    #[error(
        "the history api answered in a shape this build cannot read at line {line} column {column}"
    )]
    HistoryShape { line: usize, column: usize },

    #[error("evm signing needs a secp256k1 key, not {got}")]
    WrongKeyKind { got: KeyKind },
    #[error("a secp256k1 scalar is thirty-two bytes; this is {got}")]
    WrongKeyLength { got: usize },
    #[error("the signing key does not own the sending address")]
    KeyNotOwner,
    #[error("the signature could not be produced")]
    Signing(#[source] KeyError),
    #[error("the signature carries recovery id {got}, which no typed transaction can encode")]
    UnencodableRecovery { got: u8 },
}

impl EvmError {
    pub(crate) fn answer(
        endpoint: &EndpointLabel,
        method: Method,
        detail: impl Into<String>,
    ) -> Self {
        Self::Answer { endpoint: endpoint.clone(), method, detail: detail.into() }
    }

    /// Public so a scripted [`crate::EvmNode`] classifies refusals as the shipped one
    /// does.
    pub fn from_net(method: Method, error: NetError) -> Self {
        match error {
            NetError::Rpc { endpoint, code, message } => {
                Self::from_rpc(method, endpoint, code, message)
            }
            NetError::TooLarge { endpoint, .. } | NetError::Status { endpoint, status: 413 }
                if method == Method::GetLogs =>
            {
                Self::LogWindowTooWide { endpoint }
            }
            other @ (NetError::Endpoint { .. }
            | NetError::Timeout { .. }
            | NetError::Protocol { .. }
            | NetError::TooLarge { .. }
            | NetError::Status { .. }
            | NetError::RateLimited { .. }
            | NetError::PassedOver { .. }
            | NetError::WrongNetwork { .. }
            | NetError::NoEndpoints { .. }
            | NetError::NoneReady { .. }
            | NetError::AllFailed { .. }
            | NetError::InvalidUrl { .. }
            | NetError::Defaults { .. }
            | NetError::Config { .. }) => Self::Net(other),
        }
    }

    fn from_rpc(method: Method, endpoint: EndpointLabel, code: i64, message: String) -> Self {
        if method == Method::SendRawTransaction {
            let rejection = BroadcastRefusal::classify(&message);
            if rejection != BroadcastRefusal::Unclassified {
                return Self::Rejected(rejection.into_rejection(&message));
            }
        }
        if method == Method::GetLogs && is_range_complaint(&message) {
            return Self::LogWindowTooWide { endpoint };
        }
        if is_revert(&message) {
            return Self::Reverted { endpoint, method, message };
        }
        Self::Rpc { endpoint, method, code, message }
    }

    pub(crate) const fn is_window_too_wide(&self) -> bool {
        matches!(*self, Self::LogWindowTooWide { .. })
    }

    pub(crate) const fn is_transient(&self) -> bool {
        match *self {
            Self::Net(NetError::Status { status, .. }) => status >= 500,
            Self::Net(_)
            | Self::HistoryRefused(HistoryRefusal::RateLimited | HistoryRefusal::Busy) => true,
            Self::HistoryRefused(
                HistoryRefusal::InvalidKey
                | HistoryRefusal::ChainNotCovered
                | HistoryRefusal::BadQuery
                | HistoryRefusal::Unclassified,
            )
            | Self::Rejected(_)
            | Self::Rpc { .. }
            | Self::Reverted { .. }
            | Self::LogWindowTooWide { .. }
            | Self::Answer { .. }
            | Self::Cursor(_)
            | Self::UnreadableState
            | Self::UnwatchedSigner
            | Self::ForeignChain { .. }
            | Self::ForeignChainId { .. }
            | Self::ForeignAsset { .. }
            | Self::ForeignFeeSelection
            | Self::NotWatched { .. }
            | Self::NotOneSource
            | Self::InvalidAddress(_)
            | Self::NotATxid
            | Self::NotOurs { .. }
            | Self::AlreadyConfirmed { .. }
            | Self::InsufficientFunds { .. }
            | Self::NotAnInteger { .. }
            | Self::NotHex { .. }
            | Self::IntegerTooWide { .. }
            | Self::ValueTooWide { .. }
            | Self::GasAboveCap { .. }
            | Self::TipAboveCap { .. }
            | Self::FeeOverflow { .. }
            | Self::ReplacementUnderpriced { .. }
            | Self::WouldFail
            | Self::NoContract { .. }
            | Self::AbiDecode { .. }
            | Self::Payload { .. }
            | Self::HistoryKeyMissing
            | Self::HistoryShape { .. }
            | Self::WrongKeyKind { .. }
            | Self::WrongKeyLength { .. }
            | Self::KeyNotOwner
            | Self::Signing(_)
            | Self::UnencodableRecovery { .. } => false,
        }
    }
}

impl From<EvmError> for ChainError {
    fn from(error: EvmError) -> Self {
        match error {
            EvmError::Net(inner) => inner.into(),
            EvmError::Rejected(rejection) => Self::Rejected(rejection),
            EvmError::Cursor(source) => Self::internal("evm cursor storage", source),
            error @ EvmError::UnreadableState => Self::internal("evm stored state", error),
            EvmError::InsufficientFunds { asset, needed, available } => {
                Self::InsufficientFunds { asset, needed, available }
            }

            error @ (EvmError::Rpc { .. }
            | EvmError::Reverted { .. }
            | EvmError::LogWindowTooWide { .. }
            | EvmError::Answer { .. }
            | EvmError::NoContract { .. }
            | EvmError::AbiDecode { .. }
            | EvmError::HistoryRefused(_)
            | EvmError::HistoryShape { .. }
            | EvmError::ValueTooWide { .. }) => Self::rpc(error),

            error @ (EvmError::ForeignChain { .. }
            | EvmError::ForeignChainId { .. }
            | EvmError::ForeignAsset { .. }
            | EvmError::ForeignFeeSelection
            | EvmError::HistoryKeyMissing) => Self::unsupported(error),

            error @ EvmError::InvalidAddress(_) => Self::invalid_address(error),

            error @ (EvmError::NotWatched { .. }
            | EvmError::NotOneSource
            | EvmError::NotATxid
            | EvmError::NotOurs { .. }
            | EvmError::AlreadyConfirmed { .. }
            | EvmError::NotAnInteger { .. }
            | EvmError::NotHex { .. }
            | EvmError::IntegerTooWide { .. }
            | EvmError::GasAboveCap { .. }
            | EvmError::TipAboveCap { .. }
            | EvmError::FeeOverflow { .. }
            | EvmError::ReplacementUnderpriced { .. }
            | EvmError::WouldFail) => Self::invalid_input(error),

            error @ (EvmError::WrongKeyKind { .. }
            | EvmError::WrongKeyLength { .. }
            | EvmError::KeyNotOwner
            | EvmError::Signing(_)
            | EvmError::UnencodableRecovery { .. }) => Self::signing(error),

            error @ (EvmError::UnwatchedSigner | EvmError::Payload { .. }) => {
                Self::internal("evm adapter", error)
            }
        }
    }
}

/// For idempotent reads.
pub(crate) fn classify(error: &NetError) -> Outcome {
    match *error {
        NetError::Rpc { code, ref message, .. } => {
            if code == GETH_REVERT_CODE || is_revert(message) {
                Outcome::Fail
            } else {
                json_rpc_outcome(code)
            }
        }
        NetError::Endpoint { .. }
        | NetError::Timeout { .. }
        | NetError::Protocol { .. }
        | NetError::TooLarge { .. }
        | NetError::Status { .. }
        | NetError::RateLimited { .. }
        | NetError::PassedOver { .. }
        | NetError::WrongNetwork { .. }
        | NetError::NoEndpoints { .. }
        | NetError::NoneReady { .. }
        | NetError::AllFailed { .. }
        | NetError::InvalidUrl { .. }
        | NetError::Defaults { .. }
        | NetError::Config { .. } => Outcome::Rotate,
    }
}

/// A window complaint or an oversized answer fails at once so the window shrinks, instead of
/// costing a request per endpoint. OP Labs and `QuickNode` complain with HTTP 413.
///
/// A host that won't serve logs is skipped without a penalty, so it stays up for the balance reads
/// that follow. Hosts also word limits of their own as invalid params.
pub(crate) fn classify_logs(error: &NetError) -> Outcome {
    match *error {
        NetError::Rpc { ref message, .. } if is_range_complaint(message) => Outcome::Fail,
        NetError::Rpc { ref message, .. } if is_log_refusal(message) => Outcome::Skip,
        NetError::TooLarge { .. } | NetError::Status { status: 413, .. } => Outcome::Fail,
        NetError::Rpc { code: INVALID_PARAMS_CODE, .. } | NetError::Status { status: 403, .. } => {
            Outcome::Skip
        }
        NetError::Endpoint { .. }
        | NetError::Timeout { .. }
        | NetError::Protocol { .. }
        | NetError::Status { .. }
        | NetError::RateLimited { .. }
        | NetError::Rpc { .. }
        | NetError::PassedOver { .. }
        | NetError::WrongNetwork { .. }
        | NetError::NoEndpoints { .. }
        | NetError::NoneReady { .. }
        | NetError::AllFailed { .. }
        | NetError::InvalidUrl { .. }
        | NetError::Defaults { .. }
        | NetError::Config { .. } => classify(error),
    }
}

/// A classified refusal counts as an answer, so the typed rejection reaches the
/// caller instead of an all-endpoints-failed report.
pub(crate) fn classify_broadcast(error: &NetError) -> Outcome {
    match *error {
        NetError::Rpc { ref message, .. } => {
            if BroadcastRefusal::classify(message) == BroadcastRefusal::Unclassified {
                Outcome::Rotate
            } else {
                Outcome::Accept
            }
        }
        NetError::Endpoint { .. }
        | NetError::Timeout { .. }
        | NetError::Protocol { .. }
        | NetError::TooLarge { .. }
        | NetError::Status { .. }
        | NetError::RateLimited { .. }
        | NetError::PassedOver { .. }
        | NetError::WrongNetwork { .. }
        | NetError::NoEndpoints { .. }
        | NetError::NoneReady { .. }
        | NetError::AllFailed { .. }
        | NetError::InvalidUrl { .. }
        | NetError::Defaults { .. }
        | NetError::Config { .. } => Outcome::Rotate,
    }
}

/// No provider gives this a code. A bare `limit exceeded` doesn't count, because the
/// BNB Chain data seeds send it for every `eth_getLogs` at any width.
fn is_range_complaint(message: &str) -> bool {
    const NEEDLES: [&str; 11] = [
        "block range",
        "range is too large",
        "ranges over",
        "query returned more than",
        "more than 10000 results",
        "response size exceed",
        "query timeout exceeded",
        "too many results",
        "exceeds max results",
        "up to a 1000 blocks range",
        "exceed maximum block range",
    ];
    let text = message.to_ascii_lowercase();
    !is_behind_head(&text) && NEEDLES.iter().any(|needle| text.contains(needle))
}

/// A refusal no window would fix. The BNB Chain data seeds answer a bare
/// `limit exceeded` to every log query, and a pruned node answers `header not found`
/// below the history it keeps.
fn is_log_refusal(message: &str) -> bool {
    let text = message.trim().to_ascii_lowercase();
    text == "limit exceeded" || text.contains("header not found") || is_behind_head(&text)
}

/// Gateways such as Pocket Network's can route to a backend far behind the tip, whose
/// refusal names the block range though the width is fine. Bor calls such a range invalid.
fn is_behind_head(lowercase: &str) -> bool {
    lowercase.contains("beyond current head") || lowercase.contains("invalid block range params")
}

/// Contracts older than `REVERT` fail on `INVALID` or a bad jump. Geth and reth word those
/// differently.
fn is_revert(message: &str) -> bool {
    const NEEDLES: [&str; 6] = [
        "execution reverted",
        "gas required exceeds allowance",
        "invalid opcode: invalid",
        "invalidfeopcode",
        "invalid jump destination",
        "evm error: invalidjump",
    ];
    let text = message.to_ascii_lowercase();
    NEEDLES.iter().any(|needle| text.contains(needle))
}

const GETH_REVERT_CODE: i64 = 3;

const INVALID_PARAMS_CODE: i64 = -32_602;

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;

    use super::*;

    fn rpc(code: i64, message: &str) -> NetError {
        NetError::Rpc { endpoint: endpoint(), code, message: message.to_owned() }
    }

    #[test]
    fn the_same_wording_means_different_things_to_different_methods() {
        let already = "already known";
        assert!(matches!(
            EvmError::from_net(Method::SendRawTransaction, rpc(-32000, already)),
            EvmError::Rejected(_)
        ));
        assert!(matches!(
            EvmError::from_net(Method::Call, rpc(-32000, already)),
            EvmError::Rpc { .. }
        ));

        let wide = "eth_getLogs block range is too large";
        assert!(matches!(
            EvmError::from_net(Method::GetLogs, rpc(-32000, wide)),
            EvmError::LogWindowTooWide { .. }
        ));
        assert!(matches!(
            EvmError::from_net(Method::Call, rpc(-32000, wide)),
            EvmError::Rpc { .. }
        ));
    }

    #[test]
    fn a_revert_is_named_whatever_method_produced_it() {
        for method in Method::ALL {
            let error = EvmError::from_net(method, rpc(3, "execution reverted"));
            if method == Method::SendRawTransaction {
                assert!(matches!(error, EvmError::Rejected(_)), "{method}");
                continue;
            }
            assert!(matches!(error, EvmError::Reverted { .. }), "{method}");
        }
    }

    #[test]
    fn an_unclassified_send_refusal_keeps_its_code_and_rotates() {
        let error =
            EvmError::from_net(Method::SendRawTransaction, rpc(-32099, "brand new wording"));
        assert!(matches!(error, EvmError::Rpc { code: -32099, .. }), "{error:?}");
        assert_eq!(classify_broadcast(&rpc(-32099, "brand new wording")), Outcome::Rotate);
        assert_eq!(classify_broadcast(&rpc(-32000, "nonce too low")), Outcome::Accept);
    }

    #[test]
    fn the_standard_codes_and_a_revert_stop_a_read_and_anything_else_rotates() {
        for code in [-32700, -32600, -32601, -32602, 3] {
            assert_eq!(classify(&rpc(code, "whatever")), Outcome::Fail, "{code}");
        }
        for code in [-32000, -32005, -32010, -32603, 0] {
            assert_eq!(classify(&rpc(code, "internal error")), Outcome::Rotate, "{code}");
        }
        assert_eq!(classify(&rpc(-32000, "execution reverted")), Outcome::Fail);
        assert_eq!(classify(&NetError::NoEndpoints { chain: ChainId::Ethereum }), Outcome::Rotate);
    }

    #[test]
    fn only_the_log_classifier_stops_the_walk_on_a_window_complaint() {
        let error = rpc(-32005, "query returned more than 10000 results");
        assert_eq!(classify(&error), Outcome::Rotate);
        assert_eq!(classify_logs(&error), Outcome::Fail);
    }

    #[test]
    fn an_answer_past_the_size_cap_narrows_a_log_window_and_rotates_any_other_read() {
        let oversized = || NetError::TooLarge { endpoint: endpoint(), max_bytes: 1024 };
        assert_eq!(classify_logs(&oversized()), Outcome::Fail);
        assert!(EvmError::from_net(Method::GetLogs, oversized()).is_window_too_wide());

        assert_eq!(classify(&oversized()), Outcome::Rotate);
        let error = EvmError::from_net(Method::GetBalance, oversized());
        assert!(matches!(error, EvmError::Net(NetError::TooLarge { .. })), "{error:?}");
    }

    #[test]
    fn a_host_that_serves_no_logs_is_skipped_rather_than_shrinking_the_window() {
        let refusal = rpc(-32005, "limit exceeded");
        assert_eq!(classify_logs(&refusal), Outcome::Skip);
        let error = EvmError::from_net(Method::GetLogs, refusal);
        assert!(!error.is_window_too_wide(), "{error:?}");
    }

    #[test]
    fn a_host_behind_the_tip_is_skipped_rather_than_shrinking_the_window() {
        let behind = rpc(
            -32602,
            "block range extends beyond current head block: requested 52597358, head 52537347",
        );
        assert_eq!(classify_logs(&behind), Outcome::Skip);
        let error = EvmError::from_net(Method::GetLogs, behind);
        assert!(!error.is_window_too_wide(), "{error:?}");
    }

    /// A public node answers HTTP 403 to a log query below its recent window or naming
    /// too many contracts.
    #[test]
    fn a_host_without_the_history_a_log_query_needs_is_skipped() {
        let archive = NetError::Status { endpoint: endpoint(), status: 403 };
        assert_eq!(classify_logs(&archive), Outcome::Skip);
        assert_eq!(classify(&archive), Outcome::Rotate);
        assert_eq!(classify_logs(&rpc(-32000, "header not found")), Outcome::Skip);
        assert_eq!(classify_logs(&rpc(-32000, "rate limit exceeded")), Outcome::Rotate);
    }

    #[test]
    fn a_log_window_complaint_is_never_read_as_a_send_refusal() {
        // Range complaints also say `too large`, so the oversized row matches
        // whole phrases only.
        for message in [
            "eth_getLogs block range is too large, max 1000",
            "query returned more than 10000 results",
            "Log response size exceeded",
        ] {
            assert_eq!(
                BroadcastRefusal::classify(message),
                BroadcastRefusal::Unclassified,
                "{message}"
            );
            assert!(is_range_complaint(message), "{message}");
        }
    }

    #[test]
    fn a_range_complaint_is_recognized_in_every_wording_providers_use() {
        for message in [
            "eth_getLogs block range is too large, max 1000",
            "query returned more than 10000 results",
            "Log response size exceeded. You can make eth_getLogs requests with up to a 1000 blocks range",
            "Block range limit exceeded.",
        ] {
            assert!(is_range_complaint(message), "{message}");
        }
        for message in ["nonce too low", "execution reverted", "internal error"] {
            assert!(!is_range_complaint(message), "{message}");
        }
    }

    #[test]
    fn a_revert_is_read_from_its_wording() {
        assert!(is_revert("execution reverted: ERC20: insufficient allowance"));
        assert!(is_revert("gas required exceeds allowance (30000000)"));
        assert!(!is_revert("nonce too low"));
    }

    /// The answer of OP Labs' and `QuickNode`'s endpoints to a window over their 10,000 blocks.
    #[test]
    fn bug_a_log_window_refused_with_http_413_is_narrowed() {
        let refusal = || NetError::Status { endpoint: endpoint(), status: 413 };
        assert!(
            EvmError::from_net(Method::GetLogs, refusal()).is_window_too_wide(),
            "the log walk halves its window only for this error"
        );
        assert_eq!(classify_logs(&refusal()), Outcome::Fail, "so the window shrinks at once");
    }

    /// 48 Club's and Tenderly's public nodes, which Jelly ships, word their own limits this way.
    #[test]
    fn bug_a_limit_of_one_log_host_does_not_keep_the_query_from_the_others() {
        for message in [
            "only the latest 250 blocks are served: fromBlock must be >= 141242122",
            "invalid params",
        ] {
            assert_ne!(
                classify_logs(&rpc(-32602, message)),
                Outcome::Fail,
                "another host serves this query: {message}"
            );
        }
    }

    /// Bor's `errInvalidBlockRange`, which it answers to a window past its head.
    #[test]
    fn bug_a_bor_host_behind_the_tip_is_skipped_rather_than_shrinking_the_window() {
        let behind = || rpc(-32000, "invalid block range params");
        let error = EvmError::from_net(Method::GetLogs, behind());
        assert!(!error.is_window_too_wide(), "a narrower window ends at the same tip: {error:?}");
        assert_eq!(classify_logs(&behind()), Outcome::Skip);
    }

    /// The wording of geth and reth for `USDT`, whose `SafeMath` asserts instead of reverting.
    #[test]
    fn bug_a_call_that_hits_an_invalid_opcode_fails_everywhere_and_is_named_a_revert() {
        for (code, message) in
            [(-32000, "invalid opcode: INVALID"), (-32003, "EVM error: InvalidFEOpcode")]
        {
            assert_eq!(
                classify(&rpc(code, message)),
                Outcome::Fail,
                "every node runs the call the same way, so none is to blame: {message}"
            );
            let error = EvmError::from_net(Method::EstimateGas, rpc(code, message));
            assert!(matches!(error, EvmError::Reverted { .. }), "{error:?}");
        }
    }
}
