use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use alloy::primitives::{Address, B256};
use jelly_core::{
    Amount, AssetId, TxCall, TxDetection, TxDirection, TxId, TxOutcome, TxRecord, TxSource,
};

use crate::abi;
use crate::history::{InternalRow, NativeRow, TokenRow};
use crate::ledger::Tracked;
use crate::rpc::{Execution, LogEntry, Receipt};
use crate::sync::TARGET;
use crate::token::TokenTable;
use crate::units;
use crate::watched::Watched;

pub(crate) fn of_receipt(
    tracked: &Tracked,
    address_id: i64,
    receipt: &Receipt,
    tip: u64,
) -> TxRecord {
    let is_payment =
        matches!(tracked.intent().asset, AssetId::Token(_)) && tracked.payload.calldata().is_none();
    let outcome = match receipt.execution() {
        // Some tokens, such as BAT, answer a transfer they refuse with `false` instead of a revert.
        Execution::Succeeded
            if is_payment && !receipt.can_have_paid_tokens(tracked.intent().from) =>
        {
            TxOutcome::Failed
        }
        Execution::Succeeded => TxOutcome::Success,
        Execution::Reverted => TxOutcome::Failed,
        Execution::Unknown => TxOutcome::Unknown,
    };
    let moved = if outcome == TxOutcome::Failed { Amount::ZERO } else { tracked.intent().amount };
    let mut record = TxRecord::builder(
        tracked.intent().asset,
        address_id,
        TxId::new(tracked.intent().asset.chain(), receipt.transaction_hash.to_string()),
        sent_direction(tracked),
        moved,
    )
    .counterparty(tracked.intent().to.to_string())
    .call(tracked.payload.calldata().and_then(|calldata| abi::permission_call(&calldata)))
    .outcome(outcome);
    if let Some(fee) = receipt.fee_wei() {
        record = record.fee(Amount::from_base_units(fee));
    }
    if let Some(landing) = receipt.landing() {
        record = record.confirmed_at(landing.height, None, tip);
    }
    if matches!(tracked.intent().asset, AssetId::Token(_)) {
        record = record.source(TxSource::Call);
    }
    record.build()
}

/// The other half of a payment between the wallet's own addresses. A network that lists no
/// native transfers would otherwise show the recipient's only as a balance change.
pub(crate) fn of_own_income(
    tracked: &Tracked,
    address_id: i64,
    receipt: &Receipt,
    unix_secs: Option<i64>,
    tip: u64,
) -> TxRecord {
    let mut record = TxRecord::builder(
        tracked.intent().asset,
        address_id,
        TxId::new(tracked.intent().asset.chain(), receipt.transaction_hash.to_string()),
        TxDirection::Incoming,
        tracked.intent().amount,
    )
    .counterparty(tracked.intent().from.to_string());
    if let Some(landing) = receipt.landing() {
        record = record.confirmed_at(landing.height, unix_secs, tip);
    }
    record.build()
}

/// For a send whose submission never got to record it.
pub(crate) fn of_sent(tracked: &Tracked, address_id: i64, txid: B256) -> TxRecord {
    TxRecord::builder(
        tracked.intent().asset,
        address_id,
        TxId::new(tracked.intent().asset.chain(), txid.to_string()),
        sent_direction(tracked),
        tracked.intent().amount,
    )
    .counterparty(tracked.intent().to.to_string())
    .outcome(TxOutcome::Unknown)
    .source(TxSource::Broadcast)
    .build()
}

/// The zero fee is written out, because a stored row keeps its old fee when a record
/// names none.
pub(crate) fn of_replaced(tracked: &Tracked, address_id: i64, txid: B256) -> TxRecord {
    TxRecord::builder(
        tracked.intent().asset,
        address_id,
        TxId::new(tracked.intent().asset.chain(), txid.to_string()),
        sent_direction(tracked),
        Amount::ZERO,
    )
    .counterparty(tracked.intent().to.to_string())
    .outcome(TxOutcome::Replaced)
    .fee(Amount::ZERO)
    .build()
}

fn sent_direction(tracked: &Tracked) -> TxDirection {
    if tracked.intent().to == tracked.intent().from {
        TxDirection::SelfTransfer
    } else {
        TxDirection::Outgoing
    }
}

/// The unknown outcome marks it as a placeholder, which the store drops once a transaction
/// names it.
pub(crate) fn of_balance_delta(
    entry: &Watched,
    asset: AssetId,
    previous: u128,
    current: u128,
    tip: u64,
    seen_unix_secs: Option<i64>,
) -> TxRecord {
    let direction = if current > previous { TxDirection::Incoming } else { TxDirection::Outgoing };
    let delta = current.abs_diff(previous);
    TxRecord::builder(
        asset,
        entry.address_id,
        placeholder_txid(asset, entry.owner, tip),
        direction,
        Amount::from_base_units(delta),
    )
    .detection(TxDetection::BalanceDelta)
    .outcome(TxOutcome::Unknown)
    .confirmed_at(tip, seen_unix_secs, tip)
    .build()
}

pub(crate) fn placeholder_txid(asset: AssetId, owner: Address, tip: u64) -> TxId {
    TxId::new(asset.chain(), format!("delta:{owner}:{tip}"))
}

/// The other side of the largest transfer one way. A token that takes a fee logs it as a smaller
/// transfer, in no set order.
#[derive(Debug, Clone, Copy)]
struct Party {
    address: Address,
    value: u128,
}

impl Party {
    fn keep_larger(known: &mut Option<Self>, address: Address, value: u128) {
        if known.is_none_or(|known| value > known.value) {
            *known = Some(Self { address, value });
        }
    }
}

/// The store keeps one row per address, asset and txid, so every transfer in a
/// transaction sums into one record.
#[derive(Debug)]
struct Moved {
    owner: Address,
    received: u128,
    sent: u128,
    to_self: u128,
    sender: Option<Party>,
    recipient: Option<Party>,
    confirmed: Option<(u64, Option<i64>)>,
    fee: Option<u128>,
    is_too_wide: bool,
    is_creation: bool,
    is_failed: bool,
    call: Option<TxCall>,
}

type Moves = BTreeMap<(i64, AssetId, B256), Moved>;

impl Moved {
    const fn new(owner: Address) -> Self {
        Self {
            owner,
            received: 0,
            sent: 0,
            to_self: 0,
            sender: None,
            recipient: None,
            confirmed: None,
            fee: None,
            is_too_wide: false,
            is_creation: false,
            is_failed: false,
            call: None,
        }
    }

    /// The transfer must name the owner on at least one side.
    fn add(&mut self, from: Address, to: Option<Address>, value: u128) {
        let total = if from != self.owner {
            Party::keep_larger(&mut self.sender, from, value);
            &mut self.received
        } else if to == Some(self.owner) {
            &mut self.to_self
        } else {
            match to {
                Some(recipient) => Party::keep_larger(&mut self.recipient, recipient, value),
                None => self.is_creation = true,
            }
            &mut self.sent
        };
        match total.checked_add(value) {
            Some(sum) => *total = sum,
            None => self.is_too_wide = true,
        }
    }

    const fn mint(&mut self, value: u128) {
        match self.received.checked_add(value) {
            Some(sum) => self.received = sum,
            None => self.is_too_wide = true,
        }
    }

    fn record(
        &self,
        (address_id, asset, txid): (i64, AssetId, B256),
        tip: u64,
    ) -> Option<TxRecord> {
        if self.is_too_wide {
            return None;
        }
        let [sender, recipient] =
            [self.sender, self.recipient].map(|party| party.map(|party| party.address));
        let (direction, amount, counterparty) =
            match (self.received.cmp(&self.sent), sender, recipient) {
                (Ordering::Greater, sender, _) => {
                    (TxDirection::Incoming, self.received - self.sent, sender)
                }
                (Ordering::Less, _, recipient) | (Ordering::Equal, None, recipient @ Some(_)) => {
                    (TxDirection::Outgoing, self.sent - self.received, recipient)
                }
                (Ordering::Equal, _, None) if self.is_creation => (TxDirection::Outgoing, 0, None),
                (Ordering::Equal, _, _) => (
                    TxDirection::SelfTransfer,
                    self.sent.checked_add(self.to_self)?,
                    Some(self.owner),
                ),
            };
        let mut record = TxRecord::builder(
            asset,
            address_id,
            TxId::new(asset.chain(), txid.to_string()),
            direction,
            Amount::from_base_units(amount),
        )
        .call(self.call);
        if self.is_failed {
            record = record.outcome(TxOutcome::Failed);
        }
        if let Some(party) = counterparty {
            record = record.counterparty(party.to_string());
        }
        if let Some((height, timestamp)) = self.confirmed {
            record = record.confirmed_at(height, timestamp, tip);
        }
        if let Some(fee) = self.fee {
            record = record.fee(Amount::from_base_units(fee));
        }
        Some(record.build())
    }
}

fn of_moves(moves: Moves, tip: u64) -> Vec<TxRecord> {
    let mut records = Vec::with_capacity(moves.len());
    for (identity, moved) in moves {
        if let Some(record) = moved.record(identity, tip) {
            records.push(record);
        } else {
            tracing::warn!(
                target: TARGET,
                txid = %identity.2,
                "the transfers of one transaction sum past 128 bits and were dropped"
            );
        }
    }
    records
}

/// Drops zero transfers. Anyone can make a contract log one from any address, which is
/// how a lookalike address gets into a history.
pub(crate) fn of_logs(
    tokens: &TokenTable,
    native: Option<AssetId>,
    owners: &[Watched],
    logs: &[LogEntry],
    tip: u64,
) -> Vec<TxRecord> {
    let mut seen: HashSet<(B256, u64)> = HashSet::new();
    let mut moves = Moves::new();
    for log in logs {
        if log.removed {
            continue;
        }
        let asset = match native {
            Some(coin) if log.address == abi::BOR_NATIVE_TOKEN => coin,
            Some(_) | None => match tokens.at(log.address) {
                Some(token) => token.asset(),
                None => continue,
            },
        };
        let Some(position) = log.position() else {
            tracing::warn!(
                target: TARGET,
                block = ?log.block_number,
                "a transfer log has no transaction hash or log index and was dropped"
            );
            continue;
        };
        if !seen.insert(position) {
            continue;
        }
        let decoded = match asset {
            AssetId::Native(_) => abi::decode_native_transfer(&log.topics, log.data.as_ref()),
            AssetId::Token(_) => {
                abi::decode_transfer(&log.topics, log.data.as_ref()).or_else(|| {
                    let contract = tokens.weth9().filter(|contract| *contract == log.address)?;
                    abi::decode_weth9(contract, &log.topics, log.data.as_ref())
                })
            }
        };
        let Some(transfer) = decoded else { continue };
        let Ok(value) = units::to_u128("transfer value", transfer.value) else {
            tracing::warn!(
                target: TARGET,
                block = ?log.block_number,
                "a transfer value does not fit in 128 bits and was dropped"
            );
            continue;
        };
        if value == 0 {
            continue;
        }
        let timestamp = log.block_timestamp.and_then(|seconds| i64::try_from(seconds).ok());
        for entry in owners {
            if transfer.from != entry.owner && transfer.to != entry.owner {
                continue;
            }
            let moved = moves
                .entry((entry.address_id, asset, position.0))
                .or_insert_with(|| Moved::new(entry.owner));
            moved.add(transfer.from, Some(transfer.to), value);
            if let Some(height) = log.block_number {
                moved.confirmed = Some((height, timestamp));
            }
        }
    }
    of_moves(moves, tip)
}

/// What a history service leaves out of its rows on the OP Stack.
#[derive(Debug, Default)]
pub(crate) struct NodeFacts {
    /// With the L1 data fee, which the gas of a row doesn't cover.
    pub(crate) fee_wei: HashMap<B256, u128>,
    /// A deposit made directly at the bridge's portal names its own sender on both layers.
    pub(crate) mint_wei: HashMap<B256, u128>,
}

/// Drops what a stranger sent that moved nothing, for the reason [`of_logs`] does.
///
/// A transaction's own row and its internal calls share its hash, so they sum into one
/// record.
pub(crate) fn of_native(
    asset: AssetId,
    entry: &Watched,
    rows: &[NativeRow],
    internal: &[InternalRow],
    facts: &NodeFacts,
    tip: u64,
) -> Vec<TxRecord> {
    let mut moves = Moves::new();
    let mut reverted: HashSet<B256> = HashSet::new();
    for row in rows {
        let is_from_me = row.from == entry.owner;
        if !is_from_me && row.to != Some(entry.owner) {
            continue;
        }
        let value = if row.is_failed { 0 } else { row.value };
        if row.is_failed {
            reverted.insert(row.hash);
        }
        if !is_from_me && value == 0 {
            continue;
        }
        let moved = moves
            .entry((entry.address_id, asset, row.hash))
            .or_insert_with(|| Moved::new(entry.owner));
        moved.add(row.from, row.to, value);
        moved.confirmed = Some((row.block_number, Some(row.timestamp)));
        moved.is_failed |= row.is_failed;
        if is_from_me {
            moved.call = row.call;
        }
        if is_from_me && moved.fee.is_none() {
            moved.fee = sender_fee(facts, row.hash, row.gas_price, row.gas_used);
            moved.mint(facts.mint_wei.get(&row.hash).copied().unwrap_or(0));
        }
    }
    for row in internal {
        let is_mine = row.from == entry.owner || row.to == Some(entry.owner);
        if !is_mine || !row.moves_coin() || reverted.contains(&row.hash) {
            continue;
        }
        let moved = moves
            .entry((entry.address_id, asset, row.hash))
            .or_insert_with(|| Moved::new(entry.owner));
        moved.add(row.from, row.to, row.value);
        moved.confirmed.get_or_insert((row.block_number, Some(row.timestamp)));
    }
    of_moves(moves, tip)
}

/// No history service lists a wrap or an unwrap as a token transfer. WETH9 moves the tokens against
/// the coin it takes or pays.
pub(crate) fn weth9_rows(
    tokens: &TokenTable,
    entry: &Watched,
    native: &[NativeRow],
    internal: &[InternalRow],
) -> Vec<TokenRow> {
    let Some(contract) = tokens.weth9() else { return Vec::new() };
    let reverted: HashSet<B256> =
        native.iter().filter(|row| row.is_failed).map(|row| row.hash).collect();
    let sent = native.iter().filter_map(|row| {
        Some(TokenRow {
            block_number: row.block_number,
            timestamp: row.timestamp,
            hash: row.hash,
            from: row.to?,
            to: row.from,
            contract_address: contract,
            value: row.value,
            gas_used: row.gas_used,
            gas_price: row.gas_price,
        })
    });
    let called = internal.iter().filter(|row| row.moves_coin()).filter_map(|row| {
        Some(TokenRow {
            block_number: row.block_number,
            timestamp: row.timestamp,
            hash: row.hash,
            from: row.to?,
            to: row.from,
            contract_address: contract,
            value: row.value,
            gas_used: None,
            gas_price: None,
        })
    });
    let parties = [(entry.owner, contract), (contract, entry.owner)];
    sent.chain(called)
        .filter(|row| parties.contains(&(row.from, row.to)) && !reverted.contains(&row.hash))
        .collect()
}

/// A token row names who the tokens left, not who sent the transaction, because an
/// approved spender or a solver can move them. Only `native` says who sent it, so only
/// then does the row carry a fee.
pub(crate) fn of_tokens(
    tokens: &TokenTable,
    entry: &Watched,
    rows: &[TokenRow],
    native: &[NativeRow],
    facts: &NodeFacts,
    tip: u64,
) -> Vec<TxRecord> {
    let sent_by_owner: HashSet<B256> =
        native.iter().filter(|row| row.from == entry.owner).map(|row| row.hash).collect();
    let mut moves = Moves::new();
    for row in rows {
        let Some(token) = tokens.at(row.contract_address) else { continue };
        if row.value == 0 || (row.from != entry.owner && row.to != entry.owner) {
            continue;
        }
        let moved = moves
            .entry((entry.address_id, token.asset(), row.hash))
            .or_insert_with(|| Moved::new(entry.owner));
        moved.add(row.from, Some(row.to), row.value);
        moved.confirmed = Some((row.block_number, Some(row.timestamp)));
        if sent_by_owner.contains(&row.hash) && moved.fee.is_none() {
            moved.fee = sender_fee(facts, row.hash, row.gas_price, row.gas_used);
        }
    }
    of_moves(moves, tip)
}

fn sender_fee(
    facts: &NodeFacts,
    txid: B256,
    gas_price: Option<u128>,
    gas_used: Option<u64>,
) -> Option<u128> {
    facts.fee_wei.get(&txid).copied().or_else(|| gas_price?.checked_mul(u128::from(gas_used?)))
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use alloy::primitives::{Bytes, U256, address};
    use jelly_core::{ChainId, TokenId};

    use super::*;
    use crate::fixtures::{POLYGON, address, held, pair, payload, token_table, watched};
    use crate::payload::Intent;
    use crate::rpc::Landing;

    fn transfer_log(from: Address, to: Address, value: u128, index: u8) -> LogEntry {
        LogEntry {
            address: token_table().contracts()[0],
            topics: vec![abi::TRANSFER_TOPIC, from.into_word(), to.into_word()],
            data: Bytes::from(U256::from(value).to_be_bytes::<32>().to_vec()),
            block_number: Some(100),
            block_timestamp: Some(1_700_000_000),
            transaction_hash: Some(B256::repeat_byte(index)),
            log_index: Some(index.into()),
            removed: false,
        }
    }

    fn native_log(from: Address, to: Address, value: u128, index: u8) -> LogEntry {
        let mut data = U256::from(value).to_be_bytes::<32>().to_vec();
        data.extend([0u8; 4 * 32]);
        LogEntry {
            address: abi::BOR_NATIVE_TOKEN,
            topics: vec![
                abi::NATIVE_TRANSFER_TOPIC,
                abi::BOR_NATIVE_TOKEN.into_word(),
                from.into_word(),
                to.into_word(),
            ],
            data: Bytes::from(data),
            ..transfer_log(from, to, value, index)
        }
    }

    const POL: AssetId = AssetId::Native(ChainId::Polygon);

    fn polygon_tokens() -> TokenTable {
        TokenTable::new(&POLYGON, &[])
    }

    fn native_row(hash: u8, from: Address, to: Option<Address>, value: u128) -> NativeRow {
        NativeRow {
            block_number: 100,
            timestamp: 1_700_000_000,
            hash: B256::repeat_byte(hash),
            from,
            to,
            value,
            gas_used: Some(21_000),
            gas_price: Some(10),
            is_failed: false,
            nonce: None,
            call: None,
        }
    }

    fn internal_row(hash: u8, from: Address, to: Option<Address>, value: u128) -> InternalRow {
        InternalRow {
            block_number: 100,
            timestamp: 1_700_000_000,
            hash: B256::repeat_byte(hash),
            from,
            to,
            value,
            is_failed: false,
            is_context_call: false,
        }
    }

    fn native_records(rows: &[NativeRow], internal: &[InternalRow]) -> Vec<TxRecord> {
        let asset = AssetId::Native(ChainId::Ethereum);
        of_native(asset, &watched(1, 1), rows, internal, &NodeFacts::default(), 100)
    }

    fn token_row(hash: u8, from: Address, to: Address) -> TokenRow {
        TokenRow {
            block_number: 100,
            timestamp: 1_700_000_000,
            hash: B256::repeat_byte(hash),
            from,
            to,
            contract_address: token_table().contracts()[0],
            value: 500,
            gas_used: Some(60_000),
            gas_price: Some(10),
        }
    }

    #[test]
    fn only_a_landed_token_send_is_marked_as_read_from_its_call() {
        let receipt = Receipt {
            status: Some(1),
            gas_used: Some(60_000),
            effective_gas_price: Some(10),
            ..Receipt::unstated(B256::ZERO, Landing { height: 100, block_hash: None })
        };
        let native = held(address(1), 0, 1_000);
        let asset = AssetId::Token(TokenId::LinkErc20.into());
        let intent = Intent { asset, ..native.intent() };
        let token = Tracked::held(payload(intent, 0, pair(1_000)));
        assert_eq!(of_receipt(&token, 1, &receipt, 100).source, TxSource::Call);
        assert_ne!(of_receipt(&native, 1, &receipt, 100).source, TxSource::Call);
    }

    #[test]
    fn a_transfer_between_two_watched_addresses_yields_a_row_for_each() {
        let members = vec![watched(1, 1), watched(2, 2)];
        let logs = vec![transfer_log(address(1), address(2), 500, 7)];
        let records = of_logs(&token_table(), None, &members, &logs, 100);
        assert_eq!(records.len(), 2);
        let sender = &records[0];
        assert_eq!(sender.address_id, 1);
        assert_eq!(sender.direction, TxDirection::Outgoing);
        assert_eq!(sender.counterparty.as_deref(), Some(address(2).to_string().as_str()));
        let receiver = &records[1];
        assert_eq!(receiver.address_id, 2);
        assert_eq!(receiver.direction, TxDirection::Incoming);
        assert_eq!(receiver.amount.base_units(), 500);
        assert_eq!(receiver.asset, AssetId::Token(TokenId::LinkErc20.into()));
        assert_eq!(receiver.detection, TxDetection::Full);
        assert_eq!(receiver.timestamp, Some(1_700_000_000));
        assert_eq!(receiver.fee, None, "a log carries no fee");
    }

    #[test]
    fn a_self_transfer_is_one_row_and_a_duplicate_log_is_dropped() {
        let members = vec![watched(1, 1)];
        let log = transfer_log(address(1), address(1), 5, 3);
        let records = of_logs(&token_table(), None, &members, &[log.clone(), log], 100);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].direction, TxDirection::SelfTransfer);
        assert_eq!(records[0].amount.base_units(), 5, "the duplicate moved nothing more");
    }

    #[test]
    fn transfers_both_ways_in_one_transaction_net_to_the_difference() {
        let members = vec![watched(1, 1)];
        let paid = transfer_log(address(1), address(2), 3_000_000, 4);
        let mut refunded = transfer_log(address(3), address(1), 5_000_000, 5);
        refunded.transaction_hash = paid.transaction_hash;
        let records = of_logs(&token_table(), None, &members, &[paid, refunded], 100);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.amount.base_units(), 2_000_000);
        assert_eq!(record.counterparty.as_deref(), Some(address(3).to_string().as_str()));
    }

    #[test]
    fn the_counterparty_is_the_payments_and_not_the_fee_collectors_in_either_log_order() {
        let members = vec![watched(1, 1)];
        let collector = address(9);
        for [first, second] in
            [[(collector, 3), (address(2), 97)], [(address(2), 97), (collector, 3)]]
        {
            for is_sent in [true, false] {
                let log = |(party, value), index| {
                    let (from, to) =
                        if is_sent { (address(1), party) } else { (party, address(1)) };
                    let mut log = transfer_log(from, to, value, index);
                    log.transaction_hash = Some(B256::repeat_byte(7));
                    log
                };
                let logs = [log(first, 4), log(second, 5)];
                let records = of_logs(&token_table(), None, &members, &logs, 100);
                assert_eq!(records.len(), 1, "{records:?}");
                assert_eq!(records[0].amount.base_units(), 100);
                let expected = address(2).to_string();
                assert_eq!(records[0].counterparty.as_deref(), Some(expected.as_str()));
            }
        }
    }

    #[test]
    fn a_transfer_of_nothing_either_way_is_never_recorded() {
        let members = vec![watched(1, 1)];
        let poisoned = [
            transfer_log(address(1), address(2), 0, 4),
            transfer_log(address(2), address(1), 0, 5),
        ];
        assert!(of_logs(&token_table(), None, &members, &poisoned, 100).is_empty());

        let mut paid = transfer_log(address(1), address(2), 0, 6);
        paid.transaction_hash = Some(B256::repeat_byte(9));
        let mut real = transfer_log(address(1), address(3), 700, 7);
        real.transaction_hash = paid.transaction_hash;
        let records = of_logs(&token_table(), None, &members, &[paid, real], 100);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.amount.base_units(), 700);
        assert_eq!(
            record.counterparty.as_deref(),
            Some(address(3).to_string().as_str()),
            "the zero transfer beside it names no counterparty"
        );
    }

    #[test]
    fn an_indexed_token_row_moving_nothing_is_never_recorded() {
        let mut poisoned = token_row(3, address(1), address(2));
        poisoned.value = 0;
        let mut inbound = token_row(4, address(2), address(1));
        inbound.value = 0;
        let own = native_row(3, address(1), Some(token_table().contracts()[0]), 0);
        let records = of_tokens(
            &token_table(),
            &watched(1, 1),
            &[poisoned, inbound],
            from_ref(&own),
            &NodeFacts::default(),
            100,
        );
        assert!(records.is_empty(), "{records:?}");

        let natives = native_records(&[own], &[]);
        assert_eq!(
            natives[0].fee.map(Amount::base_units),
            Some(210_000),
            "the owner's own call still records its fee on the native row"
        );
    }

    #[test]
    fn the_wrapped_coin_moves_against_the_coin_its_contract_takes_and_pays() {
        let weth9 = token_table().weth9().expect("Ethereum's table carries WETH");
        let wrapped = native_row(1, address(1), Some(weth9), 700);
        let mut refused = native_row(2, address(1), Some(weth9), 700);
        refused.is_failed = true;
        let unwrapping = native_row(3, address(1), Some(weth9), 0);
        let native = [wrapped, refused, unwrapping, native_row(4, address(1), Some(address(2)), 9)];
        let internal = [
            internal_row(2, weth9, Some(address(1)), 50),
            internal_row(3, weth9, Some(address(1)), 300),
            internal_row(5, weth9, Some(address(3)), 80),
        ];
        let rows = weth9_rows(&token_table(), &watched(1, 1), &native, &internal);
        let records =
            of_tokens(&token_table(), &watched(1, 1), &rows, &native, &NodeFacts::default(), 100);
        let moved: Vec<(TxDirection, u128)> =
            records.iter().map(|record| (record.direction, record.amount.base_units())).collect();
        assert_eq!(moved, [(TxDirection::Incoming, 700), (TxDirection::Outgoing, 300)]);
        assert!(
            records.iter().all(|record| record.asset == AssetId::Token(TokenId::WethErc20.into()))
        );
    }

    #[test]
    fn a_log_whose_value_is_oversized_is_dropped() {
        let members = vec![watched(1, 1)];
        let mut oversized = transfer_log(address(1), address(2), 5, 4);
        oversized.data = Bytes::from(U256::MAX.to_be_bytes::<32>().to_vec());
        let records = of_logs(&token_table(), None, &members, &[oversized], 100);
        assert!(records.is_empty(), "{records:?}");
    }

    #[test]
    fn a_native_transfer_log_is_a_full_native_record_on_a_network_that_writes_them() {
        let members = vec![watched(1, 1)];
        let logs = [native_log(address(2), address(1), 7_000, 3)];
        let records = of_logs(&polygon_tokens(), Some(POL), &members, &logs, 100);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.asset, POL);
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.amount.base_units(), 7_000);
        assert_eq!(record.counterparty.as_deref(), Some(address(2).to_string().as_str()));
        assert_eq!(record.detection, TxDetection::Full);
        assert_eq!(record.height.value(), Some(100));
        assert_eq!(record.timestamp, Some(1_700_000_000));
        assert_eq!(record.fee, None, "the log says nothing of who paid for the gas");

        assert!(
            of_logs(&polygon_tokens(), None, &members, &logs, 100).is_empty(),
            "a network whose node writes no such log never reads one as its coin"
        );
    }

    /// The three `LogTransfer` logs of Polygon transaction `0x514f7908...`, a `transfer` of 1 POL
    /// through `0x1010`. The contract names its token on Ethereum in the last one.
    fn sent_through_the_contract(payer: Address, payee: Address) -> Vec<LogEntry> {
        const ON_ETHEREUM: Address = address!("0x7D1AfA7B718fb893dB30A3aBc0Cfc608AaCfeBB0");
        let contract = abi::BOR_NATIVE_TOKEN;
        let mut logs = vec![
            native_log(payer, contract, 1_000_000_000_000_000_000, 1),
            native_log(contract, payee, 1_000_000_000_000_000_000, 2),
            native_log(payer, payee, 1_000_000_000_000_000_000, 3),
        ];
        logs[2].topics[1] = ON_ETHEREUM.into_word();
        for log in &mut logs {
            log.transaction_hash = Some(B256::repeat_byte(9));
        }
        logs
    }

    #[test]
    fn bug_coin_sent_through_the_native_token_contract_is_counted_once() {
        let payer = address!("0xaA8f1bD14a1BA4128d1533201F3a7708b5Bff6D2");
        let payee = address!("0xBb46f27BbAacf97Dc08542EB4b2452fA5156dD96");
        for (owner, to, direction) in [
            (payee, payee, TxDirection::Incoming),
            (payer, payee, TxDirection::Outgoing),
            (payer, payer, TxDirection::SelfTransfer),
        ] {
            let members = [Watched { address_id: 1, owner }];
            let logs = sent_through_the_contract(payer, to);
            let records = of_logs(&polygon_tokens(), Some(POL), &members, &logs, 100);
            let [record] = records.as_slice() else { panic!("one record: {records:?}") };
            assert_eq!(record.direction, direction);
            assert_eq!(
                record.amount.base_units(),
                1_000_000_000_000_000_000,
                "{direction:?}: one POL moved"
            );
        }
    }

    /// How coin comes in from and goes out to the bridge.
    #[test]
    fn a_movement_between_the_owner_and_the_native_token_contract_alone_still_counts() {
        let members = vec![watched(1, 1)];
        let contract = abi::BOR_NATIVE_TOKEN;
        for (from, to, direction) in [
            (contract, address(1), TxDirection::Incoming),
            (address(1), contract, TxDirection::Outgoing),
        ] {
            let logs = [native_log(from, to, 7_000, 3)];
            let records = of_logs(&polygon_tokens(), Some(POL), &members, &logs, 100);
            let [record] = records.as_slice() else { panic!("one record: {records:?}") };
            assert_eq!((record.direction, record.amount.base_units()), (direction, 7_000));
        }
    }

    #[test]
    fn a_transaction_moving_coin_and_tokens_yields_a_record_for_each_asset() {
        let members = vec![watched(1, 1)];
        let tokens = polygon_tokens();
        let mut paid = transfer_log(address(1), address(2), 500, 4);
        paid.address = tokens.contracts()[0];
        let mut received = native_log(address(2), address(1), 9_000, 5);
        received.transaction_hash = paid.transaction_hash;
        let records = of_logs(&tokens, Some(POL), &members, &[paid, received], 100);
        assert_eq!(records.len(), 2, "{records:?}");
        let of_asset = |asset: AssetId| {
            records.iter().find(|record| record.asset == asset).expect("a record for the asset")
        };
        assert_eq!(of_asset(POL).direction, TxDirection::Incoming);
        assert_eq!(of_asset(POL).amount.base_units(), 9_000);
        let token = of_asset(AssetId::Token(TokenId::LinkPolygon.into()));
        assert_eq!(token.direction, TxDirection::Outgoing);
        assert_eq!(token.txid, of_asset(POL).txid);
    }

    #[test]
    fn a_native_log_that_does_not_decode_or_names_no_watched_address_is_dropped() {
        let members = vec![watched(1, 1)];
        let mut truncated = native_log(address(2), address(1), 5, 1);
        truncated.data = Bytes::from(U256::from(5u64).to_be_bytes::<32>().to_vec());
        let stranger = native_log(address(2), address(3), 5, 2);
        let records = of_logs(&polygon_tokens(), Some(POL), &members, &[truncated, stranger], 100);
        assert!(records.is_empty(), "{records:?}");
    }

    #[test]
    fn coin_a_contract_sends_is_incoming_summed_and_carries_no_fee() {
        let payout = internal_row(4, address(3), Some(address(1)), 500);
        let second = internal_row(4, address(3), Some(address(1)), 250);
        let records = native_records(&[], &[payout, second]);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.direction, TxDirection::Incoming);
        assert_eq!(record.amount.base_units(), 750);
        assert_eq!(record.fee, None, "whoever called the contract paid for the gas");
        assert_eq!(record.counterparty.as_deref(), Some(address(3).to_string().as_str()));
        assert_eq!(record.height.value(), Some(100));
        assert_eq!(record.timestamp, Some(1_700_000_000));
    }

    #[test]
    fn calls_that_failed_moved_nothing_or_ran_in_their_callers_context_are_left_out() {
        let mut failed = internal_row(1, address(3), Some(address(1)), 500);
        failed.is_failed = true;
        let mut borrowed = internal_row(2, address(3), Some(address(1)), 500);
        borrowed.is_context_call = true;
        assert!(native_records(&[], &[failed, borrowed]).is_empty());

        let mut reverted = native_row(5, address(1), Some(address(2)), 1_000);
        reverted.is_failed = true;
        let inside = internal_row(5, address(2), Some(address(1)), 300);
        let records = native_records(&[reverted], &[inside]);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.outcome, TxOutcome::Failed);
        assert_eq!(record.amount.base_units(), 0, "a failed transaction moved nothing");
        assert_eq!(record.fee.map(Amount::base_units), Some(210_000), "and still paid its fee");
        assert_eq!(record.direction, TxDirection::Outgoing);
    }

    #[test]
    fn a_contract_creation_is_outgoing_to_nobody_and_a_send_to_itself_is_a_self_transfer() {
        let created = native_records(&[native_row(6, address(1), None, 0)], &[]);
        let record = &created[0];
        assert_eq!(record.direction, TxDirection::Outgoing);
        assert_eq!(record.counterparty, None);
        assert_eq!(record.fee.map(Amount::base_units), Some(210_000));

        let itself = native_records(&[native_row(7, address(1), Some(address(1)), 40)], &[]);
        let record = &itself[0];
        assert_eq!(record.direction, TxDirection::SelfTransfer);
        assert_eq!(record.amount.base_units(), 40);
    }

    #[test]
    fn bug_a_contract_creation_whose_constructor_pays_the_coin_back_is_not_income() {
        let created = native_row(6, address(1), None, 500);
        let returned = internal_row(6, address(3), Some(address(1)), 500);
        let records = native_records(&[created], &[returned]);
        assert_eq!(records.len(), 1, "{records:?}");
        let record = &records[0];
        assert_eq!(record.direction, TxDirection::Outgoing, "the owner sent it: {record:?}");
        assert_eq!(record.amount.base_units(), 0);
        assert_eq!(record.counterparty, None);
        assert_eq!(record.fee.map(Amount::base_units), Some(210_000));
    }

    #[test]
    fn a_token_record_carries_a_fee_only_for_a_transaction_the_owner_sent() {
        let contract = token_table().contracts()[0];
        let sent = token_row(3, address(1), address(2));
        let pulled = token_row(4, address(1), address(2));
        let own = native_row(3, address(1), Some(contract), 0);
        let records = of_tokens(
            &token_table(),
            &watched(1, 1),
            &[sent, pulled],
            &[own],
            &NodeFacts::default(),
            100,
        );
        assert_eq!(records.len(), 2);
        let fee_of = |hash: u8| {
            let txid = B256::repeat_byte(hash).to_string();
            records.iter().find(|record| record.txid.value() == txid).and_then(|record| record.fee)
        };
        assert_eq!(fee_of(3).map(Amount::base_units), Some(600_000));
        assert_eq!(fee_of(4), None, "a spender or a solver sent that transaction and paid for it");
    }

    #[test]
    fn missing_or_invalid_indexed_gas_fields_leave_sender_fees_unknown() {
        for field in ["gasUsed", "gasPrice"] {
            for (value, expected_fee) in [
                (None, None),
                (Some("invalid"), None),
                (Some(""), None),
                (Some("340282366920938463463374607431768211456"), None),
                (Some("0"), Some(Amount::ZERO)),
            ] {
                let mut row = serde_json::json!({
                    "blockNumber": "100",
                    "timeStamp": "1700000000",
                    "hash": B256::repeat_byte(3),
                    "from": address(1),
                    "to": address(2),
                    "contractAddress": token_table().contracts()[0],
                    "value": "500",
                    "gasUsed": "21000",
                    "gasPrice": "10",
                });
                let fields = row.as_object_mut().unwrap();
                match value {
                    Some(value) => {
                        fields.insert(field.to_owned(), serde_json::json!(value));
                    }
                    None => {
                        fields.remove(field);
                    }
                }
                let body = row.to_string();
                let native: NativeRow = serde_json::from_str(&body).unwrap();
                let token: TokenRow = serde_json::from_str(&body).unwrap();
                let native_records = native_records(from_ref(&native), &[]);
                let token_records = of_tokens(
                    &token_table(),
                    &watched(1, 1),
                    &[token],
                    &[native],
                    &NodeFacts::default(),
                    100,
                );
                assert_eq!(native_records.len(), 1);
                assert_eq!(token_records.len(), 1);
                assert_eq!(native_records[0].fee, expected_fee, "{field}: {value:?}");
                assert_eq!(token_records[0].fee, expected_fee, "{field}: {value:?}");
            }
        }
    }

    #[test]
    fn a_delta_record_says_it_only_saw_a_balance_change() {
        let entry = watched(7, 1);
        let asset = AssetId::Native(ChainId::Ethereum);
        let up = of_balance_delta(&entry, asset, 100, 300, 42, Some(9));
        assert_eq!(up.direction, TxDirection::Incoming);
        assert_eq!(up.amount.base_units(), 200);
        assert_eq!(up.detection, TxDetection::BalanceDelta);
        assert_eq!(up.outcome, TxOutcome::Unknown);
        assert_eq!(up.height.value(), Some(42));
        assert_eq!((up.confirmations, up.timestamp), (1, Some(9)));

        let down = of_balance_delta(&entry, asset, 300, 100, 42, None);
        assert_eq!(down.direction, TxDirection::Outgoing);
        assert_eq!(down.amount.base_units(), 200);
        assert_eq!(up.txid.value(), format!("delta:{}:42", address(1)));
    }

    #[test]
    fn bug_a_strangers_payment_of_nothing_is_never_recorded() {
        let poisoned = native_row(3, address(2), Some(address(1)), 0);
        let records = native_records(&[poisoned], &[]);
        assert!(
            records.is_empty(),
            "nothing came in and the owner paid no fee, so all it does is show the sender's \
             address: {records:?}"
        );
    }
}
