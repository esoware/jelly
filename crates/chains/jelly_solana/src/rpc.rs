use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::wire_enum;
use serde::de::{Error as _, IgnoredAny};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;
use solana_hash::Hash;
use solana_pubkey::Pubkey;

use crate::address;

wire_enum! {
    pub(crate) enum Commitment {
        Processed => "processed",
        Confirmed => "confirmed",
        Finalized => "finalized",
    }
}

impl Commitment {
    pub(crate) const fn is_settled(self) -> bool {
        matches!(self, Self::Confirmed | Self::Finalized)
    }
}

wire_enum! {
    pub(crate) enum Encoding {
        Base64 => "base64",
        JsonParsed => "jsonParsed",
    }
}

/// A node behind `min_context_slot` refuses the read. One that doesn't know the field ignores it.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommitmentQuery {
    pub(crate) commitment: Commitment,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) min_context_slot: Option<u64>,
}

impl CommitmentQuery {
    pub(crate) const fn at(commitment: Commitment) -> Self {
        Self { commitment, min_context_slot: None }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountQuery {
    pub(crate) encoding: Encoding,
    pub(crate) commitment: Commitment,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) min_context_slot: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) data_slice: Option<DataSlice>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct DataSlice {
    pub(crate) offset: u64,
    pub(crate) length: u64,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct PageQuery<'a> {
    pub(crate) limit: u32,
    pub(crate) commitment: Commitment,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) before: Option<&'a str>,
    #[serde(rename = "minContextSlot", skip_serializing_if = "Option::is_none")]
    pub(crate) min_context_slot: Option<u64>,
}

/// Without `searchTransactionHistory`, `getSignatureStatuses` checks only a recent cache.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StatusQuery {
    pub(crate) search_transaction_history: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) min_context_slot: Option<u64>,
}

/// Without `maxSupportedTransactionVersion` a node refuses every versioned transaction. A
/// version past the cap fails with `-32015` instead of arriving in an unknown shape.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TxQuery {
    pub(crate) encoding: Encoding,
    pub(crate) commitment: Commitment,
    pub(crate) max_supported_transaction_version: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) min_context_slot: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SimulateQuery {
    pub(crate) encoding: Encoding,
    pub(crate) sig_verify: bool,
    pub(crate) replace_recent_blockhash: bool,
    pub(crate) commitment: Commitment,
}

/// No `maxRetries`, so the node keeps forwarding until the blockhash expires.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SendQuery {
    pub(crate) encoding: Encoding,
    /// Preflight runs on a first attempt to classify a refusal and is skipped on a rebroadcast.
    pub(crate) skip_preflight: bool,
    pub(crate) preflight_commitment: Commitment,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Contextual<T> {
    #[serde(default)]
    pub(crate) context: ReadContext,
    pub(crate) value: T,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub(crate) struct ReadContext {
    pub(crate) slot: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EpochInfo {
    #[serde(deserialize_with = "storable_slot")]
    pub(crate) absolute_slot: u64,
    pub(crate) block_height: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BlockhashInfo {
    #[serde(deserialize_with = "base58_hash")]
    pub(crate) blockhash: Hash,
    pub(crate) last_valid_block_height: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RawAccount {
    pub(crate) lamports: u64,
    #[serde(deserialize_with = "base58_pubkey")]
    pub(crate) owner: Pubkey,
    /// `None` unless it arrived as valid base64.
    #[serde(deserialize_with = "base64_data")]
    pub(crate) data: Option<Vec<u8>>,
}

/// The node's `decimals` stays unread. The scale comes from the token table.
#[derive(Debug, Clone, Copy, Deserialize)]
pub(crate) struct UiTokenAmount {
    #[serde(deserialize_with = "decimal_u64")]
    pub(crate) amount: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrioritizationFee {
    pub(crate) prioritization_fee: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SignatureRow {
    pub(crate) signature: String,
    #[serde(deserialize_with = "storable_slot")]
    pub(crate) slot: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ListedSend {
    pub(crate) signature: String,
    #[serde(deserialize_with = "storable_slot")]
    pub(crate) slot: u64,
    pub(crate) err: Option<TransactionFailure>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignatureStatus {
    #[serde(deserialize_with = "storable_slot")]
    pub(crate) slot: u64,
    pub(crate) err: Option<TransactionFailure>,
    /// Older nodes omit it, which counts as `processed`.
    pub(crate) confirmation_status: Option<Commitment>,
}

impl SignatureStatus {
    pub(crate) fn is_settled(&self) -> bool {
        self.confirmation_status.is_some_and(Commitment::is_settled)
    }

    pub(crate) fn is_final(&self) -> bool {
        self.confirmation_status == Some(Commitment::Finalized)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Simulation {
    pub(crate) err: Option<TransactionFailure>,
    pub(crate) units_consumed: Option<u64>,
    pub(crate) loaded_accounts_data_size: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransactionFailure(String);

impl TransactionFailure {
    #[cfg(test)]
    pub(crate) fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub(crate) fn name(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FailureWire {
    Named(String),
    #[expect(
        clippy::zero_sized_map_values,
        reason = "the wire shape is a map, and only its key is read"
    )]
    Structured(BTreeMap<String, IgnoredAny>),
}

impl<'de> Deserialize<'de> for TransactionFailure {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = match FailureWire::deserialize(deserializer)? {
            FailureWire::Named(text) => text,
            FailureWire::Structured(map) => map.into_keys().next().unwrap_or_default(),
        };
        Ok(Self(name))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TransactionRow {
    #[serde(deserialize_with = "storable_slot")]
    pub(crate) slot: u64,
    pub(crate) block_time: Option<i64>,
    pub(crate) transaction: ParsedTransaction,
    pub(crate) meta: Option<TransactionMeta>,
}

impl TransactionRow {
    pub(crate) fn has_failed(&self) -> bool {
        self.meta.as_ref().is_some_and(|metadata| metadata.err.is_some())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ParsedTransaction {
    pub(crate) message: ParsedMessage,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ParsedMessage {
    #[serde(default)]
    pub(crate) account_keys: Vec<ParsedAccountKey>,
    #[serde(default)]
    pub(crate) instructions: Vec<ParsedInstruction>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ParsedAccountKey {
    pub(crate) pubkey: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ParsedInstruction {
    pub(crate) program: Option<String>,
    /// An unreadable shape counts as absent.
    #[serde(default, deserialize_with = "readable_or_absent")]
    pub(crate) parsed: Option<Parsed>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum Parsed {
    Body(Box<ParsedBody>),
    /// As spl-memo has it.
    Text(String),
}

impl ParsedInstruction {
    pub(crate) const fn body(&self) -> Option<&ParsedBody> {
        match &self.parsed {
            Some(Parsed::Body(body)) => Some(body),
            Some(Parsed::Text(_)) | None => None,
        }
    }

    pub(crate) fn memo(&self) -> Option<&str> {
        match &self.parsed {
            Some(Parsed::Text(text)) if self.program.as_deref() == Some("spl-memo") => Some(text),
            Some(Parsed::Body(_) | Parsed::Text(_)) | None => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ParsedBody {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) info: Option<ParsedInfo>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ParsedInfo {
    pub(crate) source: Option<String>,
    pub(crate) destination: Option<String>,
    pub(crate) lamports: Option<u64>,
    pub(crate) new_account: Option<String>,
    /// Base units, from a token `transfer`. The checked transfers carry `tokenAmount` instead.
    #[serde(default, deserialize_with = "readable_or_absent")]
    pub(crate) amount: Option<String>,
    #[serde(default, deserialize_with = "readable_or_absent")]
    pub(crate) token_amount: Option<UiTokenAmount>,
    /// With `mint` and `owner`, from the instruction that opens a token account.
    #[serde(default, deserialize_with = "readable_or_absent")]
    pub(crate) account: Option<String>,
    #[serde(default, deserialize_with = "readable_or_absent")]
    pub(crate) mint: Option<String>,
    #[serde(default, deserialize_with = "readable_or_absent")]
    pub(crate) owner: Option<String>,
    /// Those inside a token `batch`.
    #[serde(default)]
    pub(crate) instructions: Vec<ParsedBody>,
}

impl ParsedInfo {
    pub(crate) fn token_units(&self) -> Option<u64> {
        match self.token_amount {
            Some(checked) => Some(checked.amount),
            None => self.amount.as_deref()?.parse().ok(),
        }
    }
}

/// Older transactions arrive with `null` lists.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TransactionMeta {
    pub(crate) err: Option<TransactionFailure>,
    #[serde(default)]
    pub(crate) fee: u64,
    #[serde(default, deserialize_with = "nullable_list")]
    pub(crate) pre_balances: Vec<u64>,
    #[serde(default, deserialize_with = "nullable_list")]
    pub(crate) post_balances: Vec<u64>,
    #[serde(default, deserialize_with = "nullable_list")]
    pub(crate) pre_token_balances: Vec<TokenBalance>,
    #[serde(default, deserialize_with = "nullable_list")]
    pub(crate) post_token_balances: Vec<TokenBalance>,
    #[serde(default, deserialize_with = "nullable_list")]
    pub(crate) inner_instructions: Vec<InnerInstructions>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct InnerInstructions {
    /// Which of the message's instructions made these calls.
    #[serde(default)]
    pub(crate) index: usize,
    #[serde(default)]
    pub(crate) instructions: Vec<ParsedInstruction>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TokenBalance {
    pub(crate) account_index: usize,
    pub(crate) mint: String,
    /// Absent on very old records, which then can't be this wallet's.
    pub(crate) owner: Option<String>,
    pub(crate) ui_token_amount: UiTokenAmount,
}

/// The shared decoder drops an error's `data`, where a `sendTransaction` refusal carries
/// its preflight result.
#[derive(Debug, Deserialize)]
pub(crate) struct Envelope<'a> {
    #[serde(borrow, default)]
    pub(crate) result: Option<&'a RawValue>,
    pub(crate) error: Option<RpcErrorObject>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RpcErrorObject {
    pub(crate) code: i64,
    pub(crate) message: String,
    pub(crate) data: Option<Preflight>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Preflight {
    pub(crate) err: Option<TransactionFailure>,
    #[serde(default, deserialize_with = "nullable_list")]
    pub(crate) logs: Vec<String>,
}

fn decimal_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let text = String::deserialize(deserializer)?;
    text.parse::<u64>().map_err(|_| D::Error::custom("base units are not a whole number"))
}

fn base58_pubkey<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Pubkey, D::Error> {
    let text = String::deserialize(deserializer)?;
    address::parse("account owner", &text)
        .map_err(|_| D::Error::custom("an account owner is not an address"))
}

fn base64_data<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error> {
    let (text, encoding) = <(String, Encoding)>::deserialize(deserializer)?;
    if encoding != Encoding::Base64 {
        return Ok(None);
    }
    Ok(BASE64.decode(text.as_bytes()).ok())
}

/// The database holds no height past `i64::MAX`, and a row with one would hold back the rows stored
/// with it.
fn storable_slot<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let slot = u64::deserialize(deserializer)?;
    i64::try_from(slot).map(|_| slot).map_err(|_| D::Error::custom("no chain has that slot"))
}

fn base58_hash<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Hash, D::Error> {
    let text = String::deserialize(deserializer)?;
    text.parse().map_err(|_| D::Error::custom("a blockhash is not a hash"))
}

fn nullable_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

fn readable_or_absent<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Lenient<T> {
        Readable(T),
        Other(IgnoredAny),
    }
    Ok(match Lenient::<T>::deserialize(deserializer)? {
        Lenient::Readable(value) => Some(value),
        Lenient::Other(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use solana_system_interface::program::ID as SYSTEM_PROGRAM;

    use super::*;

    fn parse<T: DeserializeOwned>(json: &str) -> T {
        serde_json::from_str(json).expect("the fixture parses")
    }

    #[test]
    fn only_a_voted_commitment_is_settled() {
        assert_eq!(Commitment::COUNT, 3);
        assert!(!Commitment::Processed.is_settled());
        assert!(Commitment::Confirmed.is_settled());
        assert!(Commitment::Finalized.is_settled());
    }

    #[test]
    fn a_page_omits_the_anchors_it_does_not_have() {
        let bare = PageQuery {
            limit: 10,
            commitment: Commitment::Finalized,
            before: None,
            min_context_slot: None,
        };
        assert_eq!(
            serde_json::to_string(&bare).expect("it serializes"),
            r#"{"limit":10,"commitment":"finalized"}"#
        );
        let anchored = PageQuery { before: Some("a"), min_context_slot: Some(7), ..bare };
        assert_eq!(
            serde_json::to_string(&anchored).expect("it serializes"),
            r#"{"limit":10,"commitment":"finalized","before":"a","minContextSlot":7}"#
        );
    }

    #[test]
    fn a_token_amount_arrives_as_a_string_and_is_read_as_an_integer() {
        let amount: UiTokenAmount = parse(r#"{"amount":"18446744073709551615","decimals":6}"#);
        assert_eq!(amount.amount, u64::MAX);
        serde_json::from_str::<UiTokenAmount>(r#"{"amount":"1.5","decimals":6}"#).unwrap_err();
        serde_json::from_str::<UiTokenAmount>(r#"{"amount":1,"decimals":6}"#).unwrap_err();
    }

    #[test]
    fn a_transaction_failure_is_read_as_a_name_whichever_shape_it_arrives_in() {
        assert_eq!(
            parse::<TransactionFailure>(r#""BlockhashNotFound""#).name(),
            "BlockhashNotFound"
        );
        assert_eq!(
            parse::<TransactionFailure>(r#"{"InstructionError":[0,{"Custom":1}]}"#).name(),
            "InstructionError"
        );
        assert_eq!(
            parse::<TransactionFailure>(r#"{"InsufficientFundsForRent":{"account_index":1}}"#)
                .name(),
            "InsufficientFundsForRent"
        );
        assert_eq!(parse::<TransactionFailure>("{}").name(), "");
    }

    #[test]
    fn a_status_without_a_confirmation_level_is_not_settled() {
        let bare: SignatureStatus = parse(r#"{"slot":7,"confirmations":1,"err":null}"#);
        assert_eq!(bare.slot, 7);
        assert!(bare.err.is_none());
        assert!(!bare.is_settled());

        let voted: SignatureStatus =
            parse(r#"{"slot":7,"err":null,"confirmationStatus":"confirmed"}"#);
        assert!(voted.is_settled());
    }

    #[test]
    fn a_send_refusal_keeps_its_structured_preflight_result() {
        let body = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32002,
            "message":"Transaction simulation failed",
            "data":{"err":"BlockhashNotFound","logs":[],"unitsConsumed":0}}}"#;
        let envelope: Envelope<'_> = serde_json::from_str(body).expect("the fixture parses");
        let failure = envelope.error.expect("an error object");
        assert_eq!(failure.code, -32002);
        let preflight = failure.data.expect("preflight data");
        assert_eq!(preflight.err.expect("a failure").name(), "BlockhashNotFound");

        for logs in [r#""logs":null,"#, ""] {
            let bare: Preflight = parse(&format!(r#"{{{logs}"err":"AccountInUse"}}"#));
            assert!(bare.logs.is_empty(), "{logs}");
        }
    }

    #[test]
    fn a_metadata_list_the_node_did_not_record_reads_as_empty() {
        let metadata: TransactionMeta = parse(
            r#"{"err":null,"fee":5000,"preBalances":[1],"postBalances":[1],
                "preTokenBalances":null,"postTokenBalances":null,"innerInstructions":null}"#,
        );
        assert!(metadata.pre_token_balances.is_empty());
        assert!(metadata.post_token_balances.is_empty());
        assert!(metadata.inner_instructions.is_empty());
        assert_eq!(metadata.pre_balances, vec![1]);
    }

    #[test]
    fn a_parsed_member_is_a_body_a_memo_or_absent() {
        let memo: ParsedInstruction = parse(r#"{"parsed":"invoice 42","program":"spl-memo"}"#);
        assert!(memo.body().is_none());
        assert_eq!(memo.memo(), Some("invoice 42"));
        for other in
            [r#"{"parsed":"text","program":"vote"}"#, r#"{"parsed":7,"program":"spl-memo"}"#]
        {
            let other: ParsedInstruction = parse(other);
            assert!(other.body().is_none() && other.memo().is_none(), "{other:?}");
        }

        let transfer: ParsedInstruction =
            parse(r#"{"parsed":{"type":"transfer","info":{"lamports":5}},"program":"system"}"#);
        let body = transfer.body().expect("a parsed body");
        assert_eq!(body.kind, "transfer");
        assert_eq!(body.info.as_ref().and_then(|info| info.lamports), Some(5));
    }

    #[test]
    fn an_account_hands_over_its_data_only_when_it_arrived_as_base64() {
        let account: RawAccount = parse(
            r#"{"lamports":1,"data":["AQID","base64"],"owner":"11111111111111111111111111111111"}"#,
        );
        assert_eq!(account.data, Some(vec![1, 2, 3]));
        let parsed: RawAccount = parse(
            r#"{"lamports":1,"data":["AQID","jsonParsed"],"owner":"11111111111111111111111111111111"}"#,
        );
        assert_eq!(parsed.data, None, "only base64 is read as bytes");
        let broken: RawAccount = parse(
            r#"{"lamports":1,"data":["not base64","base64"],"owner":"11111111111111111111111111111111"}"#,
        );
        assert_eq!(broken.data, None);
        let escaped: RawAccount = parse(
            r#"{"lamports":1,"data":["\u0041QID","base64"],"owner":"11111111111111111111111111111111"}"#,
        );
        assert_eq!(escaped.data, Some(vec![1, 2, 3]));
        serde_json::from_str::<RawAccount>(
            r#"{"lamports":1,"data":["AQID","base58"],"owner":"11111111111111111111111111111111"}"#,
        )
        .expect_err("an encoding this build never asks for is no account");
    }

    #[test]
    fn a_blockhash_and_an_owner_are_read_as_keys_and_refused_when_they_are_not() {
        let info: BlockhashInfo = parse(
            r#"{"blockhash":"HezQLwwK3aecM7H2cRSqFhidamdAHUNXcUgiyP7FcTjA","lastValidBlockHeight":9}"#,
        );
        assert_eq!(info.blockhash.to_string(), "HezQLwwK3aecM7H2cRSqFhidamdAHUNXcUgiyP7FcTjA");
        serde_json::from_str::<BlockhashInfo>(
            r#"{"blockhash":"not a hash","lastValidBlockHeight":9}"#,
        )
        .unwrap_err();

        let account: RawAccount = parse(
            r#"{"lamports":1,"data":["","base64"],"owner":"11111111111111111111111111111111"}"#,
        );
        assert_eq!(account.owner, SYSTEM_PROGRAM);
        serde_json::from_str::<RawAccount>(
            r#"{"lamports":1,"data":["","base64"],"owner":"not an address"}"#,
        )
        .unwrap_err();
    }

    #[test]
    fn a_token_amount_with_an_escaped_digit_still_reads() {
        let amount: UiTokenAmount = parse(r#"{"amount":"\u0037","decimals":6}"#);
        assert_eq!(amount.amount, 7);
        let value = serde_json::json!({ "amount": "42", "decimals": 6 });
        let owned: UiTokenAmount = serde_json::from_value(value).expect("an owned answer reads");
        assert_eq!(owned.amount, 42);
    }
}
