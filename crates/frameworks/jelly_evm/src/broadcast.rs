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
            Self::ReplacementUnderpriced => RejectionKind::ReplacementUnderpriced,
            Self::InsufficientFunds => RejectionKind::InsufficientFunds,
            Self::IntrinsicGasTooLow => RejectionKind::GasTooLow,
            Self::FeeTooLow => RejectionKind::BelowRelayFee,
            Self::Reverted => RejectionKind::Reverted,
            Self::Oversized | Self::Unclassified => RejectionKind::Unclassified,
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
            Self::NonceGap => RetryPolicy::DidNotLand,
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
        ]) || (has(&["known transaction"]) && !has(&["unknown transaction"]))
        {
            Self::AlreadyKnown
        } else if has(&[
            "replacement transaction underpriced",
            "replacement fee too low",
            "gas price too low to replace",
        ]) {
            Self::ReplacementUnderpriced
        } else if has(&["nonce too low", "nonce is too low", "old nonce", "oldnonce"]) {
            Self::NonceTooLow
        } else if has(&["nonce too high", "nonce gap", "noncegap", "nonce is too high"]) {
            Self::NonceGap
        } else if has(&[
            "insufficient funds",
            "insufficient balance",
            "insufficientfunds",
            "insufficientbalance",
        ]) {
            Self::InsufficientFunds
        } else if has(&["intrinsic gas too low", "gas limit too low", "intrinsicgastoolow"]) {
            Self::IntrinsicGasTooLow
        } else if has(&[
            "fee cap less than block base fee",
            "max fee per gas less than block base fee",
            "gas price below minimum",
            "gas tip cap",
            "gasprice is less than gas price minimum",
            "feetoolow",
            "underpriced",
        ]) {
            Self::FeeTooLow
        } else if has(&[
            "oversized data",
            "exceeds block gas limit",
            "tx too large",
            "transaction too large",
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

    const RECORDED: [(&str, &str, BroadcastRefusal, RejectionKind, RetryPolicy); 15] = [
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
    ];

    #[test]
    fn every_recorded_wording_resolves_to_one_refusal_one_kind_and_one_policy() {
        for (client, message, expected, kind, retry) in RECORDED {
            assert_eq!(BroadcastRefusal::classify(message), expected, "{client}: {message}");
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
