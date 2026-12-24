//! A refusal arrives as HTTP 200 with a `code` member. It becomes a `Rejection`, not a
//! network error, so the pool doesn't retry bytes every node would refuse.

use jelly_core::{Rejection, RejectionKind, RetryPolicy, wire_enum};
use serde::{Deserialize, Serialize};

use crate::client::TronClient;
use crate::error::TronError;
use crate::node::Answered;
use crate::raw::{self, DecodedBody};
use crate::rpc::read_message;

wire_enum! {
    /// java-tron's `response_code`. Upstream misspells `BANDWITH_ERROR`.
    enum BroadcastCode {
        Success => "SUCCESS",
        SigError => "SIGERROR",
        ContractValidateError => "CONTRACT_VALIDATE_ERROR",
        ContractExeError => "CONTRACT_EXE_ERROR",
        BandwidthError => "BANDWITH_ERROR",
        DupTransactionError => "DUP_TRANSACTION_ERROR",
        TaposError => "TAPOS_ERROR",
        TooBigTransactionError => "TOO_BIG_TRANSACTION_ERROR",
        TransactionExpirationError => "TRANSACTION_EXPIRATION_ERROR",
        ServerBusy => "SERVER_BUSY",
        NoConnection => "NO_CONNECTION",
        NotEnoughEffectiveConnection => "NOT_ENOUGH_EFFECTIVE_CONNECTION",
        BlockUnsolidified => "BLOCK_UNSOLIDIFIED",
        OtherError => "OTHER_ERROR",
        Unclassified => "UNCLASSIFIED",
    }
}

impl BroadcastCode {
    fn classify(text: &str) -> Self {
        match text.trim().to_ascii_uppercase().as_str() {
            // Spellings some forks use.
            "BANDWIDTH_ERROR" => Self::BandwidthError,
            "DUP_TRANSACTION" => Self::DupTransactionError,
            other => Self::parse(other).unwrap_or(Self::Unclassified),
        }
    }

    const fn is_accepted(self) -> bool {
        matches!(self, Self::Success | Self::DupTransactionError)
    }

    const fn kind(self) -> RejectionKind {
        match self {
            Self::DupTransactionError => RejectionKind::AlreadyKnown,
            Self::TaposError | Self::TransactionExpirationError => RejectionKind::StaleReference,
            Self::ContractExeError => RejectionKind::Reverted,
            Self::Success
            | Self::SigError
            | Self::ContractValidateError
            | Self::BandwidthError
            | Self::TooBigTransactionError
            | Self::ServerBusy
            | Self::NoConnection
            | Self::NotEnoughEffectiveConnection
            | Self::BlockUnsolidified
            | Self::OtherError
            | Self::Unclassified => RejectionKind::Unclassified,
        }
    }

    const fn retry(self) -> RetryPolicy {
        match self {
            Self::DupTransactionError => RetryPolicy::AlreadyLanded,
            Self::TaposError | Self::TransactionExpirationError => RetryPolicy::DidNotLand,
            Self::ServerBusy
            | Self::NoConnection
            | Self::NotEnoughEffectiveConnection
            | Self::BlockUnsolidified
            // java-tron's answer to any exception, one thrown while it relays what it took included.
            | Self::OtherError
            | Self::Unclassified => RetryPolicy::TryAnotherEndpoint,
            Self::Success
            | Self::SigError
            | Self::ContractValidateError
            | Self::ContractExeError
            | Self::BandwidthError
            | Self::TooBigTransactionError => RetryPolicy::FinalEverywhere,
        }
    }

    const fn explain(self) -> &'static str {
        match self {
            Self::Success => "the node accepted the transaction",
            Self::SigError => "the node rejected the signature",
            Self::ContractValidateError => "the network rejected the transfer as invalid",
            Self::ContractExeError => "the token contract reverted",
            Self::BandwidthError => {
                "not enough bandwidth, and not enough TRX to pay the bandwidth fee"
            }
            Self::DupTransactionError => "this transaction was already submitted",
            Self::TaposError => {
                "the reference block is no longer recent, so rebuild and sign again"
            }
            Self::TooBigTransactionError => "the transaction is too large for the network",
            Self::TransactionExpirationError => {
                "the transaction expired before it was accepted, so rebuild and sign again"
            }
            Self::ServerBusy => "the node is overloaded",
            Self::NoConnection => "the node has no peers to relay to",
            Self::NotEnoughEffectiveConnection => "the node has too few peers to relay",
            Self::BlockUnsolidified => {
                "the node is too far past its last solidified block to take transactions"
            }
            Self::OtherError => "the node reported an unspecified error",
            Self::Unclassified => "the node reported an unrecognized error code",
        }
    }

    fn into_rejection(self, message: Option<&str>) -> Rejection {
        let mut detail = format!("{}: {}", self.as_str(), self.explain());
        let words = message.map_or_default(read_message);
        if !words.is_empty() {
            detail.push_str(" (");
            detail.push_str(&words);
            detail.push(')');
        }
        Rejection::new(self.kind(), self.retry(), detail)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BroadcastReply {
    Accepted { txid: Option<String> },
    Refused(Rejection),
}

impl BroadcastReply {
    /// `code` overrides `result`, since some gateways omit `result` on a refusal and others
    /// set it false beside a success code.
    fn read(answer: &Answered) -> Result<Self, TronError> {
        let reply: Response = answer.decode()?;
        match (reply.result, reply.code.as_deref()) {
            (_, Some(code)) => {
                let code = BroadcastCode::classify(code);
                if code.is_accepted() {
                    return Ok(Self::Accepted { txid: reply.txid });
                }
                Ok(Self::Refused(code.into_rejection(reply.message.as_deref())))
            }
            (Some(true), None) => Ok(Self::Accepted { txid: reply.txid }),
            (_, None) => Ok(Self::Refused(
                BroadcastCode::OtherError.into_rejection(reply.message.as_deref()),
            )),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Response {
    #[serde(default)]
    result: Option<bool>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    txid: Option<String>,
}

/// Any other endpoint may still take what this one refused.
pub(crate) fn is_turned_away(answer: &Answered) -> bool {
    matches!(
        BroadcastReply::read(answer),
        Ok(BroadcastReply::Refused(rejection))
            if rejection.retry == RetryPolicy::TryAnotherEndpoint
    )
}

pub(crate) async fn deliver(
    client: &TronClient,
    signed: &[u8],
) -> Result<BroadcastReply, TronError> {
    let (raw_data, signature) = raw::signed_parts(signed)?;
    let json = json_body(&raw_data, &signature)?;
    let answer = client.broadcast(signed, json).await?;
    let reply = BroadcastReply::read(&answer)?;
    Ok(match reply {
        // java-tron answers `NOT_ENOUGH_EFFECTIVE_CONNECTION` after it took a transaction into its
        // pool, so an endpoint that turned the bytes away can still have them mined.
        BroadcastReply::Refused(rejection)
            if answer.is_reoffer() && rejection.retry.proves_absent() =>
        {
            let retry = RetryPolicy::TryAnotherEndpoint;
            BroadcastReply::Refused(Rejection { retry, ..rejection })
        }
        reply @ (BroadcastReply::Accepted { .. } | BroadcastReply::Refused(_)) => reply,
    })
}

/// Fallback for a gateway without `broadcasthex`.
///
/// java-tron re-encodes `raw_data` and ignores `raw_data_hex`, so one differing varint breaks
/// the signature. Addresses are hex because the body has no `visible` flag.
fn json_body(raw_data: &[u8], signature: &[u8; raw::SIGNATURE_BYTES]) -> Result<String, TronError> {
    let decoded = raw::decode(raw_data)?;
    let kind = decoded.body.contract();
    let owner_address = hex::encode(decoded.owner.as_bytes());
    let value = match decoded.body {
        DecodedBody::Transfer { to, amount_sun } => JsonBody::Transfer {
            owner_address,
            to_address: hex::encode(to.as_bytes()),
            amount: amount_sun,
        },
        DecodedBody::Trigger { contract, calldata } => JsonBody::Trigger {
            owner_address,
            contract_address: hex::encode(contract.as_bytes()),
            data: hex::encode(calldata),
        },
    };
    let body = JsonBroadcast {
        raw_data: JsonRaw {
            ref_block_bytes: hex::encode(decoded.header.ref_block_bytes),
            ref_block_hash: hex::encode(decoded.header.ref_block_hash),
            expiration: decoded.header.expiration_millis,
            timestamp: decoded.header.timestamp_millis,
            fee_limit: (decoded.header.fee_limit_sun > 0).then_some(decoded.header.fee_limit_sun),
            contract: vec![JsonContract {
                kind: kind.as_str(),
                parameter: JsonParameter { type_url: kind.type_url(), value },
            }],
        },
        raw_data_hex: hex::encode(raw_data),
        txid: hex::encode(raw::txid(raw_data)),
        signature: vec![hex::encode(signature)],
    };
    Ok(serde_json::to_string(&body).expect("strings and integers always serialize"))
}

#[derive(Debug, Serialize)]
struct JsonBroadcast {
    raw_data: JsonRaw,
    raw_data_hex: String,
    #[serde(rename = "txID")]
    txid: String,
    signature: Vec<String>,
}

#[derive(Debug, Serialize)]
struct JsonRaw {
    ref_block_bytes: String,
    ref_block_hash: String,
    expiration: i64,
    timestamp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    fee_limit: Option<i64>,
    contract: Vec<JsonContract>,
}

#[derive(Debug, Serialize)]
struct JsonContract {
    #[serde(rename = "type")]
    kind: &'static str,
    parameter: JsonParameter,
}

#[derive(Debug, Serialize)]
struct JsonParameter {
    type_url: String,
    value: JsonBody,
}

/// Every other field stays at its default, so java-tron re-encodes the same bytes.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum JsonBody {
    Transfer { owner_address: String, to_address: String, amount: u64 },
    Trigger { owner_address: String, contract_address: String, data: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::answered;
    use crate::route::Route;

    fn reply(body: &str) -> Result<BroadcastReply, TronError> {
        BroadcastReply::read(&answered(Route::BroadcastHex, body))
    }

    #[test]
    fn the_upstream_misspelling_and_the_corrected_one_mean_the_same_thing() {
        assert_eq!(BroadcastCode::classify("BANDWITH_ERROR"), BroadcastCode::BandwidthError);
        assert_eq!(BroadcastCode::classify("BANDWIDTH_ERROR"), BroadcastCode::BandwidthError);
        assert_eq!(
            BroadcastCode::classify(" dup_transaction "),
            BroadcastCode::DupTransactionError
        );
        assert_eq!(BroadcastCode::classify("SOMETHING_NEW"), BroadcastCode::Unclassified);
    }

    #[test]
    fn a_duplicate_is_a_send_that_already_landed_and_a_revert_is_final() {
        let duplicate = reply(r#"{"result":false,"code":"DUP_TRANSACTION_ERROR","txid":"aa"}"#)
            .expect("an answer");
        assert_eq!(duplicate, BroadcastReply::Accepted { txid: Some(String::from("aa")) });

        let reverted = reply(
            r#"{"result":false,"code":"CONTRACT_EXE_ERROR","message":"524556455254206f70636f6465"}"#,
        )
        .expect("an answer");
        let BroadcastReply::Refused(rejection) = reverted else {
            panic!("a refusal is an answer");
        };
        assert_eq!(rejection.kind, RejectionKind::Reverted);
        assert_eq!(rejection.retry, RetryPolicy::FinalEverywhere);
        assert!(rejection.detail.contains("REVERT opcode"), "{}", rejection.detail);
    }

    #[test]
    fn a_bare_result_true_is_accepted_and_a_body_with_neither_is_a_refusal() {
        assert_eq!(
            reply(r#"{"result":true}"#).expect("an answer"),
            BroadcastReply::Accepted { txid: None }
        );
        let empty = reply("{}").expect("an answer");
        assert!(matches!(empty, BroadcastReply::Refused(_)), "{empty:?}");
    }

    #[test]
    fn every_documented_response_code_classifies_and_only_two_are_successes() {
        assert_eq!(BroadcastCode::COUNT, 15);
        let table = [
            ("SUCCESS", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
            ("SIGERROR", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
            ("CONTRACT_VALIDATE_ERROR", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
            ("CONTRACT_EXE_ERROR", RejectionKind::Reverted, RetryPolicy::FinalEverywhere),
            ("BANDWITH_ERROR", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
            ("DUP_TRANSACTION_ERROR", RejectionKind::AlreadyKnown, RetryPolicy::AlreadyLanded),
            ("TAPOS_ERROR", RejectionKind::StaleReference, RetryPolicy::DidNotLand),
            (
                "TOO_BIG_TRANSACTION_ERROR",
                RejectionKind::Unclassified,
                RetryPolicy::FinalEverywhere,
            ),
            (
                "TRANSACTION_EXPIRATION_ERROR",
                RejectionKind::StaleReference,
                RetryPolicy::DidNotLand,
            ),
            ("SERVER_BUSY", RejectionKind::Unclassified, RetryPolicy::TryAnotherEndpoint),
            ("NO_CONNECTION", RejectionKind::Unclassified, RetryPolicy::TryAnotherEndpoint),
            (
                "NOT_ENOUGH_EFFECTIVE_CONNECTION",
                RejectionKind::Unclassified,
                RetryPolicy::TryAnotherEndpoint,
            ),
            ("OTHER_ERROR", RejectionKind::Unclassified, RetryPolicy::TryAnotherEndpoint),
            (
                "SOMETHING_THE_NODE_INVENTED",
                RejectionKind::Unclassified,
                RetryPolicy::TryAnotherEndpoint,
            ),
        ];
        for (text, kind, retry) in table {
            let code = BroadcastCode::classify(text);
            assert_eq!(code.kind(), kind, "{text}");
            assert_eq!(code.retry(), retry, "{text}");
            assert!(!code.explain().is_empty(), "{text}");
        }
        for code in BroadcastCode::ALL {
            assert_eq!(BroadcastCode::parse(code.as_str()), Some(code), "{code}");
            assert_eq!(BroadcastCode::classify(code.as_str()), code, "{code}");
        }
        assert!(BroadcastCode::Success.is_accepted());
        assert!(BroadcastCode::DupTransactionError.is_accepted());
        assert_eq!(
            BroadcastCode::ALL.iter().filter(|code| code.is_accepted()).count(),
            2,
            "only a success and a duplicate mean the network holds the transaction"
        );

        let unsolidified = BroadcastCode::classify("BLOCK_UNSOLIDIFIED");
        assert_eq!(
            (unsolidified.kind(), unsolidified.retry()),
            (RejectionKind::Unclassified, RetryPolicy::TryAnotherEndpoint),
            "a lagging node refused before validating anything"
        );
    }
}
