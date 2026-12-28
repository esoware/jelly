use std::fmt;

use alloy::primitives::{Address, B256};
use async_trait::async_trait;
use jelly_core::{Clock, Deadline, TxCall};
use serde::Deserialize;

use crate::error::EvmError;

/// Without one, sync reads `eth_getLogs`, and native transfers show up only as balance
/// changes unless the network logs them.
///
/// A read still going at `deadline` returns what it has, truncated.
#[async_trait]
pub trait HistoryApi: Send + Sync + fmt::Debug {
    async fn native(
        &self,
        address: Address,
        start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<NativeRow>, EvmError>;

    async fn tokens(
        &self,
        address: Address,
        start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<TokenRow>, EvmError>;

    async fn internal(
        &self,
        address: Address,
        start_block: u64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<HistoryPage<InternalRow>, EvmError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage<T> {
    rows: Vec<T>,
    is_truncated: bool,
}

impl<T> HistoryPage<T> {
    pub const fn complete(rows: Vec<T>) -> Self {
        Self { rows, is_truncated: false }
    }

    pub const fn truncated(rows: Vec<T>) -> Self {
        Self { rows, is_truncated: true }
    }

    pub fn rows(&self) -> &[T] {
        &self.rows
    }

    /// Set when the service stopped short, so the cursor advances only as far as the
    /// rows reach.
    pub const fn is_truncated(&self) -> bool {
        self.is_truncated
    }

    pub(crate) fn highest_block(&self) -> Option<u64>
    where
        T: HistoryRow,
    {
        self.rows.iter().map(HistoryRow::block).max()
    }
}

pub(crate) trait HistoryRow {
    fn block(&self) -> u64;
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeRow {
    #[serde(deserialize_with = "text::decimal")]
    pub block_number: u64,
    #[serde(rename = "timeStamp", deserialize_with = "text::decimal")]
    pub timestamp: i64,
    pub hash: B256,
    pub from: Address,
    #[serde(default, deserialize_with = "text::address")]
    pub to: Option<Address>,
    #[serde(deserialize_with = "text::decimal")]
    pub value: u128,
    #[serde(default, deserialize_with = "text::optional_decimal")]
    pub gas_used: Option<u64>,
    #[serde(default, deserialize_with = "text::optional_decimal")]
    pub gas_price: Option<u128>,
    #[serde(rename = "isError", default, deserialize_with = "text::flag")]
    pub is_failed: bool,
    #[serde(default, deserialize_with = "text::optional_decimal")]
    pub nonce: Option<u64>,
    #[serde(rename = "input", default, deserialize_with = "text::permission")]
    pub call: Option<TxCall>,
}

impl HistoryRow for NativeRow {
    fn block(&self) -> u64 {
        self.block_number
    }
}

/// `tokenDecimal` is ignored, because the contract controls what it reports.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRow {
    #[serde(deserialize_with = "text::decimal")]
    pub block_number: u64,
    #[serde(rename = "timeStamp", deserialize_with = "text::decimal")]
    pub timestamp: i64,
    pub hash: B256,
    pub from: Address,
    pub to: Address,
    pub contract_address: Address,
    #[serde(deserialize_with = "text::decimal")]
    pub value: u128,
    #[serde(default, deserialize_with = "text::optional_decimal")]
    pub gas_used: Option<u64>,
    #[serde(default, deserialize_with = "text::optional_decimal")]
    pub gas_price: Option<u128>,
}

impl HistoryRow for TokenRow {
    fn block(&self) -> u64 {
        self.block_number
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InternalRow {
    #[serde(deserialize_with = "text::decimal")]
    pub block_number: u64,
    #[serde(rename = "timeStamp", deserialize_with = "text::decimal")]
    pub timestamp: i64,
    pub hash: B256,
    pub from: Address,
    #[serde(default, deserialize_with = "text::address")]
    pub to: Option<Address>,
    #[serde(deserialize_with = "text::decimal")]
    pub value: u128,
    #[serde(rename = "isError", default, deserialize_with = "text::flag")]
    pub is_failed: bool,
    /// A delegate call, static call or call code moves no coin, whatever value the row
    /// reports.
    #[serde(rename = "type", default, deserialize_with = "text::context_call")]
    pub is_context_call: bool,
}

impl InternalRow {
    pub(crate) const fn moves_coin(&self) -> bool {
        self.value > 0 && !self.is_failed && !self.is_context_call
    }
}

impl HistoryRow for InternalRow {
    fn block(&self) -> u64 {
        self.block_number
    }
}

mod text {
    use std::str::FromStr;

    use alloy::primitives::{Address, hex};
    use jelly_core::TxCall;
    use serde::de::Error as _;
    use serde::{Deserialize as _, Deserializer};

    use crate::abi;

    pub(super) fn decimal<'de, D: Deserializer<'de>, T: FromStr>(
        deserializer: D,
    ) -> Result<T, D::Error> {
        let raw = <&str>::deserialize(deserializer)?;
        raw.trim().parse().map_err(|_| D::Error::custom("not a decimal integer"))
    }

    pub(super) fn optional_decimal<'de, D: Deserializer<'de>, T: FromStr>(
        deserializer: D,
    ) -> Result<Option<T>, D::Error> {
        let raw = Option::<&str>::deserialize(deserializer)?;
        Ok(raw.and_then(|raw| raw.trim().parse().ok()))
    }

    /// The start of the call data is enough, and a service can cut the rest.
    pub(super) fn permission<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<TxCall>, D::Error> {
        let raw = Option::<&str>::deserialize(deserializer)?;
        let digits = raw.and_then(|raw| raw.trim().strip_prefix("0x"));
        let start = digits.and_then(|digits| digits.get(..2 * abi::PERMISSION_CALL_BYTES));
        Ok(start.and_then(|start| abi::permission_call(&hex::decode(start).ok()?)))
    }

    pub(super) fn flag<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
        let raw = <&str>::deserialize(deserializer)?;
        Ok(raw.trim() == "1")
    }

    pub(super) fn context_call<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<bool, D::Error> {
        let raw = <&str>::deserialize(deserializer)?;
        let kind = raw.trim();
        Ok(["delegatecall", "staticcall", "callcode"]
            .iter()
            .any(|call| kind.eq_ignore_ascii_case(call)))
    }

    pub(super) fn address<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Address>, D::Error> {
        let raw = <&str>::deserialize(deserializer)?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        trimmed.parse().map(Some).map_err(|_| D::Error::custom("not an address"))
    }
}
