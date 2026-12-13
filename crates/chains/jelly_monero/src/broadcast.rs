use jelly_core::{Rejection, RejectionKind, RetryPolicy, wire_enum};

wire_enum! {
    /// `SendRawAnswer` tests the booleans in declaration order, most specific first.
    pub(crate) enum BroadcastRefusal {
        DoubleSpend => "double_spend",
        InvalidInput => "invalid_input",
        Overspend => "overspend",
        FeeTooLow => "fee_too_low",
        LowMixin => "low_mixin",
        InvalidOutput => "invalid_output",
        TooFewOutputs => "too_few_outputs",
        TooBig => "too_big",
        NotRelayed => "not_relayed",
        Unclassified => "unclassified",
    }
}

impl BroadcastRefusal {
    const fn kind(self) -> RejectionKind {
        match self {
            Self::DoubleSpend => RejectionKind::DoubleSpend,
            Self::InvalidInput => RejectionKind::MissingOrSpent,
            Self::FeeTooLow => RejectionKind::BelowRelayFee,
            Self::Overspend => RejectionKind::InsufficientFunds,
            Self::LowMixin
            | Self::InvalidOutput
            | Self::TooFewOutputs
            | Self::TooBig
            | Self::NotRelayed
            | Self::Unclassified => RejectionKind::Unclassified,
        }
    }

    const fn retry(self) -> RetryPolicy {
        match self {
            Self::DoubleSpend
            | Self::Overspend
            | Self::LowMixin
            | Self::InvalidOutput
            | Self::TooFewOutputs
            | Self::TooBig => RetryPolicy::FinalEverywhere,
            Self::InvalidInput | Self::FeeTooLow | Self::Unclassified => RetryPolicy::DidNotLand,
            Self::NotRelayed => RetryPolicy::TryAnotherEndpoint,
        }
    }

    /// Only reaches the log. The frontend words a refusal from its [`RejectionKind`].
    const fn explain(self) -> &'static str {
        match self {
            Self::DoubleSpend => "one of the coins this transaction spends is already spent",
            Self::InvalidInput => "one of the ring members is gone; rebuild the transaction",
            Self::Overspend => "the inputs do not cover the payment and the fee",
            Self::FeeTooLow => "the fee is below the network's relay floor; raise the priority",
            Self::LowMixin => "the ring is not the size consensus requires",
            Self::InvalidOutput => "the network refused one of the outputs",
            Self::TooFewOutputs => "monero requires at least two outputs",
            Self::TooBig => "the transaction is too large to relay; split the send",
            Self::NotRelayed => "this node declined to relay it; another node may accept it",
            Self::Unclassified => "the node refused the transaction",
        }
    }

    pub(crate) fn classify(reason: &str) -> Self {
        let lower = reason.to_ascii_lowercase();
        let has = |needle: &str| lower.contains(needle);
        if has("double spend") || has("double_spend") {
            Self::DoubleSpend
        } else if has("invalid input") || has("invalid_input") {
            Self::InvalidInput
        } else if has("overspend") {
            Self::Overspend
        } else if has("fee") && (has("low") || has("small")) {
            Self::FeeTooLow
        } else if has("mixin") || has("ring size") {
            Self::LowMixin
        } else if has("invalid output") || has("invalid_output") {
            Self::InvalidOutput
        } else if has("too big") || has("too_big") {
            Self::TooBig
        } else if has("not relayed") || has("not_relayed") {
            Self::NotRelayed
        } else {
            Self::Unclassified
        }
    }

    pub(crate) fn into_rejection(self, reason: &str) -> Rejection {
        let trimmed = reason.trim();
        let detail =
            if trimmed.is_empty() { self.explain().to_owned() } else { trimmed.to_owned() };
        Rejection::new(self.kind(), self.retry(), detail)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum BroadcastReply {
    Accepted,
    Refused(Rejection),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_class_has_a_distinct_spelling_and_a_sentence() {
        for refusal in BroadcastRefusal::ALL {
            assert_eq!(BroadcastRefusal::parse(refusal.as_str()), Some(refusal));
            assert!(!refusal.explain().is_empty());
        }
        assert_eq!(BroadcastRefusal::COUNT, 10);
    }

    #[test]
    fn a_refusal_that_can_never_land_is_final_everywhere_and_no_other_is() {
        let never_lands = [
            BroadcastRefusal::DoubleSpend,
            BroadcastRefusal::Overspend,
            BroadcastRefusal::LowMixin,
            BroadcastRefusal::InvalidOutput,
            BroadcastRefusal::TooFewOutputs,
            BroadcastRefusal::TooBig,
        ];
        for refusal in BroadcastRefusal::ALL {
            assert_eq!(
                refusal.retry() == RetryPolicy::FinalEverywhere,
                never_lands.contains(&refusal),
                "{refusal}"
            );
        }
    }

    #[test]
    fn a_refusal_a_rebuild_or_another_node_might_clear_is_retryable() {
        for refusal in [
            BroadcastRefusal::InvalidInput,
            BroadcastRefusal::FeeTooLow,
            BroadcastRefusal::Unclassified,
        ] {
            assert_eq!(refusal.retry(), RetryPolicy::DidNotLand, "{refusal}");
        }
        assert_eq!(BroadcastRefusal::NotRelayed.retry(), RetryPolicy::TryAnotherEndpoint);
    }

    #[test]
    fn the_text_fallback_recognizes_the_wordings_monerod_uses() {
        let cases = [
            ("Failed to check tx inputs: double spend", BroadcastRefusal::DoubleSpend),
            ("tx uses invalid input", BroadcastRefusal::InvalidInput),
            ("transaction fee is too low", BroadcastRefusal::FeeTooLow),
            ("ring size is wrong", BroadcastRefusal::LowMixin),
            ("transaction is too big", BroadcastRefusal::TooBig),
            ("tx was not relayed", BroadcastRefusal::NotRelayed),
            ("something else entirely", BroadcastRefusal::Unclassified),
        ];
        for (reason, expected) in cases {
            assert_eq!(BroadcastRefusal::classify(reason), expected, "{reason}");
        }
    }

    #[test]
    fn an_empty_reason_still_produces_a_sentence_and_a_reason_is_never_dropped() {
        let empty = BroadcastRefusal::DoubleSpend.into_rejection("   ");
        assert_eq!(empty.detail, BroadcastRefusal::DoubleSpend.explain());
        let given = BroadcastRefusal::FeeTooLow.into_rejection("  fee too low  ");
        assert_eq!(given.detail, "fee too low");
    }
}
