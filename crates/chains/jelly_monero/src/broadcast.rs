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
        }
    }

    pub(crate) fn into_rejection(self, reason: &str) -> Rejection {
        let trimmed = reason.trim();
        let detail = if trimmed.is_empty() { self.as_str() } else { trimmed };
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
    }

    #[test]
    fn an_empty_reason_still_names_the_class_and_a_reason_is_never_dropped() {
        let empty = BroadcastRefusal::DoubleSpend.into_rejection("   ");
        assert_eq!(empty.detail, BroadcastRefusal::DoubleSpend.as_str());
        let given = BroadcastRefusal::FeeTooLow.into_rejection("  fee too low  ");
        assert_eq!(given.detail, "fee too low");
    }
}
