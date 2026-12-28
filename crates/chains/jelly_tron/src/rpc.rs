//! java-tron's JSON omits protobuf default values, so a missing number reads as zero.

use std::time::Duration;

use jelly_core::{AddressControl, EndpointLabel, TxOutcome, confirmations, wire_enum};
use serde::{
    Deserialize,
    de::{DeserializeOwned, IgnoredAny},
};
use serde_json::Value;

use crate::abi;
use crate::address;
use crate::entry::SPEC;
use crate::error::TronError;
use crate::node::Answered;
use crate::params::ChainParams;
use crate::route::{Request, Route};

/// Whether an answer says what `request` asks for, so the pool can ask another endpoint. A contract's
/// own answer and the rows of a history are judged apart, since every endpoint gives the same ones.
pub(crate) fn is_readable(request: &Request, body: &str) -> bool {
    fn read<T: DeserializeOwned>(body: &str) -> Option<T> {
        serde_json::from_str(body).ok()
    }
    let asked = |name: &str| -> Option<String> {
        let sent: Value = read(request.body()?)?;
        Some(sent.get(name)?.as_str()?.to_owned())
    };
    // An account that was never activated, or a transaction the endpoint doesn't have.
    let is_empty = body.trim() == "{}";
    match request.route() {
        Route::NowBlock => read::<NowBlock>(body).is_some_and(|block| block.is_whole()),
        Route::Account => {
            let same = |account: Account| {
                body_of(account.address?.as_str()).zip(body_of(&asked("address")?))
            };
            is_empty || read(body).and_then(same).is_some_and(|(held, asked)| held == asked)
        }
        Route::AccountResource => read::<Resources>(body).is_some(),
        Route::ChainParameters => read::<ChainParameters>(body)
            .is_some_and(|parameters| ChainParams::from(&parameters).is_from_chain),
        Route::ConstantContract => read::<ConstantCall>(body).is_some_and(|call| {
            let is_transfer =
                asked("function_selector").as_deref() == Some(abi::TRANSFER_SIGNATURE);
            call.failure().is_some()
                || (call.first_word().is_some() && !(is_transfer && call.energy_used == 0))
        }),
        Route::Contract => {
            read::<SmartContract>(body).is_some_and(|contract| contract.origin_address.is_some())
        }
        Route::TransactionById => {
            is_empty || read::<TransactionRow>(body).is_some_and(|row| row.txid == asked("value"))
        }
        Route::TransactionInfoById => {
            is_empty
                || read::<TransactionInfo>(body)
                    .is_some_and(|info| info.height().is_some() && info.id == asked("value"))
        }
        Route::NativeHistory | Route::TokenHistory | Route::InternalHistory => {
            read::<Listed>(body).is_some()
        }
        Route::BroadcastHex | Route::BroadcastTransaction => true,
    }
}

#[derive(Debug, Deserialize)]
struct Listed {
    #[serde(rename = "data")]
    _rows: Vec<IgnoredAny>,
}

/// The database holds no height past `i64::MAX`, and a row with one would hold back the rows stored
/// with it.
pub(crate) fn storable(height: u64) -> Option<u64> {
    i64::try_from(height).ok().map(|_| height)
}

fn body_of(address: &str) -> Option<address::Body> {
    address::Body::parse("account", address).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockRef {
    pub(crate) number: u64,
    pub(crate) block_id: [u8; 32],
    pub(crate) timestamp_millis: i64,
}

/// java-tron's `ChainConstant.BLOCK_PRODUCED_INTERVAL`. Two blocks are never closer.
pub(crate) const BLOCK_MILLIS: i64 = 3_000;

impl BlockRef {
    /// About when a block of that time was mined, for a row that names none.
    pub(crate) fn height_near(&self, mined_millis: i64) -> u64 {
        let blocks = self.timestamp_millis.saturating_sub(mined_millis) / BLOCK_MILLIS;
        self.number.saturating_sub(u64::try_from(blocks).unwrap_or_default()).max(1)
    }

    pub(crate) fn has_settled(&self, height: u64) -> bool {
        confirmations(Some(height), self.number) >= SPEC.settled_confirmations
    }

    /// The block's time and not the local clock's, since the network judges an expiry by it.
    pub(crate) fn millis_after(&self, window: Duration) -> Result<i64, TronError> {
        let window_millis = i64::try_from(window.as_millis()).expect("a ten-minute window");
        self.timestamp_millis
            .checked_add(window_millis)
            .ok_or(TronError::Overflow { what: "an expiration time" })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Head {
    pub(crate) block: BlockRef,
    pub(crate) endpoint: EndpointLabel,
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

#[derive(Debug, Clone, Copy, Default, Deserialize)]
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

    fn id(&self) -> Option<[u8; 32]> {
        hex::decode(&self.block_id).ok()?.try_into().ok()
    }

    fn is_whole(&self) -> bool {
        let BlockHeaderRaw { number, timestamp } = self.block_header.raw_data;
        self.id().is_some() && number > 0 && storable(number).is_some() && timestamp > 0
    }

    pub(crate) fn block_ref(&self, answer: &Answered) -> Result<BlockRef, TronError> {
        let block_id = self.id().ok_or_else(|| answer.unusable("block id"))?;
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
    #[serde(default)]
    active_permission: Vec<Permission>,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    frozen: Vec<Frozen>,
    tron_power: Option<Frozen>,
    #[serde(default)]
    delegated_frozen_balance_for_bandwidth: u64,
    #[serde(rename = "frozenV2", default)]
    frozen_v2: Vec<FrozenV2>,
    #[serde(rename = "unfrozenV2", default)]
    unfrozen_v2: Vec<UnfrozenV2>,
    #[serde(rename = "delegated_frozenV2_balance_for_bandwidth", default)]
    delegated_frozen_v2_balance_for_bandwidth: u64,
    #[serde(rename = "account_resource", default)]
    resource: AccountResource,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AccountResource {
    #[serde(rename = "frozen_balance_for_energy")]
    frozen: Option<Frozen>,
    #[serde(rename = "delegated_frozen_balance_for_energy", default)]
    delegated: u64,
    #[serde(rename = "delegated_frozenV2_balance_for_energy", default)]
    delegated_v2: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Frozen {
    #[serde(rename = "frozen_balance", default)]
    amount: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct FrozenV2 {
    #[serde(default)]
    amount: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct UnfrozenV2 {
    #[serde(default)]
    unfreeze_amount: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Permission {
    #[serde(default)]
    threshold: i64,
    #[serde(default)]
    keys: Vec<PermissionKey>,
    /// Only on an active permission. In hex, one bit for each contract type, the lowest first.
    #[serde(default)]
    operations: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PermissionKey {
    #[serde(default)]
    address: String,
    #[serde(default)]
    weight: i64,
}

/// The contract types that can take coins or tokens out of an account: `TransferContract`,
/// `TransferAssetContract`, `CreateSmartContract`, `TriggerSmartContract`, and
/// `AccountPermissionUpdateContract`.
const TAKING_CONTRACTS: [usize; 5] = [1, 2, 30, 31, 46];

impl Permission {
    fn can_take(&self) -> bool {
        let operations = hex::decode(&self.operations).unwrap_or_default();
        TAKING_CONTRACTS.iter().any(|contract| {
            operations.get(contract / 8).is_some_and(|byte| byte & (1 << (contract % 8)) != 0)
        })
    }

    /// Whether the keys that aren't `is_own` can use it without one that is.
    fn is_met_by_others(&self, is_own: impl Fn(&address::Body) -> bool) -> bool {
        let others = self
            .keys
            .iter()
            .filter(|held| body_of(&held.address).is_none_or(|key| !is_own(&key)))
            .map(|held| i128::from(held.weight))
            .sum::<i128>();
        others > 0 && others >= i128::from(self.threshold)
    }
}

impl Account {
    /// All that is staked, on loan to other accounts, or waiting out the days after an unstake.
    ///
    /// java-tron leaves a loan out of the stake, and a zero out of its JSON.
    pub(crate) fn staked_sun(&self) -> u128 {
        let resource = &self.resource;
        let first_model = self.frozen.iter().chain(&self.tron_power).chain(&resource.frozen);
        first_model
            .map(|entry| entry.amount)
            .chain(self.frozen_v2.iter().map(|entry| entry.amount))
            .chain(self.unfrozen_v2.iter().map(|entry| entry.unfreeze_amount))
            .chain([
                self.delegated_frozen_balance_for_bandwidth,
                self.delegated_frozen_v2_balance_for_bandwidth,
                resource.delegated,
                resource.delegated_v2,
            ])
            .map(u128::from)
            .sum()
    }

    /// `is_own` names the keys the wallet holds, `key` among them.
    pub(crate) fn control(
        &self,
        key: &address::Body,
        is_own: impl Fn(&address::Body) -> bool,
    ) -> AddressControl {
        let has_other = self
            .owner_permission
            .iter()
            .chain(self.active_permission.iter().filter(|permission| permission.can_take()))
            .any(|permission| permission.is_met_by_others(&is_own));
        if !self.can_sign_alone(key) {
            AddressControl::Lost
        } else if has_other {
            AddressControl::Shared
        } else {
            AddressControl::Sole
        }
    }

    pub(crate) const fn balance_sun(&self) -> u64 {
        self.balance
    }

    pub(crate) const fn is_activated(&self) -> bool {
        self.address.is_some() || self.create_time.is_some() || self.balance > 0
    }

    pub(crate) fn is_contract(&self) -> bool {
        self.kind == "Contract"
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
    #[serde(rename = "freeNetLimit", default)]
    free_net_limit: u64,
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
    pub(crate) const fn free_bandwidth(&self) -> u64 {
        self.free_net_limit.saturating_sub(self.free_net_used)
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
    #[serde(default)]
    result: CallResult,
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

    /// Not so when the node refused the request, or the VM stopped with anything but a revert.
    pub(crate) const fn has_run(&self) -> bool {
        self.result.result
    }

    /// `result.result` stays true on a revert, so the message is the only failure signal.
    pub(crate) fn failure(&self) -> Option<String> {
        let message = self.result.message.as_deref().unwrap_or_default();
        if self.result.result && message.is_empty() {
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
    /// `Transaction.Result.contractResult`, as `ret.contractRet` and `receipt.result` report it, in
    /// the order the protocol numbers them.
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
    fn classify(text: &str) -> Self {
        Self::parse(text.trim().to_ascii_uppercase().as_str()).unwrap_or(Self::Unclassified)
    }

    pub(crate) const fn outcome(self) -> TxOutcome {
        match self {
            Self::Success => TxOutcome::Success,
            // Protobuf's word for a field nobody set.
            Self::Default => TxOutcome::Unknown,
            Self::Revert
            | Self::BadJumpDestination
            | Self::OutOfMemory
            | Self::PrecompiledContract
            | Self::StackTooSmall
            | Self::StackTooLarge
            | Self::IllegalOperation
            | Self::StackOverflow
            | Self::OutOfEnergy
            | Self::OutOfTime
            | Self::JvmStackOverFlow
            | Self::Unknown
            | Self::TransferFailed
            | Self::InvalidCode
            | Self::Unclassified => TxOutcome::Failed,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum ReportedResult {
    Name(String),
    /// How java-tron writes a code newer than itself.
    Number(usize),
}

impl ReportedResult {
    pub(crate) fn named(&self) -> ContractResult {
        match self {
            Self::Name(name) => ContractResult::classify(name),
            Self::Number(number) => {
                ContractResult::ALL.get(*number).copied().unwrap_or(ContractResult::Unclassified)
            }
        }
    }
}

/// `gettransactioninfobyid` answers a bare `{}` for an unmined transaction.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct TransactionInfo {
    id: Option<String>,
    #[serde(rename = "blockNumber", default)]
    block_number: Option<u64>,
    #[serde(rename = "blockTimeStamp", default)]
    block_timestamp: Option<i64>,
    #[serde(default)]
    fee: u64,
    /// `SUCESS`, which java-tron leaves out, or `FAILED`.
    result: Option<Value>,
    #[serde(default)]
    receipt: Receipt,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Receipt {
    result: Option<ReportedResult>,
}

impl TransactionInfo {
    pub(crate) fn mined_at(block_number: Option<u64>) -> Self {
        Self { block_number, ..Self::default() }
    }

    pub(crate) fn height(&self) -> Option<u64> {
        self.block_number.and_then(storable)
    }

    pub(crate) const fn timestamp_millis(&self) -> Option<i64> {
        self.block_timestamp
    }

    pub(crate) const fn fee_sun(&self) -> u64 {
        self.fee
    }

    /// Only a contract call's receipt has a result.
    pub(crate) fn result(&self) -> Option<ContractResult> {
        self.receipt.result.as_ref().map(ReportedResult::named)
    }

    /// `is_call` when the transaction calls a contract. One whose receipt doesn't say how that went
    /// is of unknown outcome.
    pub(crate) fn outcome(&self, is_call: bool) -> TxOutcome {
        if self.result.as_ref().is_some_and(|result| result == "FAILED") {
            return TxOutcome::Failed;
        }
        let outcome = self.result().map_or(TxOutcome::Unknown, ContractResult::outcome);
        if outcome == TxOutcome::Unknown && !is_call { TxOutcome::Success } else { outcome }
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
    use crate::test_util::{OWNER, RECIPIENT, USDT};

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
        ] {
            let body = format!(r#"{{"address":"{OWNER}","balance":100,{fields}}}"#);
            let account: Account = serde_json::from_str(&body).expect("an account");
            assert_eq!(account.staked_sun(), staked_sun, "{fields}");
            assert_eq!(account.balance_sun(), 100);
        }
    }

    /// The operations java-tron gives a new account, as two full nodes answered on 2026-12-28.
    const OPERATIONS: &str = "7fff1fc0033ec30f000000000000000000000000000000000000000000000000";

    #[test]
    fn an_account_is_shared_once_others_can_move_its_coins_without_the_wallet() {
        const STRANGER: &str = USDT;
        let permission = |threshold: i64, keys: &[(&str, i64)], operations: &str| {
            let keys: Vec<String> = keys
                .iter()
                .map(|(address, weight)| format!(r#"{{"address":"{address}","weight":{weight}}}"#))
                .collect();
            format!(
                r#"{{"threshold":{threshold},"operations":"{operations}","keys":[{}]}}"#,
                keys.join(",")
            )
        };
        let control = |owner: &str, active: &str| {
            let body = format!(
                r#"{{"address":"{OWNER}","owner_permission":{owner},"active_permission":[{active}]}}"#
            );
            let account: Account = serde_json::from_str(&body).expect("an account");
            let own = [body_of(OWNER), body_of(RECIPIENT)];
            account.control(&own[0], |key| own.contains(key))
        };
        let owner = |threshold: i64, keys: &[(&str, i64)]| permission(threshold, keys, "");
        let own = owner(1, &[(OWNER, 1)]);
        let default = permission(1, &[(OWNER, 1)], OPERATIONS);
        let voting = format!("10{}", "00".repeat(31));
        for (owner_permission, active, expected) in [
            (own.clone(), default.clone(), AddressControl::Sole),
            (own.clone(), String::new(), AddressControl::Sole),
            (owner(1, &[(STRANGER, 1)]), default.clone(), AddressControl::Lost),
            (owner(2, &[(OWNER, 1), (STRANGER, 1)]), default.clone(), AddressControl::Lost),
            (owner(1, &[(OWNER, 1), (STRANGER, 1)]), default.clone(), AddressControl::Shared),
            (owner(2, &[(OWNER, 2), (STRANGER, 1)]), default.clone(), AddressControl::Sole),
            (
                owner(2, &[(OWNER, 2), (STRANGER, 1), ("unreadable", 1)]),
                default.clone(),
                AddressControl::Shared,
            ),
            (owner(1, &[(OWNER, 1), (RECIPIENT, 1)]), default, AddressControl::Sole),
            (own.clone(), permission(1, &[(STRANGER, 1)], OPERATIONS), AddressControl::Shared),
            (own.clone(), permission(1, &[(STRANGER, 1)], &voting), AddressControl::Sole),
            (own.clone(), permission(1, &[(STRANGER, 1)], "zz"), AddressControl::Sole),
            (own, permission(2, &[(OWNER, 1), (STRANGER, 1)], OPERATIONS), AddressControl::Sole),
        ] {
            let seen = control(&owner_permission, &active);
            assert_eq!(seen, expected, "{owner_permission} {active}");
        }
        let never_set: Account = serde_json::from_str("{}").expect("an account");
        assert_eq!(never_set.control(&body_of(OWNER), |_| false), AddressControl::Sole);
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
    fn a_receipt_without_a_result_is_a_trx_transfer_that_succeeded() {
        let native: TransactionInfo = answered(
            Route::TransactionInfoById,
            r#"{"id":"aa","blockNumber":7,"blockTimeStamp":1,"receipt":{"net_usage":265}}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(native.height(), Some(7));
        assert_eq!(native.outcome(false), TxOutcome::Success);
        assert_eq!(native.fee_sun(), 0);

        let burnt: TransactionInfo = answered(
            Route::TransactionInfoById,
            r#"{"id":"bb","blockNumber":9,"fee":345000,"receipt":{"result":"OUT_OF_ENERGY"}}"#,
        )
        .decode()
        .expect("decodes");
        assert_eq!(burnt.result(), Some(ContractResult::OutOfEnergy));
        assert_eq!(burnt.outcome(true), TxOutcome::Failed);
        assert_eq!(burnt.fee_sun(), 345_000);

        let unmined: TransactionInfo =
            answered(Route::TransactionInfoById, "{}").decode().expect("decodes");
        assert_eq!(unmined.height(), None, "a transaction that is not mined has no block");
    }

    #[test]
    fn a_receipt_fails_a_call_at_either_level_and_by_name_or_number() {
        for (body, outcome) in [
            (r#"{"receipt":{"result":"SUCCESS"}}"#, TxOutcome::Success),
            (r#"{"receipt":{"result":"REVERT"}}"#, TxOutcome::Failed),
            (r#"{"result":"FAILED","receipt":{"result":"OUT_OF_ENERGY"}}"#, TxOutcome::Failed),
            (r#"{"result":"FAILED","receipt":{}}"#, TxOutcome::Failed),
            (r#"{"result":"FAILED","receipt":{"result":"DEFAULT"}}"#, TxOutcome::Failed),
            (r#"{"receipt":{"result":"DEFAULT"}}"#, TxOutcome::Unknown),
            (r#"{"receipt":{}}"#, TxOutcome::Unknown),
            (r#"{"receipt":{"result":17}}"#, TxOutcome::Failed),
            (r#"{"receipt":{"result":2}}"#, TxOutcome::Failed),
            (r#"{"receipt":{"result":1}}"#, TxOutcome::Success),
            (r#"{"receipt":{"result":0}}"#, TxOutcome::Unknown),
        ] {
            let info: TransactionInfo =
                answered(Route::TransactionInfoById, body).decode().expect("decodes");
            assert_eq!(info.outcome(true), outcome, "{body}");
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
            assert_eq!(ReportedResult::Number(number).named(), result);
        }
        assert_eq!(ReportedResult::Number(table.len()).named(), ContractResult::Unclassified);
    }

    #[test]
    fn every_contract_result_has_one_spelling_and_only_success_succeeds() {
        for result in ContractResult::ALL {
            assert_eq!(ContractResult::parse(result.as_str()), Some(result), "{result}");
            let expected = match result.as_str() {
                "SUCCESS" => TxOutcome::Success,
                "DEFAULT" => TxOutcome::Unknown,
                _ => TxOutcome::Failed,
            };
            assert_eq!(result.outcome(), expected, "{result}");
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
