use jelly_core::{Rejection, RejectionKind, RetryPolicy};

/// Matched in order, so a specific reason precedes a general one its message contains.
///
/// Dogecoin Core is Bitcoin Core 0.14 underneath and still refuses by priority and by a
/// full mempool. Since Core 0.12, `insufficient fee` refuses only a replacement, and
/// Dogecoin sends that reason bare. Core 31's cluster mempool refuses a replacement that
/// doesn't improve the feerate diagram as `replacement-failed`, and says
/// `too-large-cluster` where Core 30 said `too-long-mempool-chain`.
const CORE_REFUSALS: &[(&str, RejectionKind, RetryPolicy)] = &[
    ("txn-already-in-mempool", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
    ("txn-already-known", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
    ("transaction already in block chain", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
    (
        "transaction outputs already in utxo set",
        RejectionKind::AlreadyKnown,
        RetryPolicy::AlreadyLanded,
    ),
    ("already have transaction", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
    ("replacement-failed", RejectionKind::ReplacementUnderpriced, RetryPolicy::DidNotLand),
    ("insufficient fee", RejectionKind::BelowIncrementalRelayFee, RetryPolicy::DidNotLand),
    ("min relay fee not met", RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand),
    ("mempool min fee not met", RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand),
    ("min_relay_fee", RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand),
    ("insufficient priority", RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand),
    ("rate limited free transaction", RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand),
    ("mempool full", RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand),
    ("bad-txns-inputs-missingorspent", RejectionKind::MissingOrSpent, RetryPolicy::DidNotLand),
    ("missing-inputs", RejectionKind::MissingOrSpent, RetryPolicy::DidNotLand),
    ("missing inputs", RejectionKind::MissingOrSpent, RetryPolicy::DidNotLand),
    ("inputs missing or spent", RejectionKind::MissingOrSpent, RetryPolicy::DidNotLand),
    ("bad-txns-inputs-spent", RejectionKind::MissingOrSpent, RetryPolicy::DidNotLand),
    ("txn-mempool-conflict", RejectionKind::DoubleSpend, RetryPolicy::TryAnotherEndpoint),
    ("replacement-adds-unconfirmed", RejectionKind::DoubleSpend, RetryPolicy::DidNotLand),
    ("too-long-mempool-chain", RejectionKind::TooLongMempoolChain, RetryPolicy::DidNotLand),
    ("too-large-cluster", RejectionKind::TooLongMempoolChain, RetryPolicy::DidNotLand),
    ("dust", RejectionKind::Dust, RetryPolicy::FinalEverywhere),
    ("non-bip68-final", RejectionKind::NotYetFinal, RetryPolicy::DidNotLand),
    ("bad-txns-nonfinal", RejectionKind::NotYetFinal, RetryPolicy::DidNotLand),
    ("non-final", RejectionKind::NotYetFinal, RetryPolicy::DidNotLand),
    (
        "mandatory-script-verify-flag-failed",
        RejectionKind::Unclassified,
        RetryPolicy::FinalEverywhere,
    ),
    ("non-mandatory-script-verify-flag", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    (
        "mempool-script-verify-flag-failed",
        RejectionKind::Unclassified,
        RetryPolicy::FinalEverywhere,
    ),
    ("block-script-verify-flag-failed", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("scriptsig-not-pushonly", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("scriptsig-size", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-nonstandard-inputs", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-witness-nonstandard", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-too-many-sigops", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-inputs-duplicate", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-vin-empty", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-vout-empty", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-txouttotal-toolarge", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-inputvalues-outofrange", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("tx decode failed", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-spends-conflicting-tx", RejectionKind::Unclassified, RetryPolicy::DidNotLand),
    ("bad-txns-oversize", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("tx-size", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-in-belowout", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-premature-spend", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-fee-outofrange", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-vout-negative", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("bad-txns-vout-toolarge", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
    ("absurdly-high-fee", RejectionKind::Unclassified, RetryPolicy::TryAnotherEndpoint),
    ("max-fee-exceeded", RejectionKind::Unclassified, RetryPolicy::TryAnotherEndpoint),
    ("fee exceeds maximum", RejectionKind::Unclassified, RetryPolicy::TryAnotherEndpoint),
];

/// Core's standardness reasons that are plain words, so only a whole message means one.
const BARE_REFUSALS: [&str; 2] = ["version", "scriptpubkey"];

/// What `ElectrumX` and Fulcrum put before the node's reason.
const PREAMBLE: &str = "the transaction was rejected by network rules.";

const UNEXPLAINED: &str = "the node refused the transaction and gave no reason";

pub(crate) fn classify_rejection(message: &str) -> Rejection {
    let detail = condense(message);
    if detail.is_empty() {
        return Rejection::new(
            RejectionKind::Unclassified,
            RetryPolicy::TryAnotherEndpoint,
            UNEXPLAINED,
        );
    }
    let lower = detail.to_ascii_lowercase();

    // Of the replacement rules, only the feerate comparison means the rate was too low.
    if lower.contains("rejecting replacement") {
        let is_underpriced = lower.contains("new feerate") || lower.contains("old feerate");
        let kind = if is_underpriced {
            RejectionKind::ReplacementUnderpriced
        } else {
            RejectionKind::BelowIncrementalRelayFee
        };
        return Rejection::new(kind, RetryPolicy::DidNotLand, detail);
    }

    for (needle, kind, retry) in CORE_REFUSALS {
        if lower.contains(needle) {
            return Rejection::new(*kind, *retry, detail);
        }
    }
    let retry = if BARE_REFUSALS.contains(&bare_reason(&lower)) {
        RetryPolicy::FinalEverywhere
    } else {
        RetryPolicy::TryAnotherEndpoint
    };
    Rejection::new(RejectionKind::Unclassified, retry, detail)
}

/// Dogecoin Core still puts a numeric code first, as in `64: version`.
fn bare_reason(message: &str) -> &str {
    let reason = message.strip_prefix(PREAMBLE).unwrap_or(message).trim_start();
    match reason.split_once(": ") {
        Some((code, reason)) if code.bytes().all(|byte| byte.is_ascii_digit()) => reason,
        _ => reason,
    }
}

/// Drops the transaction hex `ElectrumX` echoes back.
fn condense(message: &str) -> String {
    let trimmed = match message.rsplit_once("\n[") {
        Some((head, tail)) if tail.ends_with(']') => head,
        _ => message,
    };
    trimmed.split_whitespace().collect::<Vec<&str>>().join(" ")
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    const REJECT_MESSAGES: &str = include_str!("../tests/vectors/reject_messages.json");

    #[derive(Deserialize)]
    struct Vector {
        cases: Vec<Case>,
        known_elsewhere: Vec<Case>,
        echoed: Echoed,
    }

    #[derive(Deserialize)]
    struct Case {
        message: String,
        kind: RejectionKind,
        retry: RetryPolicy,
    }

    #[derive(Deserialize)]
    struct Echoed {
        message: String,
        detail: String,
    }

    #[test]
    fn an_unrecognized_refusal_is_not_guessed_at() {
        let rejection = classify_rejection("the server is having a bad day");
        assert_eq!(rejection.kind, RejectionKind::Unclassified);
        assert_eq!(rejection.retry, RetryPolicy::TryAnotherEndpoint);
        assert_eq!(rejection.detail, "the server is having a bad day");
    }

    #[test]
    fn a_refusal_with_no_words_still_produces_a_sentence() {
        for message in ["", "   ", "\n[0200000001aabb]"] {
            let rejection = classify_rejection(message);
            assert_eq!(rejection.detail, UNEXPLAINED, "{message:?}");
            assert_eq!(rejection.kind, RejectionKind::Unclassified);
            assert_eq!(rejection.retry, RetryPolicy::TryAnotherEndpoint);
        }
    }

    #[test]
    fn every_recorded_refusal_classifies_as_recorded() {
        let vector: Vector = serde_json::from_str(REJECT_MESSAGES).expect("the vector parses");
        for (needle, _, _) in CORE_REFUSALS {
            let mut recorded = vector.cases.iter().chain(&vector.known_elsewhere);
            assert!(
                recorded.any(|case| case.message.to_ascii_lowercase().contains(needle)),
                "no recorded refusal carries {needle}"
            );
        }

        for case in &vector.cases {
            let rejection = classify_rejection(&case.message);
            assert_eq!(rejection.kind, case.kind, "{}", case.message);
            assert_eq!(rejection.retry, case.retry, "{}", case.message);
        }
    }

    #[test]
    fn bug_every_refusal_other_wallets_know_gets_a_deliberate_answer() {
        let vector: Vector = serde_json::from_str(REJECT_MESSAGES).expect("the vector parses");
        assert_eq!(vector.known_elsewhere.len(), 67);
        for case in &vector.known_elsewhere {
            let reason = &case.message;
            for message in [
                reason.clone(),
                format!("the transaction was rejected by network rules.\n\n{reason}\n[0200000001]"),
                format!("the transaction was rejected by network rules.\n\n64: {reason}"),
            ] {
                let Rejection { kind, retry, .. } = classify_rejection(&message);
                assert_eq!((kind, retry), (case.kind, case.retry), "{message:?}");
            }
        }
        for message in ["unsupported client version", "bad scriptpubkey", "version 3 parent"] {
            let retry = classify_rejection(message).retry;
            assert_eq!(retry, RetryPolicy::TryAnotherEndpoint, "a server's own words: {message}");
        }
    }

    #[test]
    fn the_echoed_transaction_never_reaches_the_detail() {
        let vector: Vector = serde_json::from_str(REJECT_MESSAGES).expect("the vector parses");
        let rejection = classify_rejection(&vector.echoed.message);
        assert_eq!(rejection.detail, vector.echoed.detail);
        assert_eq!(rejection.kind, RejectionKind::MissingOrSpent);
        assert!(!rejection.detail.contains("0200000001"), "{}", rejection.detail);
    }
}
