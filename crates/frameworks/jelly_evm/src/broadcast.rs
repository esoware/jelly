use jelly_core::{Rejection, RejectionKind, RetryPolicy, wire_enum};

wire_enum! {
    /// No client gives these a stable JSON-RPC error code, so `classify` matches each
    /// client's wording.
    pub(crate) enum BroadcastRefusal {
        AlreadyKnown => "already_known",
        NonceTooLow => "nonce_too_low",
        /// A node that queues a future nonce answers with its hash, so this refusal
        /// means it holds nothing.
        NonceGap => "nonce_gap",
        /// An account delegated under EIP-7702 has one transaction pending at a time.
        DelegatedLimit => "delegated_limit",
        /// The node's own limit, so another node may still take it.
        AboveNodeFeeCap => "above_node_fee_cap",
        ReplacementUnderpriced => "replacement_underpriced",
        InsufficientFunds => "insufficient_funds",
        IntrinsicGasTooLow => "intrinsic_gas_too_low",
        FeeTooLow => "fee_too_low",
        Oversized => "oversized",
        Reverted => "reverted",
        Unclassified => "unclassified",
    }
}

impl BroadcastRefusal {
    pub(crate) const fn kind(self) -> RejectionKind {
        match self {
            Self::AlreadyKnown => RejectionKind::AlreadyKnown,
            Self::NonceTooLow => RejectionKind::NonceTooLow,
            Self::NonceGap => RejectionKind::NonceTooHigh,
            Self::DelegatedLimit => RejectionKind::TooLongMempoolChain,
            Self::ReplacementUnderpriced => RejectionKind::ReplacementUnderpriced,
            Self::InsufficientFunds => RejectionKind::InsufficientFunds,
            Self::IntrinsicGasTooLow => RejectionKind::GasTooLow,
            Self::FeeTooLow => RejectionKind::BelowRelayFee,
            Self::Reverted => RejectionKind::Reverted,
            Self::AboveNodeFeeCap | Self::Oversized | Self::Unclassified => {
                RejectionKind::Unclassified
            }
        }
    }

    pub(crate) const fn retry(self) -> RetryPolicy {
        match self {
            Self::AlreadyKnown => RetryPolicy::AlreadyLanded,
            Self::ReplacementUnderpriced
            | Self::InsufficientFunds
            | Self::IntrinsicGasTooLow
            | Self::FeeTooLow
            | Self::Oversized
            | Self::Reverted => RetryPolicy::FinalEverywhere,
            Self::NonceGap | Self::DelegatedLimit | Self::AboveNodeFeeCap => {
                RetryPolicy::DidNotLand
            }
            // The transaction itself may have used the nonce, because a gateway can deliver it
            // twice and pass on the refusal of the second copy.
            Self::NonceTooLow | Self::Unclassified => RetryPolicy::TryAnotherEndpoint,
        }
    }

    pub(crate) fn into_rejection(self, message: &str) -> Rejection {
        Rejection::new(self.kind(), self.retry(), message.trim())
    }

    /// Order matters. A replacement refusal also contains `underpriced`, which the fee
    /// row matches.
    pub(crate) fn classify(message: &str) -> Self {
        let text = message.to_ascii_lowercase();
        let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));

        if has(&[
            "already known",
            "alreadyknown",
            "already in the tx pool",
            "txpool: already exists",
            "duplicate transaction",
            "existing txn with same hash",
        ]) || (has(&["known transaction"]) && !has(&["unknown transaction"]))
        {
            Self::AlreadyKnown
        } else if has(&[
            "replacement transaction underpriced",
            "replacement fee too low",
            "gas price too low to replace",
            "could not replace existing tx",
            "replacementnotallowed",
        ]) {
            Self::ReplacementUnderpriced
        } else if has(&["nonce too low", "nonce is too low", "old nonce", "oldnonce"]) {
            Self::NonceTooLow
        } else if has(&[
            "nonce too high",
            "nonce gap",
            "noncegap",
            "nonce is too high",
            "gapped-nonce",
        ]) {
            Self::NonceGap
        } else if has(&[
            "in-flight transaction limit reached",
            "delegation authority has pending transaction",
        ]) {
            Self::DelegatedLimit
        } else if has(&["exceeds the configured cap"]) {
            Self::AboveNodeFeeCap
        } else if has(&[
            "insufficient funds",
            "insufficient balance",
            "insufficientfunds",
            "insufficientbalance",
            "upfront gas cost exceeds account balance",
        ]) {
            Self::InsufficientFunds
        } else if has(&[
            "intrinsic gas too low",
            "gas limit too low",
            "intrinsicgas",
            "intrinsic gas exceeds gas limit",
            "insufficient gas for floor data gas cost",
        ]) {
            Self::IntrinsicGasTooLow
        } else if has(&[
            "fee cap less than block base fee",
            "max fee per gas less than block base fee",
            "gas price below minimum",
            "gas tip cap",
            "gasprice is less than gas price minimum",
            "gas price below configured minimum",
            "gas price below current base fee",
            "priority fee below minimum",
            "feetoolow",
            "fee too low",
            "underpriced",
        ]) {
            Self::FeeTooLow
        } else if has(&[
            "oversized data",
            "exceeds block gas limit",
            "tx too large",
            "transaction too large",
            "gas limit is too high",
            "gas limit too high",
        ]) {
            Self::Oversized
        } else if has(&["execution reverted", "always failing transaction"]) {
            Self::Reverted
        } else {
            Self::Unclassified
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDED: [(&str, &str, BroadcastRefusal, RejectionKind, RetryPolicy); 40] = [
        (
            "geth",
            "nonce too low: address 0xd8dA6BF26964aF9D7eEd9e03E53415D37aA96045, tx: 3 state: 5",
            BroadcastRefusal::NonceTooLow,
            RejectionKind::NonceTooLow,
            RetryPolicy::TryAnotherEndpoint,
        ),
        (
            "geth",
            "insufficient funds for gas * price + value: address 0xd8dA have 1000 want 2500",
            BroadcastRefusal::InsufficientFunds,
            RejectionKind::InsufficientFunds,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "already known",
            BroadcastRefusal::AlreadyKnown,
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
        (
            "geth",
            "replacement transaction underpriced",
            BroadcastRefusal::ReplacementUnderpriced,
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "oversized data",
            BroadcastRefusal::Oversized,
            RejectionKind::Unclassified,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "nonce too high",
            BroadcastRefusal::NonceGap,
            RejectionKind::NonceTooHigh,
            RetryPolicy::DidNotLand,
        ),
        (
            "geth",
            "max fee per gas less than block base fee",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "execution reverted",
            BroadcastRefusal::Reverted,
            RejectionKind::Reverted,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "txpool: already exists",
            BroadcastRefusal::AlreadyKnown,
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
        (
            "reth",
            "transaction underpriced",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "reth",
            "intrinsic gas too low",
            BroadcastRefusal::IntrinsicGasTooLow,
            RejectionKind::GasTooLow,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "bsc-geth",
            "gasprice is less than gas price minimum",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "nethermind",
            "AlreadyKnown",
            BroadcastRefusal::AlreadyKnown,
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
        (
            "nethermind",
            "OldNonce, Current nonce: 5, nonce of rejected tx: 3",
            BroadcastRefusal::NonceTooLow,
            RejectionKind::NonceTooLow,
            RetryPolicy::TryAnotherEndpoint,
        ),
        (
            "nethermind",
            "InsufficientFunds, Account balance: 0",
            BroadcastRefusal::InsufficientFunds,
            RejectionKind::InsufficientFunds,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "in-flight transaction limit reached for delegated accounts",
            BroadcastRefusal::DelegatedLimit,
            RejectionKind::TooLongMempoolChain,
            RetryPolicy::DidNotLand,
        ),
        (
            "erigon",
            "in-flight transaction limit reached for delegated account",
            BroadcastRefusal::DelegatedLimit,
            RejectionKind::TooLongMempoolChain,
            RetryPolicy::DidNotLand,
        ),
        (
            "nethermind",
            "delegation authority has pending transaction",
            BroadcastRefusal::DelegatedLimit,
            RejectionKind::TooLongMempoolChain,
            RetryPolicy::DidNotLand,
        ),
        (
            "geth",
            "gapped-nonce tx from delegated accounts",
            BroadcastRefusal::NonceGap,
            RejectionKind::NonceTooHigh,
            RetryPolicy::DidNotLand,
        ),
        (
            "erigon",
            "gapped-nonce transaction from delegated account",
            BroadcastRefusal::NonceGap,
            RejectionKind::NonceTooHigh,
            RetryPolicy::DidNotLand,
        ),
        (
            "geth",
            "tx fee (1.20 ether) exceeds the configured cap (1.00 ether)",
            BroadcastRefusal::AboveNodeFeeCap,
            RejectionKind::Unclassified,
            RetryPolicy::DidNotLand,
        ),
        (
            "geth",
            "insufficient gas for floor data gas cost: gas 21000, minimum needed 21400",
            BroadcastRefusal::IntrinsicGasTooLow,
            RejectionKind::GasTooLow,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "IntrinsicGas",
            BroadcastRefusal::IntrinsicGasTooLow,
            RejectionKind::GasTooLow,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "besu",
            "Intrinsic gas exceeds gas limit",
            BroadcastRefusal::IntrinsicGasTooLow,
            RejectionKind::GasTooLow,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "fee too low",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "reth",
            "transaction priority fee below minimum required priority fee 1000000",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "besu",
            "Gas price below configured minimum gas price",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "besu",
            "Gas price below current base fee",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "gas limit is too high",
            BroadcastRefusal::Oversized,
            RejectionKind::Unclassified,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "transaction gas limit too high (cap: 16777216, tx: 20000000)",
            BroadcastRefusal::Oversized,
            RejectionKind::Unclassified,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "could not replace existing tx",
            BroadcastRefusal::ReplacementUnderpriced,
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "nethermind",
            "ReplacementNotAllowed",
            BroadcastRefusal::ReplacementUnderpriced,
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "besu",
            "Upfront gas cost exceeds account balance",
            BroadcastRefusal::InsufficientFunds,
            RejectionKind::InsufficientFunds,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "erigon",
            "existing txn with same hash",
            BroadcastRefusal::AlreadyKnown,
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
        (
            "bor",
            "transaction gas price below minimum: gas tip cap 1, minimum needed 25000000000",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "arbitrum",
            "max fee per gas less than block base fee: address 0x5041ed759Dd4aFc3a72b8192C143F72f4724081A, maxFeePerGas: 1, baseFee: 2",
            BroadcastRefusal::FeeTooLow,
            RejectionKind::BelowRelayFee,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "geth",
            "insufficient funds for transfer",
            BroadcastRefusal::InsufficientFunds,
            RejectionKind::InsufficientFunds,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "besu",
            "Known transaction",
            BroadcastRefusal::AlreadyKnown,
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
        (
            "optimism",
            "FEE_TOO_LOW: replacement transaction underpriced",
            BroadcastRefusal::ReplacementUnderpriced,
            RejectionKind::ReplacementUnderpriced,
            RetryPolicy::FinalEverywhere,
        ),
        (
            "optimism",
            "ALREADY_EXISTS: already known",
            BroadcastRefusal::AlreadyKnown,
            RejectionKind::AlreadyKnown,
            RetryPolicy::AlreadyLanded,
        ),
    ];

    #[test]
    fn every_recorded_wording_resolves_to_one_refusal_one_kind_and_one_policy() {
        let misread: Vec<_> = RECORDED
            .into_iter()
            .map(|(client, message, expected, ..)| {
                (client, message, expected, BroadcastRefusal::classify(message))
            })
            .filter(|(_, _, expected, read)| expected != read)
            .collect();
        assert!(misread.is_empty(), "{misread:#?}");
        for (client, message, expected, kind, retry) in RECORDED {
            let shared = expected.into_rejection(message);
            assert_eq!(shared.kind, kind, "{client}: {message}");
            assert_eq!(shared.retry, retry, "{client}: {message}");
            assert_eq!(shared.detail, message, "the node's own wording is kept whole");
        }
        let padded = BroadcastRefusal::NonceTooLow.into_rejection("  nonce too low  ");
        assert_eq!(padded.detail, "nonce too low");
        assert_eq!(
            BroadcastRefusal::classify("some brand new client wording"),
            BroadcastRefusal::Unclassified,
            "wording no row matches is kept verbatim and tried elsewhere"
        );
    }

    #[test]
    fn bug_a_refusal_that_calls_the_transaction_unknown_is_not_read_as_already_known() {
        assert_eq!(
            BroadcastRefusal::classify("unknown transaction type"),
            BroadcastRefusal::Unclassified,
            "the node took nothing, so the send must not be reported as sent"
        );
        assert_eq!(
            BroadcastRefusal::classify("known transaction: 0x5c50"),
            BroadcastRefusal::AlreadyKnown
        );
    }
}
