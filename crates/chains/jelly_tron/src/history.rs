//! A token transfer of zero is ignored. Anyone can log one between any two addresses, and a
//! zero `transferFrom` from a victim to a lookalike address plants the lookalike in its history.
//!
//! A full node keeps internal transfers in a receipt only when configured to, so they come from
//! the indexer.

use std::cmp::{Ordering, Reverse};

use jelly_core::{Amount, AssetId, Token, TxDirection, TxId, TxOutcome, TxRecord, TxRecordBuilder};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

use crate::abi;
use crate::address;
use crate::config::{CHAIN, TRX};
use crate::pending::millis_to_secs;
use crate::raw::Contract;
use crate::rpc::ContractResult;
use crate::token::TokenTable;

const TARGET: &str = "jelly::tron::history";

#[derive(Debug, Deserialize)]
pub(crate) struct Page {
    pub(crate) data: Vec<Box<RawValue>>,
    #[serde(default)]
    meta: PageMeta,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PageMeta {
    fingerprint: Option<String>,
}

impl Page {
    pub(crate) fn fingerprint(&self) -> Option<&str> {
        self.meta.fingerprint.as_deref()
    }

    /// Passes over a row that doesn't decode, since it would hide every newer payment for good.
    pub(crate) fn rows<T: DeserializeOwned>(self) -> Vec<T> {
        let read = |row: Box<RawValue>| {
            let row = serde_json::from_str(row.get()).ok();
            if row.is_none() {
                tracing::warn!(target: TARGET, "skipped an unreadable history row");
            }
            row
        };
        self.data.into_iter().filter_map(read).collect()
    }
}

pub(crate) trait Row {
    fn txid(&self) -> &str;
    fn timestamp_millis(&self) -> Option<i64>;
}

pub(crate) trait Recorded: Row {
    /// `TronGrid`'s TRC-20 rows carry none.
    fn height(&self) -> Option<u64>;
    fn records(
        &self,
        address_id: i64,
        watched: &address::Body,
        tokens: &TokenTable,
    ) -> Vec<TxRecordBuilder>;
}

pub(crate) fn place(
    record: TxRecordBuilder,
    height: Option<u64>,
    timestamp_millis: Option<i64>,
    tip_height: u64,
) -> TxRecord {
    match (height, timestamp_millis) {
        (Some(height), _) => {
            record.confirmed_at(height, timestamp_millis.map(millis_to_secs), tip_height)
        }
        (None, Some(seen)) => record.seen_at(millis_to_secs(seen)),
        (None, None) => record,
    }
    .build()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct NativeRow {
    #[serde(rename = "txID", default)]
    txid: String,
    #[serde(default)]
    raw_data: NativeRawData,
    #[serde(rename = "blockNumber", default)]
    block_number: Option<u64>,
    block_timestamp: Option<i64>,
    #[serde(default)]
    ret: Vec<NativeRet>,
    #[serde(default)]
    net_fee: u64,
    #[serde(default)]
    energy_fee: u64,
    #[serde(default)]
    internal_transactions: Vec<InternalRow>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct NativeRawData {
    #[serde(default)]
    contract: Vec<NativeContract>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct NativeContract {
    #[serde(rename = "type", default)]
    contract_type: String,
    #[serde(default)]
    parameter: NativeParameter,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct NativeParameter {
    #[serde(default)]
    value: NativeValue,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct NativeValue {
    owner_address: Option<String>,
    to_address: Option<String>,
    amount: Option<u128>,
    contract_address: Option<String>,
    data: Option<String>,
    call_value: Option<u128>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct NativeRet {
    #[serde(default)]
    fee: u64,
    #[serde(rename = "contractRet", default)]
    contract_ret: Option<String>,
}

impl NativeRow {
    /// `ret[0].fee` covers bandwidth and energy. Some indexers omit it.
    fn fee_sun(&self) -> u128 {
        match self.ret.first() {
            Some(entry) if entry.fee > 0 => u128::from(entry.fee),
            _ => u128::from(self.net_fee) + u128::from(self.energy_fee),
        }
    }

    fn outcome(&self) -> TxOutcome {
        match self.ret.first().and_then(|entry| entry.contract_ret.as_deref()) {
            None => TxOutcome::Unknown,
            Some(text) if ContractResult::classify(text).is_success() => TxOutcome::Success,
            Some(_) => TxOutcome::Failed,
        }
    }

    /// For a row read by ID, which has no time and lists no internal transfers.
    pub(crate) fn with_steps(self, block_timestamp: Option<i64>, steps: Vec<InternalRow>) -> Self {
        Self { block_timestamp, internal_transactions: steps, ..self }
    }

    pub(crate) fn sender(&self) -> Option<address::Body> {
        read_address(self.raw_data.contract.first()?.parameter.value.owner_address.as_deref())
    }

    fn token_transfer(&self, tokens: &TokenTable) -> Option<(Token, address::Body, u128)> {
        let contract = self.raw_data.contract.first()?;
        if Contract::parse(&contract.contract_type)? != Contract::TriggerSmartContract {
            return None;
        }
        let value = &contract.parameter.value;
        let token = tokens.at(&read_address(value.contract_address.as_deref())?)?;
        let mut call = [0u8; abi::TRANSFER_CALL_BYTES];
        // The VM ignores calldata past the two argument words.
        let digits = value.data.as_deref()?.get(..2 * call.len())?;
        hex::decode_to_slice(digits, &mut call).ok()?;
        let (recipient, amount) = abi::decode_transfer(&call).ok()?;
        (amount > 0).then_some((token, recipient, amount))
    }

    /// Carries the fee the TRC-20 stream's row lacks. The store merges the two by asset and txid.
    fn token_record(
        &self,
        address_id: i64,
        watched: &address::Body,
        tokens: &TokenTable,
    ) -> Option<TxRecordBuilder> {
        let (token, recipient, amount) = self.token_transfer(tokens)?;
        let sender = self.sender();
        let is_sender = sender.as_ref() == Some(watched);
        let outcome = self.outcome();
        let units = if outcome == TxOutcome::Failed { 0 } else { amount };
        let mut moved = Moved::default();
        moved.add(watched, sender, Some(recipient), units)?;
        let mut record = moved
            .record(AssetId::Token(token), address_id, &self.txid, watched)?
            .outcome(outcome)
            .read_from_call();
        // Only the sender pays the fee the row reports.
        if is_sender {
            record = record.fee(Amount::from_base_units(self.fee_sun()));
        }
        Some(record)
    }

    /// Nets all the TRX the transaction moved for `watched` into one record.
    ///
    /// The store keeps one row per address, asset, and txid, so every stream reports this
    /// transaction from here and none overwrites another with a partial amount. A token
    /// transfer's fee goes on its token record instead, and any other call that moved nothing is
    /// here for its fee.
    pub(crate) fn trx_record(
        &self,
        address_id: i64,
        watched: &address::Body,
        tokens: &TokenTable,
    ) -> Option<TxRecordBuilder> {
        let contract = self.raw_data.contract.first()?;
        let value = &contract.parameter.value;
        let sender = self.sender();
        let is_sender = sender.as_ref() == Some(watched);
        let outcome = self.outcome();
        let is_failed = outcome == TxOutcome::Failed;
        let carried = match Contract::parse(&contract.contract_type) {
            Some(Contract::Transfer) => {
                Some((value.to_address.as_deref(), value.amount.unwrap_or_default()))
            }
            Some(Contract::TriggerSmartContract) => value
                .call_value
                .filter(|sun| *sun > 0)
                .map(|sun| (value.contract_address.as_deref(), sun)),
            None => None,
        };
        let mut moved = Moved::default();
        if let Some((to, sun)) = carried {
            let sun = if is_failed { 0 } else { sun };
            moved.add(watched, sender, read_address(to), sun)?;
        }
        if !is_failed {
            let mut steps: Vec<_> =
                self.internal_transactions.iter().filter_map(InternalRow::transfer).collect();
            steps.sort_by_key(|step| Reverse(step.amount_sun));
            for InternalTransfer { from, to, amount_sun } in steps {
                moved.add(watched, from, to, amount_sun)?;
            }
        }
        let has_own_fee = is_sender && self.token_transfer(tokens).is_none();
        if has_own_fee && !moved.is_involved && self.fee_sun() > 0 {
            let called = read_address(value.contract_address.as_deref());
            moved.add(watched, Some(*watched), called, 0)?;
        }
        let mut record =
            moved.record(TRX, address_id, &self.txid, watched)?.outcome(outcome).whole();
        if has_own_fee {
            record = record.fee(Amount::from_base_units(self.fee_sun()));
        }
        Some(record)
    }
}

impl Row for NativeRow {
    fn txid(&self) -> &str {
        &self.txid
    }

    fn timestamp_millis(&self) -> Option<i64> {
        self.block_timestamp
    }
}

impl Recorded for NativeRow {
    fn height(&self) -> Option<u64> {
        self.block_number
    }

    fn records(
        &self,
        address_id: i64,
        watched: &address::Body,
        tokens: &TokenTable,
    ) -> Vec<TxRecordBuilder> {
        self.token_record(address_id, watched, tokens)
            .into_iter()
            .chain(self.trx_record(address_id, watched, tokens))
            .collect()
    }
}

#[derive(Debug, Default)]
struct Moved {
    received: u128,
    sent: u128,
    to_self: u128,
    sender: Option<address::Body>,
    recipient: Option<address::Body>,
    is_involved: bool,
}

impl Moved {
    fn add(
        &mut self,
        watched: &address::Body,
        from: Option<address::Body>,
        to: Option<address::Body>,
        amount: u128,
    ) -> Option<()> {
        let total = match (from.as_ref() == Some(watched), to.as_ref() == Some(watched)) {
            (true, true) => &mut self.to_self,
            (true, false) => {
                self.recipient = self.recipient.or(to);
                &mut self.sent
            }
            (false, true) => {
                self.sender = self.sender.or(from);
                &mut self.received
            }
            (false, false) => return Some(()),
        };
        *total = total.checked_add(amount)?;
        self.is_involved = true;
        Some(())
    }

    fn record(
        &self,
        asset: AssetId,
        address_id: i64,
        txid: &str,
        watched: &address::Body,
    ) -> Option<TxRecordBuilder> {
        if !self.is_involved {
            return None;
        }
        let (direction, amount, counterparty) =
            match (self.received.cmp(&self.sent), self.sender, self.recipient) {
                (Ordering::Greater, sender, _) | (Ordering::Equal, sender @ Some(_), None) => {
                    (TxDirection::Incoming, self.received - self.sent, sender)
                }
                (Ordering::Less, _, recipient) | (Ordering::Equal, None, recipient @ Some(_)) => {
                    (TxDirection::Outgoing, self.sent - self.received, recipient)
                }
                (Ordering::Equal, _, _) => (
                    TxDirection::SelfTransfer,
                    self.sent.checked_add(self.to_self)?,
                    Some(*watched),
                ),
            };
        let record = TxRecord::builder(
            asset,
            address_id,
            TxId::new(CHAIN, txid),
            direction,
            Amount::from_base_units(amount),
        );
        Some(match counterparty {
            Some(other) => record.counterparty(other.to_string()),
            None => record,
        })
    }
}

/// A native row lists its call's internal transfers in this shape, minus the txid and time.
#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct InternalRow {
    #[serde(default)]
    tx_id: String,
    from_address: Option<String>,
    to_address: Option<String>,
    #[serde(default)]
    data: InternalData,
    block_timestamp: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct InternalData {
    note: Option<String>,
    #[serde(default)]
    rejected: bool,
    #[serde(default)]
    call_value: CallValue,
}

/// Keyed by asset. `_` is TRX in sun, and every other key is a TRC-10 token.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
struct CallValue {
    #[serde(rename = "_", default)]
    trx_sun: Option<u128>,
}

struct InternalTransfer {
    from: Option<address::Body>,
    to: Option<address::Body>,
    amount_sun: u128,
}

impl InternalRow {
    fn transfer(&self) -> Option<InternalTransfer> {
        if self.data.rejected || !is_payment(self.data.note.as_deref()) {
            return None;
        }
        let amount_sun = self.data.call_value.trx_sun.filter(|sun| *sun > 0)?;
        let from = read_address(self.from_address.as_deref());
        let to = read_address(self.to_address.as_deref());
        Some(InternalTransfer { from, to, amount_sun })
    }

    pub(crate) fn pays(&self, watched: &address::Body) -> bool {
        self.transfer()
            .is_some_and(|transfer| [transfer.from, transfer.to].contains(&Some(*watched)))
    }
}

/// Other notes name staking and voting steps a contract took for itself.
///
/// java-tron writes the note hex encoded, though the indexer documents plain text.
fn is_payment(note: Option<&str>) -> bool {
    let Some(note) = note else {
        return true;
    };
    let decoded = hex::decode(note).ok().and_then(|bytes| String::from_utf8(bytes).ok());
    matches!(decoded.as_deref().unwrap_or(note), "call" | "create" | "suicide")
}

impl Row for InternalRow {
    fn txid(&self) -> &str {
        &self.tx_id
    }

    fn timestamp_millis(&self) -> Option<i64> {
        self.block_timestamp
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct TokenRow {
    #[serde(default)]
    transaction_id: String,
    #[serde(default)]
    token_info: TokenInfo,
    from: Option<String>,
    to: Option<String>,
    #[serde(rename = "type", default)]
    event_type: Option<String>,
    value: Option<String>,
    block_timestamp: Option<i64>,
}

/// The scale comes from the token table, never the row's `decimals`.
#[derive(Debug, Clone, Default, Deserialize)]
struct TokenInfo {
    address: Option<String>,
}

impl TokenRow {
    fn is_transfer(&self) -> bool {
        self.event_type.as_deref().unwrap_or("Transfer").eq_ignore_ascii_case("Transfer")
    }

    fn token(&self, tokens: &TokenTable) -> Option<Token> {
        tokens.at(&read_address(self.token_info.address.as_deref())?)
    }

    fn amount(&self) -> Option<u128> {
        self.value.as_deref()?.parse::<u128>().ok()
    }

    fn transfer(&self, tokens: &TokenTable) -> Option<TokenTransfer> {
        if !self.is_transfer() {
            return None;
        }
        let token = self.token(tokens)?;
        let Some(amount) = self.amount() else {
            tracing::warn!(
                target: TARGET,
                txid = %self.transaction_id,
                "skipped a token transfer whose value doesn't parse"
            );
            return None;
        };
        if amount == 0 {
            return None;
        }
        let from = read_address(self.from.as_deref());
        let to = read_address(self.to.as_deref());
        Some(TokenTransfer { token, from, to, amount })
    }
}

impl Row for TokenRow {
    fn txid(&self) -> &str {
        &self.transaction_id
    }

    fn timestamp_millis(&self) -> Option<i64> {
        self.block_timestamp
    }
}

#[derive(Debug)]
struct TokenTransfer {
    token: Token,
    from: Option<address::Body>,
    to: Option<address::Body>,
    amount: u128,
}

/// The TRC-20 transfers of one transaction. The store keeps one row per address, asset, and txid,
/// so each token's net into one record.
#[derive(Debug)]
pub(crate) struct TokenTx {
    txid: String,
    timestamp_millis: Option<i64>,
    rows: Vec<TokenRow>,
}

impl TokenTx {
    pub(crate) fn group(rows: Vec<TokenRow>) -> Vec<Self> {
        let mut txs: Vec<Self> = Vec::new();
        for row in rows {
            if let Some(tx) = txs.iter_mut().find(|tx| tx.txid == row.transaction_id) {
                tx.rows.push(row);
            } else {
                txs.push(Self {
                    txid: row.transaction_id.clone(),
                    timestamp_millis: row.block_timestamp,
                    rows: vec![row],
                });
            }
        }
        txs
    }
}

impl Row for TokenTx {
    fn txid(&self) -> &str {
        &self.txid
    }

    fn timestamp_millis(&self) -> Option<i64> {
        self.timestamp_millis
    }
}

impl Recorded for TokenTx {
    fn height(&self) -> Option<u64> {
        None
    }

    fn records(
        &self,
        address_id: i64,
        watched: &address::Body,
        tokens: &TokenTable,
    ) -> Vec<TxRecordBuilder> {
        let mut transfers: Vec<TokenTransfer> =
            self.rows.iter().filter_map(|row| row.transfer(tokens)).collect();
        // A token that takes a fee logs it as a smaller transfer, in no set order.
        transfers.sort_by_key(|transfer| (transfer.token, Reverse(transfer.amount)));
        let net = |transfers: &[TokenTransfer]| {
            let mut moved = Moved::default();
            for &TokenTransfer { from, to, amount, .. } in transfers {
                moved.add(watched, from, to, amount)?;
            }
            let asset = AssetId::Token(transfers.first()?.token);
            moved.record(asset, address_id, &self.txid, watched)
        };
        transfers.chunk_by(|one, next| one.token == next.token).filter_map(net).collect()
    }
}

fn read_address(value: Option<&str>) -> Option<address::Body> {
    address::Body::parse("history row", value?).ok()
}

#[cfg(test)]
mod tests {
    use jelly_core::{TokenId, TxDetection};

    use super::*;
    use crate::fixtures::body;
    use crate::test_util::{TRX_OWNER, TRX_OWNER_HEX, TRX_RECIPIENT, TRX_RECIPIENT_HEX, USDT};

    fn native(body: &str) -> NativeRow {
        serde_json::from_str(body).expect("a native row decodes")
    }

    fn token_tx(bodies: &[&str]) -> TokenTx {
        let decode = |body: &&str| serde_json::from_str(body).expect("a token row decodes");
        let rows: Vec<TokenRow> = bodies.iter().map(decode).collect();
        TokenTx::group(rows).into_iter().next().expect("a transaction")
    }

    fn token(body: &str) -> TokenTx {
        token_tx(&[body])
    }

    fn placed(
        row: &impl Recorded,
        address_id: i64,
        watched: &str,
        tip_height: u64,
    ) -> Option<TxRecord> {
        let records = row.records(address_id, &body(watched), &TokenTable::new(&[]));
        let record = records.into_iter().next()?;
        Some(place(record, row.height(), row.timestamp_millis(), tip_height))
    }

    fn token_call(selector: &str, trailing: &str, contract_ret: &str) -> NativeRow {
        token_call_of(
            selector,
            "00000000000000000000000000000000000000000000000000000000004c4b40",
            trailing,
            contract_ret,
        )
    }

    fn token_call_of(
        selector: &str,
        amount_word: &str,
        trailing: &str,
        contract_ret: &str,
    ) -> NativeRow {
        let peer_word = "000000000000000000000000df0c86c531205eb7a4e27d9589ba7188dfb32f08";
        native(&format!(
            r#"{{"txID":"jj","blockNumber":100,"block_timestamp":1786585806000,
                "ret":[{{"contractRet":"{contract_ret}","fee":13026600}}],
                "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{"value":{{
                  "data":"{selector}{peer_word}{amount_word}{trailing}",
                  "owner_address":"{TRX_OWNER_HEX}",
                  "contract_address":"41a614f803b6fd780986a42c78ec9c7f77e6ded13c"}}}}}}]}}}}"#
        ))
    }

    fn transfer_row(amount: u128, contract_ret: &str, fee: u64) -> NativeRow {
        native(&format!(
            r#"{{"txID":"aa","blockNumber":100,"block_timestamp":1786585806000,
                "ret":[{{"contractRet":"{contract_ret}","fee":{fee}}}],
                "raw_data":{{"contract":[{{"type":"TransferContract","parameter":{{"value":{{
                  "amount":{amount},"owner_address":"{TRX_OWNER_HEX}","to_address":"{TRX_RECIPIENT_HEX}"}}}}}}]}}}}"#
        ))
    }

    #[test]
    fn a_native_transfer_classifies_direction_amount_and_fee() {
        let row = transfer_row(7, "SUCCESS", 0);
        let sent = placed(&row, 4, TRX_OWNER, 100).expect("a record");
        assert_eq!(sent.direction, TxDirection::Outgoing);
        assert_eq!(sent.outcome, TxOutcome::Success);
        assert_eq!(sent.amount, Amount::from_base_units(7));
        assert_eq!(sent.counterparty.as_deref(), Some(TRX_RECIPIENT));
        assert_eq!(sent.fee, Some(Amount::ZERO), "the sender pays, and this one paid nothing");
        assert_eq!(sent.height, Some(100));
        assert_eq!(sent.timestamp, Some(1_786_585_806), "milliseconds become seconds");
        assert_eq!(sent.confirmations, 1);
        assert_eq!(sent.detection, TxDetection::Full);

        let received = placed(&row, 9, TRX_RECIPIENT, 100).expect("a record");
        assert_eq!(received.direction, TxDirection::Incoming);
        assert_eq!(received.fee, None, "a recipient never paid the fee");
        assert_eq!(received.counterparty.as_deref(), Some(TRX_OWNER));
    }

    #[test]
    fn the_split_fee_fallback_adds_up_past_a_u64() {
        let row = native(&format!(
            r#"{{"txID":"aa","net_fee":{},"energy_fee":1,"ret":[{{"contractRet":"SUCCESS"}}]}}"#,
            u64::MAX
        ));
        assert_eq!(row.fee_sun(), u128::from(u64::MAX) + 1);
    }

    #[test]
    fn a_failed_transaction_moves_nothing_and_still_costs_its_fee() {
        let row = transfer_row(500, "OUT_OF_ENERGY", 345_000);
        let record = placed(&row, 4, TRX_OWNER, 100).expect("a record");
        assert_eq!(record.outcome, TxOutcome::Failed);
        assert_eq!(record.amount, Amount::ZERO);
        assert_eq!(record.fee, Some(Amount::from_base_units(345_000)));
    }

    #[test]
    fn a_row_that_is_not_a_transfer_or_not_ours_is_not_a_record() {
        let staking = native(&format!(
            r#"{{"txID":"bb","raw_data":{{"contract":[{{"type":"FreezeBalanceV2Contract",
                "parameter":{{"value":{{"owner_address":"{TRX_OWNER_HEX}"}}}}}}]}}}}"#
        ));
        assert!(placed(&staking, 4, TRX_OWNER, 1).is_none());

        let elsewhere = transfer_row(7, "SUCCESS", 0);
        assert!(
            placed(&elsewhere, 4, USDT, 1).is_none(),
            "a transfer between two other addresses is not this address's history"
        );

        let empty = native(r#"{"txID":"cc","raw_data":{"contract":[]}}"#);
        assert!(placed(&empty, 4, TRX_OWNER, 1).is_none());
    }

    #[test]
    fn a_row_that_has_not_executed_yet_is_unknown_rather_than_failed() {
        let unmined = native(&format!(
            r#"{{"txID":"dd","block_timestamp":1786585806000,
                "raw_data":{{"contract":[{{"type":"TransferContract","parameter":{{"value":{{
                  "amount":9,"owner_address":"{TRX_OWNER_HEX}","to_address":"{TRX_RECIPIENT_HEX}"}}}}}}]}}}}"#
        ));
        let record = placed(&unmined, 4, TRX_OWNER, 100).expect("a record");
        assert_eq!(record.outcome, TxOutcome::Unknown);
        assert_eq!(record.amount, Amount::from_base_units(9), "unknown is not failed");
        assert_eq!(record.height, None);
        assert_eq!(record.confirmations, 0);
        assert_eq!(record.timestamp, Some(1_786_585_806));
    }

    #[test]
    fn a_token_send_on_the_native_stream_carries_the_trx_it_burned() {
        let sent =
            placed(&token_call("a9059cbb", "", "SUCCESS"), 4, TRX_OWNER, 100).expect("a record");
        assert_eq!(sent.asset, AssetId::Token(TokenId::UsdtTrc20.into()));
        assert_eq!(sent.direction, TxDirection::Outgoing);
        assert_eq!(sent.amount, Amount::from_base_units(5_000_000));
        assert_eq!(sent.counterparty.as_deref(), Some(TRX_RECIPIENT));
        assert_eq!(sent.fee, Some(Amount::from_base_units(13_026_600)));
        assert_eq!(sent.height, Some(100));
        assert!(sent.is_from_call, "a token with a fee can log another amount");

        let longer =
            placed(&token_call("a9059cbb", "ff", "SUCCESS"), 4, TRX_OWNER, 100).expect("a record");
        assert_eq!(longer.amount, Amount::from_base_units(5_000_000), "trailing bytes are ignored");

        let reverted =
            placed(&token_call("a9059cbb", "", "REVERT"), 4, TRX_OWNER, 100).expect("a record");
        assert_eq!(reverted.outcome, TxOutcome::Failed);
        assert_eq!(reverted.amount, Amount::ZERO, "a reverted send moved nothing");
        assert_eq!(reverted.fee, Some(Amount::from_base_units(13_026_600)));

        let received = placed(&token_call("a9059cbb", "", "SUCCESS"), 9, TRX_RECIPIENT, 100)
            .expect("a record");
        assert_eq!(received.fee, None, "a recipient never paid the fee");

        let approval =
            placed(&token_call("095ea7b3", "", "SUCCESS"), 4, TRX_OWNER, 100).expect("a record");
        assert_eq!((approval.asset, approval.amount), (TRX, Amount::ZERO), "not a transfer");
    }

    #[test]
    fn a_token_transfer_uses_the_compiled_scale_and_only_the_tokens_this_wallet_carries() {
        let row = token(&format!(
            r#"{{"transaction_id":"ee","token_info":{{"address":"{USDT}","decimals":2}},
                "from":"{TRX_OWNER}","to":"{TRX_RECIPIENT}","type":"Transfer","value":"125000000",
                "block_timestamp":1786585806000}}"#
        ));
        let record = placed(&row, 4, TRX_OWNER, 100).expect("a record");
        assert_eq!(record.asset, AssetId::Token(TokenId::UsdtTrc20.into()));
        assert_eq!(record.amount, Amount::from_base_units(125_000_000));
        assert_eq!(record.fee, None, "the TRX burned is on the native record");

        let airdrop = token(&format!(
            r#"{{"transaction_id":"ff","token_info":{{"address":"{TRX_RECIPIENT}"}},
                "from":"{TRX_OWNER}","to":"{TRX_RECIPIENT}","type":"Transfer","value":"1"}}"#
        ));
        assert!(
            placed(&airdrop, 4, TRX_OWNER, 1).is_none(),
            "an airdropped token never reaches the interface"
        );
    }

    #[test]
    fn a_token_row_that_is_not_a_transfer_or_whose_value_does_not_parse_is_dropped() {
        let approval = token(&format!(
            r#"{{"transaction_id":"gg","token_info":{{"address":"{USDT}"}},
                "from":"{TRX_OWNER}","to":"{TRX_RECIPIENT}","type":"Approval","value":"1"}}"#
        ));
        assert!(placed(&approval, 4, TRX_OWNER, 1).is_none());

        let exponent = token(&usdt_row("hh", TRX_OWNER, TRX_RECIPIENT, "1.5e9"));
        assert!(
            placed(&exponent, 4, TRX_OWNER, 1).is_none(),
            "a value that does not parse is never coerced to zero"
        );
    }

    #[test]
    fn a_token_transfer_of_nothing_is_recorded_only_as_the_fee_its_signer_paid() {
        for (from, to) in [(TRX_OWNER, TRX_RECIPIENT), (TRX_RECIPIENT, TRX_OWNER)] {
            let row = token(&usdt_row("mm", from, to, "0"));
            let records = row.records(4, &body(TRX_OWNER), &TokenTable::new(&[]));
            assert!(records.is_empty(), "{from} to {to}");
        }

        let zero = "0000000000000000000000000000000000000000000000000000000000000000";
        let call = token_call_of("a9059cbb", zero, "", "SUCCESS");
        assert!(call.records(4, &body(TRX_RECIPIENT), &TokenTable::new(&[])).is_empty());
        let burned = placed(&call, 4, TRX_OWNER, 100).expect("a record");
        assert_eq!((burned.asset, burned.amount), (TRX, Amount::ZERO));
        assert_eq!(burned.direction, TxDirection::Outgoing);
        assert_eq!(burned.counterparty.as_deref(), Some(USDT), "not the address it names");
        assert_eq!(burned.fee, Some(Amount::from_base_units(13_026_600)));
    }

    /// Mainnet transactions, but for the ordinary call.
    #[test]
    fn bug_a_call_that_moves_nothing_for_its_sender_still_shows_the_trx_it_burned() {
        let caller = body("411b056dbe2aac5060aa09e5b46e6c4d2c92812fe7").to_string();
        let row = |contract_type: &str, ret: &str, value: &str| {
            native(&format!(
                r#"{{"txID":"4e","blockNumber":100,"block_timestamp":1767895125000,"ret":[{ret}],
                    "raw_data":{{"contract":[{{"type":"{contract_type}",
                      "parameter":{{"value":{value}}}}}]}}}}"#
            ))
        };
        let call = |data: &str| {
            format!(
                r#"{{"owner_address":"411b056dbe2aac5060aa09e5b46e6c4d2c92812fe7",
                    "contract_address":"41a614f803b6fd780986a42c78ec9c7f77e6ded13c",
                    "data":"{data}"}}"#
            )
        };
        let transfer_from = call(
            "23b872dd\
             0000000000000000000000000b6d87c6686a38583731de249e18c01f98efc64e\
             000000000000000000000000657c889b4b421552084bf877efaf24f665576c33\
             0000000000000000000000000000000000000000000000000000000001e283d1",
        );
        let ordinary =
            call("70a08231000000000000000000000000f9c059e0e88dd08915f5543587a987fe96992f9e");
        for (value, ret, fee, outcome) in [
            (
                &transfer_from,
                r#"{"contractRet":"SUCCESS","fee":13028500}"#,
                13_028_500,
                TxOutcome::Success,
            ),
            (&ordinary, r#"{"fee":10000}"#, 10_000, TxOutcome::Unknown),
            (&ordinary, r#"{"contractRet":"REVERT","fee":10000}"#, 10_000, TxOutcome::Failed),
        ] {
            let burned = row("TriggerSmartContract", ret, value);
            let record = placed(&burned, 4, &caller, 100).expect("a record");
            assert_eq!((record.asset, record.direction), (TRX, TxDirection::Outgoing));
            assert_eq!((record.amount, record.outcome), (Amount::ZERO, outcome));
            assert_eq!(record.fee, Some(Amount::from_base_units(fee)));
            assert_eq!(record.counterparty.as_deref(), Some(USDT));
            assert!(placed(&burned, 4, TRX_OWNER, 100).is_none(), "someone else's call");
        }

        let free = row("TriggerSmartContract", r#"{"contractRet":"SUCCESS","fee":0}"#, &ordinary);
        assert!(placed(&free, 4, &caller, 100).is_none(), "nothing moved and nothing burned");

        let permissions = row(
            "AccountPermissionUpdateContract",
            r#"{"contractRet":"SUCCESS","fee":100000000}"#,
            r#"{"owner_address":"411b056dbe2aac5060aa09e5b46e6c4d2c92812fe7"}"#,
        );
        let record = placed(&permissions, 4, &caller, 100).expect("a record");
        assert_eq!(record.direction, TxDirection::SelfTransfer, "it pays nobody");
        assert_eq!(record.fee, Some(Amount::from_base_units(100_000_000)));

        let trc10 = row(
            "TransferAssetContract",
            r#"{"fee":0}"#,
            r#"{"asset_name":"1005121","owner_address":"41592edc11a346e4ba2986532235338c62870b08e5",
                "to_address":"411b056dbe2aac5060aa09e5b46e6c4d2c92812fe7","amount":1000}"#,
        );
        assert!(placed(&trc10, 4, &caller, 100).is_none(), "a token no wallet asked for");
    }

    #[test]
    fn bug_the_counterparty_of_several_payments_is_the_one_that_moved_the_most() {
        let paid = |from: &str, sun: u64| {
            format!(
                r#"{{"from_address":"{from}","to_address":"{TRX_OWNER_HEX}",
                    "data":{{"note":"call","rejected":false,"call_value":{{"_":{sun}}}}}}}"#
            )
        };
        let small = paid("416804040d601e099c588b5e7392e92c56a54609c9", 1_000_000);
        let large = paid("4125883a7c842f157d3a4cbea1976c92591d674d16", 1_000_000_000);
        for steps in [[&small, &large], [&large, &small]] {
            let row = native(&format!(
                r#"{{"txID":"oo","ret":[{{"contractRet":"SUCCESS"}}],
                    "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{
                      "value":{{"owner_address":"{TRX_RECIPIENT_HEX}"}}}}}}]}},
                    "internal_transactions":[{},{}]}}"#,
                steps[0], steps[1]
            ));
            let record = placed(&row, 4, TRX_OWNER, 1).expect("a record");
            assert_eq!(record.direction, TxDirection::Incoming);
            assert_eq!(record.amount.base_units(), 1_001_000_000);
            assert_eq!(
                record.counterparty,
                Some(body("4125883a7c842f157d3a4cbea1976c92591d674d16").to_string())
            );
        }
    }

    #[test]
    fn a_transfer_to_the_watched_address_itself_is_a_self_transfer() {
        let row = token(&usdt_row("ii", TRX_OWNER, TRX_OWNER, "5"));
        let record = placed(&row, 4, TRX_OWNER, 1).expect("a record");
        assert_eq!(record.direction, TxDirection::SelfTransfer);
    }

    fn usdt_row(txid: &str, from: &str, to: &str, value: &str) -> String {
        format!(
            r#"{{"transaction_id":"{txid}","token_info":{{"address":"{USDT}"}},"from":"{from}",
                "to":"{to}","type":"Transfer","value":"{value}"}}"#
        )
    }

    #[test]
    fn the_transfers_of_one_transaction_net_into_one_record_in_any_order() {
        const COLLECTOR: &str = "TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp";
        let paid = usdt_row("nn", TRX_OWNER, TRX_RECIPIENT, "97");
        let fee = usdt_row("nn", TRX_OWNER, COLLECTOR, "3");
        for rows in [[&*paid, &*fee], [&*fee, &*paid]] {
            let tx = token_tx(&rows);
            let records = tx.records(4, &body(TRX_OWNER), &TokenTable::new(&[]));
            assert_eq!(records.len(), 1, "the store would keep only the last of more");
            let sent = placed(&tx, 4, TRX_OWNER, 1).expect("a record");
            assert_eq!((sent.direction, sent.amount.base_units()), (TxDirection::Outgoing, 100));
            assert_eq!(sent.counterparty.as_deref(), Some(TRX_RECIPIENT));
            let received = placed(&tx, 9, TRX_RECIPIENT, 1).expect("a record");
            assert_eq!(received.amount.base_units(), 97);
        }

        let change = usdt_row("nn", TRX_RECIPIENT, TRX_OWNER, "40");
        let swapped = placed(&token_tx(&[&paid, &change]), 4, TRX_OWNER, 1).expect("a record");
        assert_eq!((swapped.direction, swapped.amount.base_units()), (TxDirection::Outgoing, 57));

        let widest = usdt_row("nn", TRX_OWNER, TRX_RECIPIENT, &u128::MAX.to_string());
        assert!(placed(&token_tx(&[&paid, &widest]), 4, TRX_OWNER, 1).is_none());
    }

    #[test]
    fn a_transfer_listed_between_two_approvals_is_the_only_payment() {
        let transfer = usdt_row("cc", TRX_OWNER, TRX_RECIPIENT, "97435484671");
        let approval = |value: &str| {
            usdt_row("cc", TRX_OWNER, TRX_RECIPIENT, value).replace("Transfer", "Approval")
        };
        let tx = token_tx(&[&approval("0"), &transfer, &approval("97435484671")]);
        let record = placed(&tx, 4, TRX_OWNER, 1).expect("a record");
        assert_eq!(record.direction, TxDirection::Outgoing);
        assert_eq!(record.amount.base_units(), 97_435_484_671);
    }

    #[test]
    fn an_empty_page_still_carries_its_fingerprint_and_an_odd_row_hides_no_other() {
        let page: Page =
            serde_json::from_str(r#"{"data":[],"meta":{"fingerprint":"Fp1"}}"#).expect("a page");
        assert_eq!(page.fingerprint(), Some("Fp1"));
        assert!(page.data.is_empty());

        let odd: Page =
            serde_json::from_str(r#"{"data":[7,{"transaction_id":"aa"}]}"#).expect("a page");
        assert_eq!(odd.fingerprint(), None);
        assert_eq!(odd.rows::<TokenRow>().len(), 1);
        serde_json::from_str::<Page>("{}").expect_err("an answer without rows");
    }

    fn step(note: &str, is_rejected: bool, call_value: &str) -> InternalRow {
        serde_json::from_str(&format!(
            r#"{{"internal_tx_id":"kk","tx_id":"ll","block_timestamp":1786585806000,
                "from_address":"{TRX_RECIPIENT_HEX}","to_address":"{TRX_OWNER_HEX}",
                "data":{{"note":"{note}","rejected":{is_rejected},"call_value":{call_value}}}}}"#
        ))
        .expect("an internal row decodes")
    }

    #[test]
    fn only_trx_a_call_actually_paid_makes_an_internal_row_worth_reading() {
        assert!(step("call", false, r#"{"_":5}"#).pays(&body(TRX_OWNER)));
        assert!(
            step("call", false, r#"{"_":5}"#).pays(&body(TRX_RECIPIENT)),
            "the paying side counts too"
        );
        assert!(!step("call", false, r#"{"_":5}"#).pays(&body(USDT)), "a transfer between others");
        assert!(step("63616c6c", false, r#"{"_":5}"#).pays(&body(TRX_OWNER)), "a hex encoded note");
        assert!(step("suicide", false, r#"{"_":5}"#).pays(&body(TRX_OWNER)));
        assert!(
            !step("call", true, r#"{"_":5}"#).pays(&body(TRX_OWNER)),
            "a rejected step moved nothing"
        );
        assert!(!step("call", false, r#"{"_":0}"#).pays(&body(TRX_OWNER)));
        assert!(!step("call", false, r#"{"1002000":5}"#).pays(&body(TRX_OWNER)), "a TRC-10 token");
        assert!(
            !step("delegateResourceOfEnergy", false, r#"{"_":5}"#).pays(&body(TRX_OWNER)),
            "a delegation lends resources and pays no one"
        );
        for rejected in [false, true] {
            let row: InternalRow = serde_json::from_str(&format!(
                r#"{{"tx_id":"ll","from_address":"{TRX_RECIPIENT_HEX}",
                    "to_address":"{TRX_OWNER_HEX}",
                    "data":{{"note":"suicide","rejected":{rejected}}}}}"#
            ))
            .expect("TronGrid leaves out the value of a step that moved nothing");
            assert!(!row.pays(&body(TRX_OWNER)), "rejected: {rejected}");
        }
        let row = step("call", false, r#"{"_":5}"#);
        assert_eq!((row.txid(), row.timestamp_millis()), ("ll", Some(1_786_585_806_000)));
    }
}
