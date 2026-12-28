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
            // Neither pool covers the points, and the balance can't pay for them.
            Self::BandwidthError => RejectionKind::InsufficientFunds,
            Self::Success
            | Self::SigError
            | Self::ContractValidateError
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

    /// Whether java-tron can answer this after it took the transaction into its pool. It does so when
    /// it finds no peer to relay to, or when anything throws.
    const fn can_be_held(self) -> bool {
        match self {
            Self::NotEnoughEffectiveConnection | Self::OtherError | Self::Unclassified => true,
            Self::Success
            | Self::SigError
            | Self::ContractValidateError
            | Self::ContractExeError
            | Self::BandwidthError
            | Self::DupTransactionError
            | Self::TaposError
            | Self::TooBigTransactionError
            | Self::TransactionExpirationError
            | Self::ServerBusy
            | Self::NoConnection
            | Self::BlockUnsolidified => false,
        }
    }

    fn into_rejection(self, message: Option<&str>) -> Rejection {
        let mut detail = self.as_str().to_owned();
        let words = message.map_or_default(read_message);
        let is_balance_low =
            self == Self::ContractValidateError && words.contains("balance is not sufficient");
        let kind = if is_balance_low { RejectionKind::InsufficientFunds } else { self.kind() };
        if !words.is_empty() {
            detail.push_str(" (");
            detail.push_str(&words);
            detail.push(')');
        }
        Rejection::new(kind, self.retry(), detail)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BroadcastReply {
    /// `is_repeat` when the node had seen the ID before. It notes one before it judges the
    /// transaction, so it can have refused it then.
    Accepted {
        txid: Option<String>,
        is_repeat: bool,
    },
    Refused {
        rejection: Rejection,
        can_be_held: bool,
    },
}

impl BroadcastReply {
    /// `code` overrides `result`, since some gateways omit `result` on a refusal and others
    /// set it false beside a success code.
    pub(crate) fn read(answer: &Answered) -> Result<Self, TronError> {
        let reply: Response = answer.decode()?;
        let code = match (reply.result, reply.code.as_deref()) {
            (_, Some(code)) => BroadcastCode::classify(code),
            (Some(true), None) => BroadcastCode::Success,
            (_, None) => BroadcastCode::OtherError,
        };
        if code.is_accepted() {
            let is_repeat = code == BroadcastCode::DupTransactionError;
            return Ok(Self::Accepted { txid: reply.txid, is_repeat });
        }
        let rejection = code.into_rejection(reply.message.as_deref());
        Ok(Self::Refused { rejection, can_be_held: code.can_be_held() })
    }
}

#[derive(Debug, Deserialize)]
struct Response {
    result: Option<bool>,
    code: Option<String>,
    message: Option<String>,
    txid: Option<String>,
}

pub(crate) async fn deliver(
    client: &TronClient,
    signed: &[u8],
) -> Result<BroadcastReply, TronError> {
    let (raw_data, signature) = raw::signed_parts(signed)?;
    let json = json_body(&raw_data, &signature)?;
    let answer = client.broadcast(signed, json).await?;
    Ok(match BroadcastReply::read(&answer)? {
        BroadcastReply::Refused { rejection, can_be_held }
            if answer.can_be_held() && rejection.retry.proves_absent() =>
        {
            let rejection = Rejection { retry: RetryPolicy::TryAnotherEndpoint, ..rejection };
            BroadcastReply::Refused { rejection, can_be_held }
        }
        reply @ (BroadcastReply::Accepted { .. } | BroadcastReply::Refused { .. }) => reply,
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
    fn a_refusal_carries_the_kind_of_its_code() {
        let reverted = reply(
            r#"{"result":false,"code":"CONTRACT_EXE_ERROR","message":"524556455254206f70636f6465"}"#,
        )
        .expect("an answer");
        let BroadcastReply::Refused { rejection, .. } = reverted else {
            panic!("a refusal is an answer");
        };
        assert_eq!(rejection.kind, RejectionKind::Reverted);
    }

    #[test]
    fn an_empty_body_is_a_refusal() {
        let empty = reply("{}").expect("an answer");
        assert!(matches!(empty, BroadcastReply::Refused { can_be_held: true, .. }), "{empty:?}");
    }

    #[test]
    fn every_documented_response_code_classifies_and_only_two_are_successes() {
        let table = [
            ("SUCCESS", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
            ("SIGERROR", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
            ("CONTRACT_VALIDATE_ERROR", RejectionKind::Unclassified, RetryPolicy::FinalEverywhere),
            ("CONTRACT_EXE_ERROR", RejectionKind::Reverted, RetryPolicy::FinalEverywhere),
            ("BANDWITH_ERROR", RejectionKind::InsufficientFunds, RetryPolicy::FinalEverywhere),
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
            ("BLOCK_UNSOLIDIFIED", RejectionKind::Unclassified, RetryPolicy::TryAnotherEndpoint),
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
        }
        for code in BroadcastCode::ALL {
            assert_eq!(BroadcastCode::classify(code.as_str()), code, "{code}");
        }
        assert!(BroadcastCode::Success.is_accepted());
        assert!(BroadcastCode::DupTransactionError.is_accepted());
        assert_eq!(
            BroadcastCode::ALL.iter().filter(|code| code.is_accepted()).count(),
            2,
            "only a success and a duplicate mean the network holds the transaction"
        );
    }
}
