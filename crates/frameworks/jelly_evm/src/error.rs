use alloy::primitives::Address;
use alloy::sol_types;
use jelly_core::{
    AddressError, Amount, AssetId, ChainError, ChainId, CoreError, EndpointLabel, FailureKind,
    KeyError, Rejection,
};
use jelly_net::{NetError, Outcome};

use crate::broadcast::BroadcastRefusal;
use crate::etherscan::HistoryRefusal;
use crate::method::Method;
use crate::units::gwei;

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
    #[error(
        "This address is the token's own contract, and tokens sent to it would be lost. Enter the recipient's address instead."
    )]
    OwnContract,
    #[error("Custom data cannot go with a token. Choose {} instead.", chain.coin().symbol())]
    DataWithToken { chain: ChainId },
    #[error(
        "This token's contract answers with other decimals than when you added it. Remove the token and add it again."
    )]
    Rescaled,
    #[error("Enter a 64-digit hexadecimal transaction ID.")]
    NotATxid,
    #[error("Transaction {txid} is not pending in this wallet.")]
    NotOurs { txid: String },
    #[error("Transaction {txid} is already confirmed and cannot be replaced.")]
    AlreadyConfirmed { txid: String },
    #[error("Nonce {nonce} has already been used, so this transaction can no longer be replaced.")]
    NonceUsed { nonce: u64 },
    #[error("insufficient funds")]
    InsufficientFunds { asset: AssetId, needed: Amount, available: Amount },

    #[error("Enter a whole decimal number for {field}.")]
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
        "The priority fee of {} per gas exceeds the maximum fee of {} per gas.",
        gwei(*tip_wei_per_gas),
        gwei(*cap_wei_per_gas)
    )]
    TipAboveCap { tip_wei_per_gas: u128, cap_wei_per_gas: u128 },
    #[error("The value for {field} is too large to calculate the fee.")]
    FeeOverflow { field: &'static str },
    #[error(
        "To replace nonce {nonce}, raise the {}.",
        least_price(*min_max_fee_per_gas, *min_priority_fee_per_gas)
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

    #[error("the unsigned transaction is not one this build made")]
    Payload,

    #[error("the history api refused the request: {0}")]
    HistoryRefused(HistoryRefusal),
    #[error("the history api answered in a shape this build cannot read")]
    HistoryShape,

    #[error("the signing key does not own the sending address")]
    KeyNotOwner,
    #[error("the signature could not be produced")]
    Signing(#[source] KeyError),
    /// Only where R's x-coordinate is at or above the curve order, about once in 2^128 signatures.
    #[error("the signature carries a recovery id that no typed transaction can encode")]
    UnencodableRecovery,
}

/// BNB Smart Chain's form sets both to one gas price.
fn least_price(max_fee_wei: u128, tip_wei: u128) -> String {
    let tip = gwei(tip_wei);
    if max_fee_wei == tip_wei {
        return format!("gas price to at least {tip}");
    }
    let max_fee = gwei(max_fee_wei);
    format!("fee per gas to at least {max_fee} and the priority fee to at least {tip}")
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
            // A narrower window helps only once no host served this one, a slow host included.
            NetError::AllFailed { ref attempts, .. }
                if method == Method::GetLogs
                    && let Some(refused) = attempts.iter().find(|attempt| {
                        attempt.kind == FailureKind::Timeout || is_range_complaint(&attempt.message)
                    }) =>
            {
                Self::LogWindowTooWide { endpoint: refused.endpoint.clone() }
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
        if is_revert(code, &message) {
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
            Self::Net(_) | Self::HistoryRefused(HistoryRefusal::RateLimited) => true,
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
            | Self::OwnContract
            | Self::DataWithToken { .. }
            | Self::Rescaled
            | Self::NotATxid
            | Self::NotOurs { .. }
            | Self::AlreadyConfirmed { .. }
            | Self::NonceUsed { .. }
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
            | Self::Payload
            | Self::HistoryShape
            | Self::KeyNotOwner
            | Self::Signing(_)
            | Self::UnencodableRecovery => false,
        }
    }
}

impl From<EvmError> for ChainError {
    fn from(error: EvmError) -> Self {
        match error {
            EvmError::Net(inner) => inner.into(),
            EvmError::Rejected(rejection) => Self::Rejected(rejection),
            EvmError::Cursor(source) => source.into(),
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
            | EvmError::HistoryShape
            | EvmError::ValueTooWide { .. }) => Self::rpc(error),

            error @ (EvmError::ForeignChain { .. }
            | EvmError::ForeignChainId { .. }
            | EvmError::ForeignAsset { .. }
            | EvmError::ForeignFeeSelection) => Self::unsupported(error),

            error @ EvmError::InvalidAddress(_) => Self::invalid_address(error),

            error @ (EvmError::NotWatched { .. }
            | EvmError::NotOneSource
            | EvmError::OwnContract
            | EvmError::DataWithToken { .. }
            | EvmError::Rescaled
            | EvmError::NotATxid
            | EvmError::NotOurs { .. }
            | EvmError::AlreadyConfirmed { .. }
            | EvmError::NonceUsed { .. }
            | EvmError::NotAnInteger { .. }
            | EvmError::NotHex { .. }
            | EvmError::IntegerTooWide { .. }
            | EvmError::GasAboveCap { .. }
            | EvmError::TipAboveCap { .. }
            | EvmError::FeeOverflow { .. }
            | EvmError::ReplacementUnderpriced { .. }
            | EvmError::WouldFail) => Self::invalid_input(error),

            error @ (EvmError::KeyNotOwner
            | EvmError::Signing(_)
            | EvmError::UnencodableRecovery) => Self::signing(error),

            error @ (EvmError::UnwatchedSigner | EvmError::Payload) => {
                Self::internal("evm adapter", error)
            }
        }
    }
}

/// For idempotent reads. The requests are known to be valid, so a refusal of one describes the host.
pub(crate) fn classify(error: &NetError) -> Outcome {
    match *error {
        NetError::Rpc { code, ref message, .. } => match code {
            _ if is_revert(code, message) => Outcome::Fail,
            -32_602..=-32_600 => Outcome::Skip,
            _ => Outcome::Rotate,
        },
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
        | NetError::Config { .. } => Outcome::Rotate,
    }
}

/// For receipts too, since `PublicNode` refuses those with HTTP 403.
///
/// A host that won't serve logs, or only fewer blocks of them, is skipped without a penalty, so it
/// stays up for the balance reads that follow. OP Labs and `QuickNode` complain with HTTP 413, and
/// Sentio with HTTP 429.
pub(crate) fn classify_logs(error: &NetError) -> Outcome {
    match *error {
        NetError::Rpc { ref message, .. }
            if is_range_complaint(message) || is_log_refusal(message) =>
        {
            Outcome::Skip
        }
        NetError::RateLimited { .. } if caps_log_blocks(error) => Outcome::Skip,
        NetError::TooLarge { .. } | NetError::Status { status: 403 | 413, .. } => Outcome::Skip,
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
        | NetError::Config { .. } => Outcome::Rotate,
    }
}

/// No provider gives this a code. A bare `limit exceeded` doesn't count, because the
/// BNB Chain data seeds send it for every `eth_getLogs` at any width.
fn is_range_complaint(message: &str) -> bool {
    const NEEDLES: [&str; 12] = [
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
        // How `jelly_net` words HTTP 413 and an oversized answer.
        "http 413",
        "response is larger than",
    ];
    let text = message.to_ascii_lowercase();
    !is_behind_head(&text) && NEEDLES.iter().any(|needle| text.contains(needle))
}

/// A refusal no window would fix. A pruned node answers `header not found` below the history it
/// keeps.
fn is_log_refusal(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    serves_no_logs(&text) || text.contains("header not found") || is_behind_head(&text)
}

/// The BNB Chain data seeds answer these to every log query, the longer one in a batch.
fn serves_no_logs(lowercase: &str) -> bool {
    lowercase.trim() == "limit exceeded"
        || lowercase.contains("eth_getlogs in batch triggered rate limit")
}

/// Sentio's answer to a log query over more than 100 blocks, however idle the caller was.
fn caps_log_blocks(error: &NetError) -> bool {
    matches!(error, NetError::RateLimited { retry_after: None, message: Some(message), .. }
        if message.contains("eth_getLogs is limited to"))
}

/// Whether the host would refuse the next log or receipt read too.
pub(crate) fn is_outright_refusal(error: &NetError) -> bool {
    if let NetError::Rpc { message, .. } = error {
        return serves_no_logs(&message.to_ascii_lowercase());
    }
    matches!(error, NetError::Status { status: 403, .. }) || caps_log_blocks(error)
}

/// Gateways such as Pocket Network's can route to a backend far behind the tip, whose
/// refusal names the block range though the width is fine. Bor calls such a range invalid.
fn is_behind_head(lowercase: &str) -> bool {
    lowercase.contains("beyond current head") || lowercase.contains("invalid block range params")
}

/// Contracts older than `REVERT` fail on `INVALID` or a bad jump, in geth's or reth's wording.
fn is_revert(code: i64, message: &str) -> bool {
    const NEEDLES: [&str; 6] = [
        "execution reverted",
        "gas required exceeds allowance",
        "invalid opcode: invalid",
        "invalidfeopcode",
        "invalid jump destination",
        "evm error: invalidjump",
    ];
    if code == GETH_REVERT_CODE {
        return true;
    }
    let text = message.to_ascii_lowercase();
    NEEDLES.iter().any(|needle| text.contains(needle))
}

const GETH_REVERT_CODE: i64 = 3;

#[cfg(test)]
mod tests {
    use jelly_core::{EndpointAttempt, test_util::endpoint};
    use jelly_net::RetryAfter;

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
    fn a_revert_stops_a_read_a_refused_request_skips_the_host_and_anything_else_rotates() {
        assert_eq!(classify(&rpc(3, "whatever")), Outcome::Fail);
        for code in [-32600, -32601, -32602] {
            assert_eq!(classify(&rpc(code, "whatever")), Outcome::Skip, "{code}");
        }
        for code in [-32700, -32000, -32005, -32010, -32603, 0] {
            assert_eq!(classify(&rpc(code, "internal error")), Outcome::Rotate, "{code}");
        }
        assert_eq!(classify(&rpc(-32000, "execution reverted")), Outcome::Fail);
        assert_eq!(classify(&NetError::NoEndpoints { chain: ChainId::Ethereum }), Outcome::Rotate);
    }

    #[test]
    fn only_the_log_classifier_skips_a_host_for_a_window_complaint() {
        let error = rpc(-32005, "query returned more than 10000 results");
        assert_eq!(classify(&error), Outcome::Rotate);
        assert_eq!(classify_logs(&error), Outcome::Skip);
    }

    #[test]
    fn an_answer_past_the_size_cap_narrows_a_log_window_and_rotates_any_other_read() {
        let oversized = || NetError::TooLarge { endpoint: endpoint(), max_bytes: 1024 };
        assert_eq!(classify_logs(&oversized()), Outcome::Skip);
        assert!(EvmError::from_net(Method::GetLogs, oversized()).is_window_too_wide());

        assert_eq!(classify(&oversized()), Outcome::Rotate);
        let error = EvmError::from_net(Method::GetBalance, oversized());
        assert!(matches!(error, EvmError::Net(NetError::TooLarge { .. })), "{error:?}");
    }

    #[test]
    fn a_log_window_a_host_ran_out_of_time_on_is_narrowed_and_an_unreachable_one_is_not() {
        for (kind, is_narrowed) in [
            (FailureKind::Timeout, true),
            (FailureKind::Connect, false),
            (FailureKind::Server, false),
        ] {
            let attempt = |kind| EndpointAttempt::new(endpoint(), kind, "no answer");
            let failed = |method: Method| {
                let error = NetError::AllFailed {
                    chain: ChainId::Base,
                    operation: method.as_str(),
                    attempts: vec![attempt(FailureKind::Client), attempt(kind)],
                    has_sent: true,
                };
                EvmError::from_net(method, error)
            };
            assert_eq!(failed(Method::GetLogs).is_window_too_wide(), is_narrowed, "{kind}");
            assert!(!failed(Method::GetBalance).is_window_too_wide(), "{kind}");
        }
    }

    #[test]
    fn a_host_that_serves_no_logs_is_skipped_rather_than_shrinking_the_window() {
        let refusal = rpc(-32005, "limit exceeded");
        assert_eq!(classify_logs(&refusal), Outcome::Skip);
        let error = EvmError::from_net(Method::GetLogs, refusal);
        assert!(!error.is_window_too_wide(), "{error:?}");
    }

    #[test]
    fn only_a_refusal_that_holds_for_every_read_is_outright() {
        for refusal in [
            NetError::Status { endpoint: endpoint(), status: 403 },
            rpc(-32005, "limit exceeded"),
            rpc(-32005, "method eth_getLogs in batch triggered rate limit"),
        ] {
            assert!(is_outright_refusal(&refusal), "{refusal}");
            assert_eq!(classify_logs(&refusal), Outcome::Skip, "{refusal}");
        }
        for passing in [
            NetError::Status { endpoint: endpoint(), status: 413 },
            NetError::rate_limited(&endpoint()),
            rpc(-32602, "eth_getLogs block range is too large"),
            rpc(-32000, "header not found"),
        ] {
            assert!(!is_outright_refusal(&passing), "{passing}");
        }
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
    fn a_429_that_refuses_the_log_window_is_told_apart_from_a_rate_limit() {
        for (message, retry_after, outcome) in [
            ("public eth_getLogs is limited to 100 blocks", None, Outcome::Skip),
            (
                "public eth_getLogs is limited to 100 blocks",
                Some(RetryAfter::AtUnixSecs(0)),
                Outcome::Rotate,
            ),
            ("too many requests", None, Outcome::Rotate),
        ] {
            let refused = || NetError::RateLimited {
                endpoint: endpoint(),
                retry_after,
                message: Some(message.to_owned()),
            };
            assert_eq!(classify_logs(&refused()), outcome, "{message}, {retry_after:?}");
            assert_eq!(classify(&refused()), Outcome::Rotate, "{message}, {retry_after:?}");
            // Without a cooldown it would be asked first for every window.
            let is_skipped = outcome == Outcome::Skip;
            assert_eq!(is_outright_refusal(&refused()), is_skipped, "{message}, {retry_after:?}");
            let error = EvmError::from_net(Method::GetLogs, refused());
            assert!(!error.is_window_too_wide(), "{error:?}");
        }
    }

    #[test]
    fn a_range_complaint_is_recognized_in_every_wording_providers_use() {
        for message in [
            "eth_getLogs block range is too large, max 1000",
            "query returned more than 10000 results",
            "Log response size exceeded",
            "Log response size exceeded. You can make eth_getLogs requests with up to a 1000 blocks range",
            "Block range limit exceeded.",
            "Invalid params: this endpoint caps ultra-dense token scans to a narrow window; narrow the block range",
        ] {
            assert!(is_range_complaint(message), "{message}");
        }
        for message in ["nonce too low", "execution reverted", "internal error"] {
            assert!(!is_range_complaint(message), "{message}");
        }
    }

    #[test]
    fn a_revert_is_read_from_its_wording() {
        assert!(is_revert(-32_000, "execution reverted: ERC20: insufficient allowance"));
        assert!(is_revert(-32_000, "gas required exceeds allowance (30000000)"));
        assert!(is_revert(3, "VM Exception while processing transaction"), "by its code alone");
        assert!(!is_revert(-32_000, "nonce too low"));
    }

    #[test]
    fn bug_a_log_window_refused_with_http_413_is_narrowed() {
        let refusal = || NetError::Status { endpoint: endpoint(), status: 413 };
        assert!(
            EvmError::from_net(Method::GetLogs, refusal()).is_window_too_wide(),
            "the log walk halves its window only for this error"
        );
        assert_eq!(classify_logs(&refusal()), Outcome::Skip, "another host may serve it");
    }

    /// How 48 Club's and Tenderly's public nodes word their own limits.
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

    /// Bor's `errInvalidBlockRange`.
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
