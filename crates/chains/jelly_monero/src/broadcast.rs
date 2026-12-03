use jelly_core::{Rejection, RejectionKind, RetryPolicy, wire_enum};
use serde::Deserialize;

wire_enum! {
    /// `refusal` tests the booleans in declaration order, most specific first.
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

#[derive(Debug, Deserialize)]
pub(crate) struct SendRawAnswer {
    status: String,
    #[serde(default)]
    double_spend: bool,
    #[serde(default)]
    invalid_input: bool,
    #[serde(default)]
    overspend: bool,
    #[serde(default)]
    fee_too_low: bool,
    #[serde(default)]
    low_mixin: bool,
    #[serde(default)]
    invalid_output: bool,
    #[serde(default)]
    too_few_outputs: bool,
    #[serde(default)]
    too_big: bool,
    #[serde(default)]
    not_relayed: bool,
    #[serde(default)]
    reason: String,
}

impl SendRawAnswer {
    const fn is_set(&self, refusal: BroadcastRefusal) -> bool {
        match refusal {
            BroadcastRefusal::DoubleSpend => self.double_spend,
            BroadcastRefusal::InvalidInput => self.invalid_input,
            BroadcastRefusal::Overspend => self.overspend,
            BroadcastRefusal::FeeTooLow => self.fee_too_low,
            BroadcastRefusal::LowMixin => self.low_mixin,
            BroadcastRefusal::InvalidOutput => self.invalid_output,
            BroadcastRefusal::TooFewOutputs => self.too_few_outputs,
            BroadcastRefusal::TooBig => self.too_big,
            BroadcastRefusal::NotRelayed => self.not_relayed,
            BroadcastRefusal::Unclassified => false,
        }
    }

    fn refusal(&self) -> Option<BroadcastRefusal> {
        BroadcastRefusal::ALL.into_iter().find(|refusal| self.is_set(*refusal))
    }

    /// monerod also answers `OK` for a transaction already in its pool, so resending
    /// is safe.
    pub(crate) fn read(&self) -> BroadcastReply {
        if self.status == "OK" {
            return BroadcastReply::Accepted;
        }
        let refusal = self.refusal().unwrap_or_else(|| BroadcastRefusal::classify(&self.reason));
        BroadcastReply::Refused(refusal.into_rejection(&self.reason))
    }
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

    #[test]
    fn a_broadcast_answer_is_read_from_its_booleans_before_its_words() {
        let ok: SendRawAnswer = serde_json::from_str(r#"{"status":"OK"}"#).expect("parses");
        assert_eq!(ok.read(), BroadcastReply::Accepted);

        let double: SendRawAnswer =
            serde_json::from_str(r#"{"status":"Failed","double_spend":true,"reason":"unhelpful"}"#)
                .expect("parses");
        let refused = double.read();
        assert!(
            matches!(&refused, BroadcastReply::Refused(rejection)
                if rejection.kind == RejectionKind::DoubleSpend
                    && rejection.detail == "unhelpful"),
            "{refused:?}"
        );

        let textual: SendRawAnswer =
            serde_json::from_str(r#"{"status":"Failed","reason":"transaction fee is too low"}"#)
                .expect("parses");
        let refused = textual.read();
        assert!(
            matches!(&refused, BroadcastReply::Refused(rejection)
                if rejection.kind == RejectionKind::BelowRelayFee),
            "{refused:?}"
        );
    }

    #[test]
    fn the_most_specific_boolean_set_classifies_the_refusal() {
        let several: SendRawAnswer = serde_json::from_str(
            r#"{"status":"Failed","fee_too_low":true,"not_relayed":true,"too_big":true}"#,
        )
        .expect("parses");
        assert_eq!(several.refusal(), Some(BroadcastRefusal::FeeTooLow));
        let none: SendRawAnswer = serde_json::from_str(r#"{"status":"Failed"}"#).expect("parses");
        assert_eq!(none.refusal(), None);
    }
}
