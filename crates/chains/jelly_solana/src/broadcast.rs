use jelly_core::{EndpointLabel, Rejection, RejectionKind, RetryPolicy, wire_enum};

use crate::client::SolanaClient;
use crate::error::{PREFLIGHT_FAILED, SIGNATURE_VERIFY_FAILED, SolanaError};
use crate::method::Method;
use crate::rpc::{Envelope, Preflight, TransactionFailure};

wire_enum! {
    /// An unknown `TransactionError` name counts as not landed, which is safe because a
    /// refused preflight doesn't forward the transaction.
    pub(crate) enum BroadcastRefusal {
        AlreadyProcessed => "already_processed",
        BlockhashNotFound => "blockhash_not_found",
        AccountMissing => "account_missing",
        InsufficientFunds => "insufficient_funds",
        BelowRentMinimum => "below_rent_minimum",
        ProgramFailed => "program_failed",
        Contended => "contended",
        Malformed => "malformed",
        Unclassified => "unclassified",
    }
}

impl BroadcastRefusal {
    const fn kind(self) -> RejectionKind {
        match self {
            Self::AlreadyProcessed => RejectionKind::AlreadyKnown,
            Self::BlockhashNotFound => RejectionKind::StaleReference,
            Self::AccountMissing => RejectionKind::MissingOrSpent,
            Self::BelowRentMinimum => RejectionKind::Dust,
            Self::InsufficientFunds => RejectionKind::InsufficientFunds,
            Self::ProgramFailed => RejectionKind::Reverted,
            Self::Contended | Self::Malformed | Self::Unclassified => RejectionKind::Unclassified,
        }
    }

    const fn retry(self) -> RetryPolicy {
        match self {
            Self::AlreadyProcessed => RetryPolicy::AlreadyLanded,
            Self::BlockhashNotFound | Self::Contended | Self::Unclassified => {
                RetryPolicy::DidNotLand
            }
            Self::AccountMissing
            | Self::InsufficientFunds
            | Self::BelowRentMinimum
            | Self::ProgramFailed
            | Self::Malformed => RetryPolicy::FinalEverywhere,
        }
    }

    fn classify(name: &str) -> Self {
        match name {
            "AlreadyProcessed" | "AlreadyProcessedInBlock" => Self::AlreadyProcessed,
            "BlockhashNotFound" => Self::BlockhashNotFound,
            "AccountNotFound" | "ProgramAccountNotFound" | "AddressLookupTableNotFound" => {
                Self::AccountMissing
            }
            "InsufficientFundsForFee" => Self::InsufficientFunds,
            "InsufficientFundsForRent" | "InvalidRentPayingAccount" => Self::BelowRentMinimum,
            "InstructionError" => Self::ProgramFailed,
            "AccountInUse"
            | "AccountBorrowOutstanding"
            | "ClusterMaintenance"
            | "TooManyAccountLocks"
            | "WouldExceedMaxBlockCostLimit"
            | "WouldExceedMaxAccountCostLimit"
            | "WouldExceedMaxVoteCostLimit"
            | "WouldExceedAccountDataBlockLimit"
            | "WouldExceedAccountDataTotalLimit"
            | "ProgramExecutionTemporarilyRestricted"
            | "ProgramCacheHitMaxLimit"
            | "CommitCancelled" => Self::Contended,
            "AccountLoadedTwice"
            | "CallChainTooDeep"
            | "DuplicateInstruction"
            | "InvalidAccountForFee"
            | "InvalidAccountIndex"
            | "InvalidAddressLookupTableData"
            | "InvalidAddressLookupTableIndex"
            | "InvalidAddressLookupTableOwner"
            | "InvalidLoadedAccountsDataSizeLimit"
            | "InvalidProgramForExecution"
            | "InvalidWritableAccount"
            | "MaxLoadedAccountsDataSizeExceeded"
            | "MissingSignatureForFee"
            | "ResanitizationNeeded"
            | "SanitizeFailure"
            | "SignatureFailure"
            | "UnbalancedTransaction"
            | "UnsupportedVersion" => Self::Malformed,
            _ => Self::Unclassified,
        }
    }

    const fn explain(self) -> &'static str {
        match self {
            Self::AlreadyProcessed => "the network already has this transaction",
            Self::BlockhashNotFound => {
                "the blockhash expired or the node is behind, so this attempt didn't land"
            }
            Self::AccountMissing => "an account this transaction names doesn't exist",
            Self::InsufficientFunds => "the fee payer can't cover the fee",
            Self::BelowRentMinimum => "an account would be left below the rent-exempt minimum",
            Self::ProgramFailed => "an instruction failed while it ran",
            Self::Contended => {
                "the transaction was contended or throttled; the same bytes may land later"
            }
            Self::Malformed => "the transaction as written can never be accepted",
            Self::Unclassified => "the cluster refused the transaction",
        }
    }

    fn into_rejection(self, wording: &str) -> Rejection {
        let trimmed = wording.trim();
        let detail =
            if trimmed.is_empty() { self.explain().to_owned() } else { trimmed.to_owned() };
        Rejection::new(self.kind(), self.retry(), detail)
    }
}

/// From the text `TransactionError::AlreadyProcessed` displays as, which Agave puts in the message.
const ALREADY_PROCESSED: &str = "already been processed";

fn classify_preflight(message: &str, preflight: Option<&Preflight>) -> Rejection {
    let refusal = match preflight.and_then(|data| data.err.as_ref()) {
        None if message.contains(ALREADY_PROCESSED) => BroadcastRefusal::AlreadyProcessed,
        failure => refusal_of(failure),
    };
    let logs = preflight.map_or(&[][..], |data| data.logs.as_slice());
    refusal.into_rejection(&detail_line(message, logs))
}

fn detail_line(message: &str, logs: &[String]) -> String {
    let tail = logs.iter().rev().find(|line| {
        line.contains("Error") || line.contains("failed") || line.contains("insufficient")
    });
    match tail {
        Some(line) => format!("{message}: {line}"),
        None => message.to_owned(),
    }
}

pub(crate) fn refusal_of(failure: Option<&TransactionFailure>) -> BroadcastRefusal {
    failure.map_or(BroadcastRefusal::Unclassified, |error| BroadcastRefusal::classify(error.name()))
}

/// A refusal is a value, not an error, so the pool doesn't try another endpoint that would
/// say the same.
#[derive(Debug, Clone)]
pub enum BroadcastReply {
    Accepted { endpoint: EndpointLabel, signature: String },
    Refused(Rejection),
}

impl BroadcastReply {
    /// Public for a scripted [`crate::SolanaNode`]. Some gateways strip `data`, so the
    /// preflight codes also mark a refusal.
    pub fn read(endpoint: &EndpointLabel, body: &str) -> Result<Self, SolanaError> {
        const METHOD: Method = Method::SendTransaction;
        let envelope: Envelope<'_> = serde_json::from_str(body)
            .map_err(|source| SolanaError::unreadable(endpoint, METHOD, &source))?;
        if let Some(failure) = envelope.error {
            let is_refused = failure.data.as_ref().is_some_and(|data| data.err.is_some())
                || matches!(failure.code, PREFLIGHT_FAILED | SIGNATURE_VERIFY_FAILED);
            if is_refused {
                return Ok(Self::Refused(classify_preflight(
                    &failure.message,
                    failure.data.as_ref(),
                )));
            }
            return Err(SolanaError::Rpc {
                endpoint: endpoint.clone(),
                method: METHOD,
                code: failure.code,
                message: failure.message,
            });
        }
        let raw = envelope.result.ok_or_else(|| SolanaError::EmptyAnswer {
            endpoint: endpoint.clone(),
            method: METHOD,
        })?;
        let signature = serde_json::from_str(raw.get())
            .map_err(|source| SolanaError::unreadable(endpoint, METHOD, &source))?;
        Ok(Self::Accepted { endpoint: endpoint.clone(), signature })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Attempt {
    First,
    Rebroadcast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Accepted,
    AlreadyLanded,
}

pub(crate) async fn deliver(
    client: &SolanaClient,
    raw: &[u8],
    signature: &str,
    attempt: Attempt,
) -> Result<Delivery, SolanaError> {
    match client.send_transaction(raw, attempt).await? {
        BroadcastReply::Accepted { endpoint, signature: echoed } => {
            if echoed == signature {
                Ok(Delivery::Accepted)
            } else {
                Err(SolanaError::SignatureEcho { endpoint })
            }
        }
        BroadcastReply::Refused(rejection) => {
            if rejection.retry == RetryPolicy::AlreadyLanded {
                return Ok(Delivery::AlreadyLanded);
            }
            Err(SolanaError::Rejected(rejection))
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;
    use jelly_net::Outcome;

    use super::*;

    fn preflight(name: &str, logs: &[&str]) -> Preflight {
        Preflight {
            err: Some(TransactionFailure::new(name)),
            logs: logs.iter().map(|line| (*line).to_owned()).collect(),
        }
    }

    #[test]
    fn every_refusal_round_trips_its_name_and_only_a_duplicate_counts_as_landed() {
        assert_eq!(BroadcastRefusal::COUNT, 9);
        for refusal in BroadcastRefusal::ALL {
            assert_eq!(BroadcastRefusal::parse(refusal.as_str()), Some(refusal));
            assert_eq!(
                refusal.retry() == RetryPolicy::AlreadyLanded,
                refusal == BroadcastRefusal::AlreadyProcessed,
                "{refusal}"
            );
        }
        assert_eq!(BroadcastRefusal::AlreadyProcessed.retry(), RetryPolicy::AlreadyLanded);
        assert_eq!(BroadcastRefusal::BlockhashNotFound.retry(), RetryPolicy::DidNotLand);
        assert_eq!(BroadcastRefusal::ProgramFailed.kind(), RejectionKind::Reverted);
        assert_eq!(BroadcastRefusal::BelowRentMinimum.kind(), RejectionKind::Dust);
    }

    #[test]
    fn an_empty_wording_falls_back_to_the_explanation_and_a_real_one_is_kept() {
        for refusal in BroadcastRefusal::ALL {
            assert!(!refusal.explain().is_empty(), "{refusal}");
            assert_eq!(refusal.into_rejection("   ").detail, refusal.explain(), "{refusal}");
        }
        let given = BroadcastRefusal::BlockhashNotFound.into_rejection("  BlockhashNotFound  ");
        assert_eq!(given.detail, "BlockhashNotFound");
    }

    #[test]
    fn the_runtime_error_names_this_build_knows_classify_and_the_rest_do_not_land() {
        let table = [
            ("AlreadyProcessed", BroadcastRefusal::AlreadyProcessed),
            ("BlockhashNotFound", BroadcastRefusal::BlockhashNotFound),
            ("AccountNotFound", BroadcastRefusal::AccountMissing),
            ("InsufficientFundsForFee", BroadcastRefusal::InsufficientFunds),
            ("InsufficientFundsForRent", BroadcastRefusal::BelowRentMinimum),
            ("InstructionError", BroadcastRefusal::ProgramFailed),
            ("AccountInUse", BroadcastRefusal::Contended),
            ("SanitizeFailure", BroadcastRefusal::Malformed),
            ("SomethingTheRuntimeAddedLater", BroadcastRefusal::Unclassified),
        ];
        for (name, expected) in table {
            assert_eq!(BroadcastRefusal::classify(name), expected, "{name}");
        }
        assert_eq!(BroadcastRefusal::classify("").retry(), RetryPolicy::DidNotLand);
    }

    #[test]
    fn a_preflight_refusal_keeps_the_log_line_that_says_why() {
        let rejection = classify_preflight(
            "Transaction simulation failed",
            Some(&preflight("InstructionError", &["Program log: Error: insufficient funds"])),
        );
        assert_eq!(rejection.kind, RejectionKind::Reverted);
        assert_eq!(rejection.retry, RetryPolicy::FinalEverywhere);
        assert!(rejection.detail.contains("insufficient funds"), "{}", rejection.detail);
    }

    #[test]
    fn a_refusal_with_no_structured_error_did_not_land_and_keeps_the_message() {
        let rejection = classify_preflight("preflight failed", None);
        assert_eq!(rejection.kind, RejectionKind::Unclassified);
        assert_eq!(rejection.retry, RetryPolicy::DidNotLand);
        assert_eq!(rejection.detail, "preflight failed");
    }

    #[test]
    fn an_accepted_send_carries_the_signature_the_node_echoed() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":"5zq5"}"#;
        let reply = BroadcastReply::read(&endpoint(), body).expect("an answer");
        assert!(
            matches!(reply, BroadcastReply::Accepted { ref signature, .. } if signature == "5zq5")
        );
    }

    #[test]
    fn a_preflight_refusal_is_an_answer_and_a_plain_rpc_error_is_a_failure() {
        let refused = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32002,
            "message":"Transaction simulation failed","data":{"err":"AlreadyProcessed"}}}"#;
        let reply = BroadcastReply::read(&endpoint(), refused).expect("an answer");
        let BroadcastReply::Refused(rejection) = reply else {
            panic!("a refusal is an answer");
        };
        assert_eq!(rejection.retry, RetryPolicy::AlreadyLanded);

        let stripped = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32002,"message":"failed"}}"#;
        assert!(matches!(
            BroadcastReply::read(&endpoint(), stripped).expect("an answer"),
            BroadcastReply::Refused(_)
        ));

        let behind =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32005,"message":"Node is behind"}}"#;
        let error = BroadcastReply::read(&endpoint(), behind).expect_err("a host failure");
        assert!(matches!(error, SolanaError::Rpc { code: -32005, .. }), "{error:?}");
    }

    #[test]
    fn an_unreadable_body_is_reported_by_position_and_an_empty_one_as_empty() {
        let error = BroadcastReply::read(&endpoint(), "not json").expect_err("not a response");
        assert!(matches!(error, SolanaError::Answer { line: 1, .. }), "{error:?}");
        let empty = BroadcastReply::read(&endpoint(), "{}").expect_err("neither result nor error");
        assert!(
            matches!(empty, SolanaError::EmptyAnswer { method: Method::SendTransaction, .. }),
            "{empty:?}"
        );
        assert_eq!(empty.outcome(), Outcome::Rotate);
    }
}
