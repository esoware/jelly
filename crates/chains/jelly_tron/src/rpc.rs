//! java-tron's JSON omits protobuf default values, so a missing number reads as zero.

use jelly_core::{EndpointLabel, confirmations, wire_enum};
use serde::Deserialize;
use serde_json::Value;

use crate::address;
use crate::entry::SPEC;
use crate::error::TronError;
use crate::node::Answered;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockRef {
    pub(crate) number: u64,
    pub(crate) block_id: [u8; 32],
    pub(crate) timestamp_millis: i64,
}

impl BlockRef {
    pub(crate) fn has_settled(&self, height: u64) -> bool {
        confirmations(Some(height), self.number) >= SPEC.settled_confirmations
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Head {
    pub(crate) block: BlockRef,
    pub(crate) endpoint: EndpointLabel,
    /// Has had its say, so a lookup by this head doesn't ask it.
    pub(crate) left_out: Option<EndpointLabel>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct NowBlock {
    #[serde(rename = "blockID", default)]
    block_id: String,
    #[serde(default)]
    block_header: BlockHeader,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct BlockHeader {
    #[serde(default)]
    raw_data: BlockHeaderRaw,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct BlockHeaderRaw {
    #[serde(default)]
    number: u64,
    #[serde(default)]
    timestamp: i64,
}

impl NowBlock {
    pub(crate) const fn timestamp_millis(&self) -> i64 {
        self.block_header.raw_data.timestamp
    }

    pub(crate) fn block_ref(&self, answer: &Answered) -> Result<BlockRef, TronError> {
        let mut block_id = [0u8; 32];
        hex::decode_to_slice(&self.block_id, &mut block_id)
            .map_err(|_| answer.unusable("block id"))?;
        Ok(BlockRef {
            number: self.block_header.raw_data.number,
            block_id,
            timestamp_millis: self.timestamp_millis(),
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Account {
    address: Option<String>,
    #[serde(default)]
    balance: u64,
    create_time: Option<i64>,
    owner_permission: Option<Permission>,
    #[serde(flatten)]
    rest: Value,
}

/// All that is staked, on loan to other accounts, or waiting out the days after an unstake.
/// java-tron leaves a loan out of the stake.
const STAKES: [&str; 7] = [
    "amount",
    "unfreeze_amount",
    "delegated_frozenV2_balance_for_bandwidth",
    "delegated_frozenV2_balance_for_energy",
    // Stake 1.0.
    "frozen_balance",
    "delegated_frozen_balance_for_bandwidth",
    "delegated_frozen_balance_for_energy",
];

fn staked_sun(value: &Value) -> u128 {
    if let Some(entries) = value.as_array() {
        return entries.iter().map(staked_sun).sum();
    }
    let staked = |(name, value): (&String, &Value)| match value.as_u64() {
        Some(sun) if STAKES.contains(&name.as_str()) => sun.into(),
        // Units of a TRC-10 token the account issued.
        _ if name == "frozen_supply" => 0,
        _ => staked_sun(value),
    };
    value.as_object().map_or(0, |fields| fields.iter().map(staked).sum())
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Permission {
    #[serde(default)]
    threshold: i64,
    #[serde(default)]
    keys: Vec<PermissionKey>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PermissionKey {
    #[serde(default)]
    address: String,
    #[serde(default)]
    weight: i64,
}

impl Account {
    pub(crate) fn is_at(&self, address: &str) -> bool {
        let body = |text: &str| address::Body::parse("account", text).ok();
        self.address.as_deref().and_then(body) == body(address)
    }

    pub(crate) const fn balance_sun(&self) -> u64 {
        self.balance
    }

    pub(crate) fn staked_sun(&self) -> u128 {
        staked_sun(&self.rest)
    }

    pub(crate) fn is_contract(&self) -> bool {
        self.rest["type"] == "Contract"
    }

    pub(crate) const fn is_activated(&self) -> bool {
        self.address.is_some() || self.create_time.is_some() || self.balance > 0
    }

    /// java-tron's `TransactionCapsule.checkWeight` for a transaction with this one signature and
    /// no permission id. An account that never set its permissions is its own only key.
    pub(crate) fn can_sign_alone(&self, key: &address::Body) -> bool {
        self.owner_permission.as_ref().is_none_or(|permission| {
            let held = permission.keys.iter().find(|held| {
                address::Body::parse("permission key", &held.address).is_ok_and(|at| at == *key)
            });
            held.is_some_and(|held| held.weight != 0 && held.weight >= permission.threshold)
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub(crate) struct Resources {
    #[serde(rename = "freeNetLimit")]
    free_net_limit: Option<u64>,
    #[serde(rename = "freeNetUsed", default)]
    free_net_used: u64,
    #[serde(rename = "NetLimit", default)]
    net_limit: u64,
    #[serde(rename = "NetUsed", default)]
    net_used: u64,
    #[serde(rename = "EnergyLimit", default)]
    energy_limit: u64,
    #[serde(rename = "EnergyUsed", default)]
    energy_used: u64,
}

impl Resources {
    pub(crate) const fn has_free_limit(&self) -> bool {
        self.free_net_limit.is_some()
    }

    pub(crate) fn free_bandwidth(&self) -> u64 {
        self.free_net_limit.unwrap_or_default().saturating_sub(self.free_net_used)
    }

    pub(crate) const fn staked_bandwidth(&self) -> u64 {
        self.net_limit.saturating_sub(self.net_used)
    }

    pub(crate) const fn energy(&self) -> u64 {
        self.energy_limit.saturating_sub(self.energy_used)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct SmartContract {
    origin_address: Option<String>,
    #[serde(default)]
    consume_user_resource_percent: u64,
    #[serde(default)]
    origin_energy_limit: u64,
}

impl SmartContract {
    /// What java-tron's `ContractCapsule` reads an unset `origin_energy_limit` as.
    const DEFAULT_ORIGIN_ENERGY_LIMIT: u64 = 10_000_000;

    pub(crate) fn origin(&self) -> Option<&str> {
        self.origin_address.as_deref()
    }

    pub(crate) const fn origin_percent(&self) -> u64 {
        100u64.saturating_sub(self.consume_user_resource_percent)
    }

    pub(crate) const fn origin_energy_limit(&self) -> u64 {
        if self.origin_energy_limit == 0 {
            Self::DEFAULT_ORIGIN_ENERGY_LIMIT
        } else {
            self.origin_energy_limit
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ChainParameters {
    #[serde(rename = "chainParameter", default)]
    parameters: Vec<ChainParameter>,
}

#[derive(Debug, Clone, Deserialize)]
struct ChainParameter {
    key: String,
    value: Option<i64>,
}

impl ChainParameters {
    pub(crate) fn get(&self, key: &str) -> Option<i64> {
        self.parameters.iter().find(|entry| entry.key == key).and_then(|entry| entry.value)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ConstantCall {
    #[serde(default)]
    constant_result: Vec<String>,
    #[serde(default)]
    energy_used: u64,
    /// Already counted in `energy_used`.
    #[serde(default)]
    energy_penalty: u64,
    result: Option<CallResult>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct CallResult {
    #[serde(default)]
    result: bool,
    message: Option<String>,
}

impl ConstantCall {
    pub(crate) const fn energy_used(&self) -> u64 {
        self.energy_used
    }

    pub(crate) const fn energy_penalty(&self) -> u64 {
        self.energy_penalty
    }

    pub(crate) const fn has_result(&self) -> bool {
        self.result.is_some()
    }

    /// False when the node refused the request, as java-tron does unless it is told to run calls.
    pub(crate) const fn has_run(&self) -> bool {
        matches!(self.result, Some(CallResult { result: true, .. }))
    }

    /// `result.result` stays true on a revert, so the message is the only failure signal.
    pub(crate) fn failure(&self) -> Option<String> {
        let reported = self.result.as_ref().and_then(|result| result.message.as_deref());
        let message = reported.unwrap_or_default();
        if self.has_run() && message.is_empty() {
            return None;
        }
        if message.is_empty() {
            return Some(String::from("no reason given"));
        }
        Some(read_message(message))
    }

    pub(crate) fn first_word(&self) -> Option<&str> {
        self.constant_result.first().map(String::as_str)
    }
}

/// TRON sends `message` as hex for a revert and as plain text for a validation failure.
pub(crate) fn read_message(message: &str) -> String {
    let trimmed = message.trim();
    if trimmed.len() >= 8
        && let Ok(bytes) = hex::decode(trimmed)
        && let Ok(text) = String::from_utf8(bytes)
        && text.chars().all(|c| !c.is_control() || c == '\n')
        && text.chars().any(char::is_alphabetic)
    {
        return text;
    }
    trimmed.to_owned()
}

wire_enum! {
    /// `Transaction.Result.contractResult`, as `ret.contractRet` and `receipt.result` report it.
    pub(crate) enum ContractResult {
        Default => "DEFAULT",
        Success => "SUCCESS",
        Revert => "REVERT",
        BadJumpDestination => "BAD_JUMP_DESTINATION",
        OutOfMemory => "OUT_OF_MEMORY",
        PrecompiledContract => "PRECOMPILED_CONTRACT",
        StackTooSmall => "STACK_TOO_SMALL",
        StackTooLarge => "STACK_TOO_LARGE",
        IllegalOperation => "ILLEGAL_OPERATION",
        StackOverflow => "STACK_OVERFLOW",
        OutOfEnergy => "OUT_OF_ENERGY",
        OutOfTime => "OUT_OF_TIME",
        JvmStackOverFlow => "JVM_STACK_OVER_FLOW",
        Unknown => "UNKNOWN",
        TransferFailed => "TRANSFER_FAILED",
        InvalidCode => "INVALID_CODE",
        Unclassified => "UNCLASSIFIED",
    }
}

impl ContractResult {
    pub(crate) fn classify(text: &str) -> Self {
        Self::parse(text.trim().to_ascii_uppercase().as_str()).unwrap_or(Self::Unclassified)
    }

    /// java-tron has no name for a code newer than itself, and gives its number.
    fn read(value: &Value) -> Self {
        let Some(number) = value.as_u64() else {
            return Self::classify(value.as_str().unwrap_or_default());
        };
        let named = usize::try_from(number).ok().and_then(|number| Self::ALL.get(number));
        named.copied().unwrap_or(Self::Unclassified)
    }

    pub(crate) const fn is_success(self) -> bool {
        matches!(self, Self::Success)
    }
}

/// `gettransactioninfobyid` answers a bare `{}` for an unmined transaction.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct TransactionInfo {
    #[serde(rename = "blockNumber", default)]
    block_number: Option<u64>,
    #[serde(rename = "blockTimeStamp", default)]
    block_timestamp: Option<i64>,
    #[serde(default)]
    fee: u64,
    /// `FAILED`, or left out.
    result: Option<String>,
    #[serde(default)]
    receipt: Receipt,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Receipt {
    result: Option<Value>,
}

impl TransactionInfo {
    pub(crate) const fn height(&self) -> Option<u64> {
        self.block_number
    }

    pub(crate) const fn timestamp_millis(&self) -> Option<i64> {
        self.block_timestamp
    }

    pub(crate) const fn fee_sun(&self) -> u64 {
        self.fee
    }

    /// A native transfer's receipt has no result.
    pub(crate) fn result(&self) -> ContractResult {
        let named = self.receipt.result.as_ref().map(ContractResult::read);
        // What is left out reads as the default.
        match named.filter(|result| *result != ContractResult::Default) {
            Some(result) => result,
            None if self.result.as_deref() == Some("FAILED") => ContractResult::Unclassified,
            None => ContractResult::Success,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct TransactionRow {
    #[serde(rename = "txID", default)]
    txid: Option<String>,
}

impl TransactionRow {
    pub(crate) const fn is_found(&self) -> bool {
        self.txid.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{answered, body as body_of};
    use crate::route::Route;
    use crate::test_util::{OWNER, RECIPIENT};

    #[test]
    fn a_message_is_read_whether_it_is_hex_or_plain_words() {
        assert_eq!(
            read_message(&hex::encode("balance is not sufficient")),
            "balance is not sufficient"
        );
        assert_eq!(read_message("Contract validate error"), "Contract validate error");
        assert_eq!(read_message(" 0011 "), "0011", "hex that is not text stays as it arrived");
        assert_eq!(read_message("abc"), "abc", "odd length is not hex");
    }

    #[test]
    fn a_head_block_becomes_a_tapos_reference() {
        let answer = answered(
            Route::NowBlock,
            r#"{"blockID":"000000000515a651af7c721ebc0c55d84f973b989508d8f40ba10affa980fd3e",
                "block_header":{"raw_data":{"number":85304913,"timestamp":1786585806000}}}"#,
        );
        let block: NowBlock = answer.decode().expect("it decodes");
        let reference = block.block_ref(&answer).expect("a reference");
        assert_eq!(reference.number, 85_304_913);
        assert_eq!(reference.timestamp_millis, 1_786_585_806_000);
        assert_eq!(
            hex::encode(reference.block_id),
            "000000000515a651af7c721ebc0c55d84f973b989508d8f40ba10affa980fd3e"
        );
    }

    #[test]
    fn a_block_id_that_is_not_thirty_two_bytes_is_unusable_rather_than_guessed_at() {
        let answer = answered(Route::NowBlock, r#"{"blockID":"00ff"}"#);
        let block: NowBlock = answer.decode().expect("it decodes");
        let error = block.block_ref(&answer).expect_err("four bytes is not a block id");
        assert!(matches!(error, TronError::Shape { what: "block id", .. }), "{error:?}");
    }

    #[test]
    fn a_never_activated_account_is_told_apart_from_an_empty_one() {
        let absent: Account = answered(Route::Account, "{}").decode().expect("it decodes");
        assert_eq!((absent.balance_sun(), absent.is_activated()), (0, false));

        let empty_but_real: Account = answered(Route::Account, r#"{"address":"41ff","balance":0}"#)
            .decode()
            .expect("decodes");
        assert_eq!((empty_but_real.balance_sun(), empty_but_real.is_activated()), (0, true));

        let funded: Account =
            answered(Route::Account, r#"{"balance":7}"#).decode().expect("it decodes");
        assert_eq!((funded.balance_sun(), funded.is_activated()), (7, true));
    }

    /// The first row is from wallet-cli's `account-response.test.ts`.
    #[test]
    fn a_stake_counts_whatever_it_is_for_and_a_missing_amount_is_zero() {
        for (fields, staked_sun) in [
            (
                r#""frozenV2":[{"amount":1},{"type":"ENERGY","amount":2},
                    {"type":"TRON_POWER","amount":4},{"type":"OTHER","amount":8}],
                    "unfrozenV2":[{"unfreeze_amount":16,"unfreeze_expire_time":1700000000001}]"#,
                31,
            ),
            (r#""frozenV2":[{},{"type":"ENERGY"},{"type":"TRON_POWER"}]"#, 0),
            (r#""unfrozenV2":[{"unfreeze_amount":1},{"type":"ENERGY"}]"#, 1),
            (r#""delegated_frozenV2_balance_for_bandwidth":3"#, 3),
            (r#""account_resource":{"delegated_frozenV2_balance_for_energy":5}"#, 5),
            (r#""frozen":[{"frozen_balance":7,"expire_time":1}]"#, 7),
            (r#""account_resource":{"frozen_balance_for_energy":{"frozen_balance":9}}"#, 9),
            (r#""tron_power":{"frozen_balance":11}"#, 11),
            (r#""delegated_frozen_balance_for_bandwidth":13"#, 13),
            (r#""account_resource":{"delegated_frozen_balance_for_energy":15}"#, 15),
            (
                r#""acquired_delegated_frozenV2_balance_for_bandwidth":17,"account_resource":{
                    "acquired_delegated_frozenV2_balance_for_energy":19}"#,
                0,
            ),
            (r#""allowance":21"#, 0),
            (r#""frozen_supply":[{"frozen_balance":5}]"#, 0),
        ] {
            let body = format!(r#"{{"address":"{OWNER}","balance":100,{fields}}}"#);
            let account: Account = serde_json::from_str(&body).expect("an account");
            assert_eq!(account.staked_sun(), staked_sun, "{fields}");
            assert_eq!(account.balance_sun(), 100);
        }
    }

    #[test]
    fn a_key_signs_alone_unless_the_owner_permission_asks_for_more_than_its_weight() {
        let can_sign = |permission: &str| {
            let body = format!(r#"{{"address":"{OWNER}"{permission}}}"#);
            let account: Account = answered(Route::Account, &body).decode().expect("it decodes");
            account.can_sign_alone(&body_of(OWNER))
        };
        let permission = |threshold: i64, keys: &[(&str, i64)]| {
            let keys: Vec<String> = keys
                .iter()
                .map(|(address, weight)| format!(r#"{{"address":"{address}","weight":{weight}}}"#))
                .collect();
            format!(
                r#","owner_permission":{{"permission_name":"owner","threshold":{threshold},
                    "keys":[{}]}}"#,
                keys.join(",")
            )
        };
        assert!(can_sign(""), "an account that never set its permissions");
        assert!(can_sign(&permission(1, &[(OWNER, 1)])), "what java-tron writes by default");
        assert!(can_sign(&permission(2, &[(RECIPIENT, 1), (OWNER, 2)])));
        assert!(!can_sign(&permission(2, &[(OWNER, 1), (RECIPIENT, 1)])));
        assert!(!can_sign(&permission(1, &[(RECIPIENT, 1)])), "the account was handed over");
    }

    #[test]
    fn an_omitted_resource_number_is_zero_and_a_pool_never_goes_negative() {
        let fresh: Resources =
            answered(Route::AccountResource, r#"{"freeNetLimit":600}"#).decode().expect("decodes");
        assert_eq!(fresh.free_bandwidth(), 600);
        assert_eq!(fresh.staked_bandwidth(), 0);
        assert_eq!(fresh.energy(), 0);

        let spent: Resources = answered(
            Route::AccountResource,
            r#"{"freeNetLimit":600,"freeNetUsed":900,"NetLimit":10,"NetUsed":4,"EnergyLimit":19}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(spent.free_bandwidth(), 0, "used above the limit is empty, never negative");
        assert_eq!(spent.staked_bandwidth(), 6);
        assert_eq!(spent.energy(), 19);
    }

    #[test]
    fn a_contract_reads_unset_energy_terms_as_java_tron_does() {
        let usdt: SmartContract = answered(
            Route::Contract,
            r#"{"origin_address":"THPvaUhoh2Qn2y9THCZML3H815hhFhn5YC",
                "consume_user_resource_percent":30,"origin_energy_limit":10000000}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(usdt.origin(), Some("THPvaUhoh2Qn2y9THCZML3H815hhFhn5YC"));
        assert_eq!((usdt.origin_percent(), usdt.origin_energy_limit()), (70, 10_000_000));

        let unset: SmartContract =
            answered(Route::Contract, r#"{"origin_address":"TKGRE6oiU3rEzasue4MsB6sCXXSTx9BAe3"}"#)
                .decode()
                .expect("decodes");
        assert_eq!(unset.origin_percent(), 100, "the caller pays nothing of its own accord");
        assert_eq!(unset.origin_energy_limit(), 10_000_000);

        let absent: SmartContract = answered(Route::Contract, "{}").decode().expect("decodes");
        assert_eq!(absent.origin(), None);
    }

    #[test]
    fn a_constant_call_that_reverted_is_a_failure_even_though_the_request_was_fine() {
        let ok: ConstantCall = answered(
            Route::ConstantContract,
            r#"{"constant_result":["07"],"result":{"result":true},"energy_used":9,"energy_penalty":2}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(ok.failure(), None);
        assert_eq!(ok.first_word(), Some("07"));
        assert_eq!((ok.energy_used(), ok.energy_penalty()), (9, 2));

        let reverted: ConstantCall = answered(
            Route::ConstantContract,
            r#"{"result":{"result":true,"message":"524556455254206f70636f6465206578656375746564"}}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(reverted.failure().as_deref(), Some("REVERT opcode executed"));

        let bare: ConstantCall =
            answered(Route::ConstantContract, r#"{"result":{"result":false}}"#)
                .decode()
                .expect("decodes");
        assert_eq!(bare.failure().as_deref(), Some("no reason given"));
    }

    #[test]
    fn a_receipt_without_a_result_is_a_native_transfer_that_succeeded() {
        let native: TransactionInfo = answered(
            Route::TransactionInfoById,
            r#"{"id":"aa","blockNumber":7,"blockTimeStamp":1,"receipt":{"net_usage":265}}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(native.height(), Some(7));
        assert_eq!(native.result(), ContractResult::Success);
        assert_eq!(native.fee_sun(), 0);

        let burnt: TransactionInfo = answered(
            Route::TransactionInfoById,
            r#"{"id":"bb","blockNumber":9,"fee":345000,"receipt":{"result":"OUT_OF_ENERGY"}}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(burnt.result(), ContractResult::OutOfEnergy);
        assert!(!burnt.result().is_success());
        assert_eq!(burnt.fee_sun(), 345_000);

        let trimmed: TransactionInfo = answered(
            Route::TransactionInfoById,
            r#"{"id":"cc","blockNumber":9,"result":"FAILED","receipt":{}}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(trimmed.result(), ContractResult::Unclassified);

        let unmined: TransactionInfo =
            answered(Route::TransactionInfoById, "{}").decode().expect("decodes");
        assert_eq!(unmined.height(), None, "a transaction that is not mined has no block");
    }

    #[test]
    fn a_receipt_fails_a_call_at_either_level_and_by_name_or_number() {
        for (body, is_success) in [
            (r#"{"receipt":{"result":"SUCCESS"}}"#, true),
            (r#"{"receipt":{"result":"REVERT"}}"#, false),
            (r#"{"result":"FAILED","receipt":{"result":"OUT_OF_ENERGY"}}"#, false),
            (r#"{"result":"FAILED","receipt":{}}"#, false),
            (r#"{"result":"FAILED","receipt":{"result":"DEFAULT"}}"#, false),
            (r#"{"receipt":{"result":"DEFAULT"}}"#, true),
            (r#"{"receipt":{}}"#, true),
            (r#"{"receipt":{"result":17}}"#, false),
            (r#"{"receipt":{"result":2}}"#, false),
            (r#"{"receipt":{"result":1}}"#, true),
            (r#"{"receipt":{"result":0}}"#, true),
        ] {
            let info: TransactionInfo =
                answered(Route::TransactionInfoById, body).decode().expect("decodes");
            assert_eq!(info.result().is_success(), is_success, "{body}");
        }
    }

    /// java-tron's `Transaction.Result.contractResult`, numbered from zero.
    #[test]
    fn a_contract_result_is_the_same_by_its_name_and_by_the_protocols_number() {
        let table = [
            "DEFAULT",
            "SUCCESS",
            "REVERT",
            "BAD_JUMP_DESTINATION",
            "OUT_OF_MEMORY",
            "PRECOMPILED_CONTRACT",
            "STACK_TOO_SMALL",
            "STACK_TOO_LARGE",
            "ILLEGAL_OPERATION",
            "STACK_OVERFLOW",
            "OUT_OF_ENERGY",
            "OUT_OF_TIME",
            "JVM_STACK_OVER_FLOW",
            "UNKNOWN",
            "TRANSFER_FAILED",
            "INVALID_CODE",
        ];
        assert_eq!(table.len() + 1, ContractResult::COUNT, "and one for a word none of them is");
        for (number, name) in table.into_iter().enumerate() {
            let result = ContractResult::classify(name);
            assert_eq!(result.as_str(), name);
            assert_eq!(ContractResult::read(&number.into()), result);
        }
        assert_eq!(ContractResult::read(&table.len().into()), ContractResult::Unclassified);
    }

    #[test]
    fn every_contract_result_has_one_spelling_and_only_success_succeeds() {
        for result in ContractResult::ALL {
            assert_eq!(ContractResult::parse(result.as_str()), Some(result), "{result}");
            assert_eq!(result.is_success(), result == ContractResult::Success, "{result}");
        }
        assert_eq!(ContractResult::classify(" success "), ContractResult::Success);
        assert_eq!(
            ContractResult::classify("SOMETHING_THE_VM_ADDED"),
            ContractResult::Unclassified
        );
    }

    #[test]
    fn a_transaction_the_network_has_never_seen_is_an_empty_row() {
        let missing: TransactionRow =
            answered(Route::TransactionById, "{}").decode().expect("decodes");
        assert!(!missing.is_found());
        let held: TransactionRow =
            answered(Route::TransactionById, r#"{"txID":"aa"}"#).decode().expect("decodes");
        assert!(held.is_found());
    }
}
