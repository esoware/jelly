use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicI64, Ordering};

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, HeldSend,
    SendStage, Token, TxDirection, TxId, TxOutcome, TxRecord, TxSource, WalletEvent,
};
use tokio::time::timeout;
use tonlib_core::types::TonAddress;

use crate::client::{Account, AccountState, Position, TonClient};
use crate::config::CHAIN;
use crate::cursor::{Cursor, JettonCursor, Stream};
use crate::error::TonError;
use crate::history::{JettonWallet, Reader, Reading, Returns};
use crate::jetton::{LISTED, listed_wallet};
use crate::payload::Payment;
use crate::state::States;
use crate::tx::Inbound;
use crate::watched::Watched;

const TARGET: &str = "jelly::ton::sync";
const PAGES_PER_PASS: usize = 3;

struct Pass<'a> {
    client: &'a TonClient,
    states: &'a States,
    entry: &'a Watched,
    clock: &'a dyn Clock,
    deadline: Deadline,
    events: &'a dyn EventSink,
    /// Counts the reads of this address, so its jettons take turns.
    turn: usize,
}

pub(crate) async fn run(
    client: &TonClient,
    states: &States,
    watched: &[Watched],
    clock: &dyn Clock,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, TonError> {
    states.sends.ensure_readable()?;
    let budget = deadline.remaining(clock);
    let quarter = clock.deadline_in(budget / 4);
    let half = clock.deadline_in(budget / 2);
    let three_quarters = clock.deadline_in(budget / 4 * 3);
    let cursors = states.cursors(watched).await?;
    let mut reads = Reads { client, states, clock, events, cursors, tip: None };
    let mut failure = None;
    let mut done = BTreeSet::new();
    let is_shared = watched.len() > 1;
    // Payments in flight first, since they hold money. None starts after a quarter of the pass or
    // goes on after three, so a slow address can't use up every pass. A lone address needs no share.
    for index in (0..watched.len())
        .filter(|index| is_shared && states.sends.is_held(watched[*index].address_id))
    {
        if quarter.is_expired(clock) {
            break;
        }
        done.insert(index);
        let entry = &watched[index];
        let reading = async {
            let read = reads.account(entry).await?;
            reads.history(entry, read, half).await
        };
        match timeout(three_quarters.remaining(clock), reading).await {
            Ok(Ok(is_read)) => states.mark_read(entry.address_id, is_read),
            Ok(Err(error)) if is_answer(&error) => {
                failure.get_or_insert(error);
            }
            Ok(Err(error @ TonError::Net(_))) => {
                failure.get_or_insert(error);
                break;
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => break,
        }
    }
    // Then the balances until half of the pass, since a history can take many passes. Both loops
    // move on before a read, so an address that ends the pass isn't the first of the next one.
    let mut accounts = BTreeMap::new();
    for index in from_next(watched, &states.next_balance).filter(|index| !done.contains(index)) {
        if deadline.is_expired(clock) || (half.is_expired(clock) && !accounts.is_empty()) {
            break;
        }
        move_past(watched, index, &states.next_balance);
        let read = match reads.account(&watched[index]).await {
            Ok(read) => read,
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
                None
            }
            Err(error @ TonError::Net(_)) if !accounts.is_empty() => {
                failure.get_or_insert(error);
                accounts.insert(index, None);
                break;
            }
            Err(error) => return Err(error),
        };
        accounts.insert(index, read);
    }
    let mut is_first = true;
    for index in from_next(watched, &states.next_history).filter(|index| !done.contains(index)) {
        if deadline.is_expired(clock) {
            break;
        }
        move_past(watched, index, &states.next_history);
        let entry = &watched[index];
        let known = accounts.remove(&index);
        let had_its_chance = is_first && known.is_some();
        let reading = async {
            let read = match known {
                Some(read) => read,
                None => reads.account(entry).await?,
            };
            reads.history(entry, read, deadline).await
        };
        match reading.await {
            Ok(false) if deadline.is_expired(clock) && !had_its_chance => {
                // It started too late to get far, and could in every pass.
                states.next_history.store(entry.address_id, Ordering::Relaxed);
                if is_first {
                    states.next_balance.store(entry.address_id, Ordering::Relaxed);
                }
            }
            Ok(is_read) => states.mark_read(entry.address_id, is_read),
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
        is_first = false;
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let tip = match reads.tip {
        Some(tip) => tip,
        None => client.tip().await?,
    };
    // An address this pass left out counts as it was last read.
    let is_complete = watched.iter().all(|entry| states.is_read(entry.address_id));
    Ok(ChainSyncProgress::at_tip(CHAIN, tip, is_complete))
}

struct Reads<'a> {
    client: &'a TonClient,
    states: &'a States,
    clock: &'a dyn Clock,
    events: &'a dyn EventSink,
    cursors: BTreeMap<i64, Cursor>,
    /// Every address of a pass is read at one block.
    tip: Option<u64>,
}

struct Read {
    cursor: Cursor,
    height: u64,
    account: Account,
}

impl Reads<'_> {
    /// `None` when the node answered from an older block than one before it.
    async fn account(&mut self, entry: &Watched) -> Result<Option<Read>, TonError> {
        let cursor = self.cursors.remove(&entry.address_id).unwrap_or_default();
        let (height, account) = if let Some(height) = self.tip {
            (height, self.client.account(&entry.address, height).await?)
        } else {
            let is_usable =
                |tip: u64, account: &Account| cursor.can_follow(tip, account, self.clock);
            self.client.head(&entry.address, is_usable).await?
        };
        self.tip = Some(height);
        if cursor.is_ahead_of(height, &account) {
            tracing::debug!(target: TARGET, height, "a node answered from an older block");
            return Ok(None);
        }
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: entry.address_id,
            asset: AssetId::Native(CHAIN),
            balance: Amount::from(account.balance_nanogram()),
        }));
        Ok(Some(Read { cursor, height, account }))
    }

    /// Whether that was all of its history.
    async fn history(
        &self,
        entry: &Watched,
        read: Option<Read>,
        deadline: Deadline,
    ) -> Result<bool, TonError> {
        let Some(Read { cursor, height, account }) = read else {
            return Ok(self.states.is_read(entry.address_id));
        };
        let Self { client, states, clock, events, .. } = *self;
        let turn = states.next_turn(entry.address_id);
        let pass = Pass { client, states, entry, clock, deadline, events, turn };
        pass.sync_address(cursor, height, &account).await
    }
}

fn from_next(watched: &[Watched], next: &AtomicI64) -> impl Iterator<Item = usize> + use<> {
    let next = next.load(Ordering::Relaxed);
    let first = watched.iter().position(|entry| entry.address_id == next).unwrap_or(0);
    (first..watched.len()).chain(0..first)
}

fn move_past(watched: &[Watched], index: usize, next: &AtomicI64) {
    next.store(watched[(index + 1) % watched.len()].address_id, Ordering::Relaxed);
}

/// The node answered, so it can still answer something else.
fn is_answer(error: &TonError) -> bool {
    match error {
        TonError::Net(error) => error.has_answer(),
        TonError::Protocol | TonError::MethodFailed | TonError::Cell(_) | TonError::Message(_) => {
            true
        }
        TonError::Invalid(_)
        | TonError::Expired
        | TonError::Busy
        | TonError::Funds { .. }
        | TonError::Key(_)
        | TonError::Storage(_)
        | TonError::Sends(_)
        | TonError::Clock(_)
        | TonError::Internal(_) => false,
    }
}

/// A contract the user added can answer anything, even what a node fails to pass on, so it stops
/// only its own reads.
fn is_refusal(token: Token, error: &TonError) -> bool {
    matches!(token, Token::Custom(_)) && is_answer(error)
}

fn turns(count: usize, start: usize) -> impl Iterator<Item = usize> {
    (0..count).map(move |offset| (start % count + offset) % count)
}

impl Pass<'_> {
    async fn sync_address(
        &self,
        mut cursor: Cursor,
        tip: u64,
        account: &Account,
    ) -> Result<bool, TonError> {
        let entry = self.entry;
        let head = &account.last_transaction_id;
        cursor.drop_false_head(Stream::Wallet, tip, account);
        cursor.mark_seen(tip, head.lt, account.seen_utime(self.clock));
        let is_resolved = self.find_jettons(&mut cursor, tip).await?;
        // Before any row goes out, so a pass cut short still says which tokens it read with.
        self.states.advance(entry.address_id, &cursor).await?;
        let jetton_wallets = cursor.jetton_wallets()?;
        let reader = Reader {
            address_id: entry.address_id,
            owner: &entry.address,
            jetton_wallets: &jetton_wallets,
            tip,
            sync_utime: account.sync_utime,
        };
        let mut failure = None;
        let mut is_read = false;
        // The wallet walk recognizes a jetton transfer only by its jetton wallet, so every one
        // must be known first.
        if is_resolved {
            match self.sync_wallet(&reader, &mut cursor, account).await {
                Ok(is_current) => is_read = is_current,
                Err(error) if is_answer(&error) => failure = Some(error),
                Err(error) => return Err(error),
            }
        }
        let wallet_head_lt = is_resolved.then_some(head.lt);
        for index in self.due_jettons(&cursor) {
            if self.deadline.is_expired(self.clock) {
                is_read = false;
                break;
            }
            let token = cursor.jettons[index].token;
            match self.sync_jetton(&reader, &mut cursor, index, wallet_head_lt).await {
                Ok(is_current) => is_read &= is_current,
                Err(error) if is_answer(&error) => {
                    tracing::warn!(
                        target: TARGET,
                        contract = token.contract(),
                        %error,
                        "a jetton wallet could not be read"
                    );
                    if !is_refusal(token, &error) {
                        failure.get_or_insert(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
        cursor.drop_final_sends();
        self.states.advance(entry.address_id, &cursor).await?;
        failure.map_or(Ok(is_read), Err)
    }

    /// A wallet that was never deployed costs a request like any other, so a pass reads one of
    /// those in turn. The first deposit wakes its wallet when it notifies the address.
    fn due_jettons(&self, cursor: &Cursor) -> Vec<usize> {
        let count = cursor.jettons.len();
        let address_id = self.entry.address_id;
        let is_idle =
            |index: &usize| self.states.is_idle(address_id, cursor.jettons[*index].wallet());
        let idle: Vec<usize> = (0..count).filter(is_idle).collect();
        let in_turn = turns(idle.len(), self.turn).next().map(|turn| idle[turn]);
        turns(count, self.turn).filter(|index| !is_idle(index) || Some(*index) == in_turn).collect()
    }

    async fn find_jettons(&self, cursor: &mut Cursor, tip: u64) -> Result<bool, TonError> {
        let address_id = self.entry.address_id;
        let mut is_resolved = true;
        let mut can_recheck = true;
        for token in self.states.tokens() {
            if let Some(wallet) = listed_wallet(token, &self.entry.address)? {
                // A stored cursor can hold what a node once made up.
                if !cursor.has_wallet(token, &wallet) {
                    cursor.learn(token, &wallet, None);
                }
                continue;
            }
            let known = cursor.jettons.iter().find(|known| known.token == token);
            let is_known = known.is_some();
            // A wallet that never named its owner back is a single node's word. One that did can
            // still be made up, so a pass asks about one of them again.
            let is_confirmed = known.is_some_and(JettonCursor::is_confirmed);
            let is_late = self.deadline.is_expired(self.clock);
            if is_late && !is_known {
                return Ok(false);
            }
            let should_ask = !is_late
                && (!is_confirmed || can_recheck)
                && self.states.ask_once(address_id, token);
            if is_known && !should_ask {
                continue;
            }
            can_recheck &= !is_confirmed;
            match self.learn(cursor, token, tip).await {
                // Saved one by one, since the pass can end before the last.
                Ok(has_changed) => {
                    if has_changed && is_known {
                        self.states.ask_again(address_id, token);
                    }
                    self.states.advance(address_id, cursor).await?;
                }
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        contract = token.contract(),
                        %error,
                        "a jetton wallet lookup failed"
                    );
                    if !is_known && !is_refusal(token, &error) {
                        is_resolved = false;
                    }
                }
            }
        }
        Ok(is_resolved)
    }

    /// Asks the master of a jetton the user added. Says whether the answer is a new one.
    async fn learn(&self, cursor: &mut Cursor, token: Token, tip: u64) -> Result<bool, TonError> {
        let owner = &self.entry.address;
        let wallet = self.client.jetton_wallet_address(token, owner, tip).await?;
        if cursor.has_wallet(token, &wallet) {
            return Ok(false);
        }
        for listed in LISTED {
            if listed_wallet(listed.into(), owner)?.as_ref() == Some(&wallet) {
                return Err(TonError::MethodFailed);
            }
        }
        let answered = match self.client.jetton_data(&wallet, owner, token, tip).await {
            Ok(data) => Some(data.balance),
            // Nor does a wallet that isn't deployed yet answer.
            Err(error) if is_refusal(token, &error) => None,
            Err(error) => return Err(error),
        };
        cursor.learn(token, &wallet, answered);
        Ok(true)
    }

    async fn sync_wallet(
        &self,
        reader: &Reader<'_>,
        cursor: &mut Cursor,
        account: &Account,
    ) -> Result<bool, TonError> {
        let head = &account.last_transaction_id;
        let address_id = self.entry.address_id;
        let floor = self.states.sent_floor(address_id);
        cursor.returns.hold();
        let walked = self.walk(reader, cursor, Stream::Wallet, head, floor).await;
        if walked.as_ref().is_err_and(|error| !is_answer(error)) {
            return walked;
        }
        let walk = cursor.walk_mut(Stream::Wallet);
        if let Some(unread_lt) = walk.unread_below(head.lt) {
            let is_whole = walk.is_at(head.lt);
            let gap_utime = walk.gap_utime();
            let mut reading = reader.claim(&mut cursor.returns, unread_lt)?;
            if is_whole {
                reading.records.extend(reader.settle(&mut cursor.returns)?);
            } else if let Some(utime) = gap_utime {
                reading.records.extend(reader.expire(utime, &mut cursor.returns)?);
            }
            self.report(reading).await;
            self.states.advance(address_id, cursor).await?;
        }
        let is_payment_read = match floor {
            Some(before_lt) => {
                cursor
                    .walk_mut(Stream::Wallet)
                    .unread_below(head.lt)
                    .is_some_and(|unread_lt| unread_lt <= before_lt)
                    || self.walk_to_payment(reader, head, before_lt).await?
            }
            None => true,
        };
        if is_payment_read {
            self.follow_up(account).await?;
        }
        walked
    }

    /// A long walk takes many passes and keeps the head it began at, so what happened to a sent
    /// payment is read from the current head instead. Says whether the read got back to it.
    async fn walk_to_payment(
        &self,
        reader: &Reader<'_>,
        head: &Position,
        before_lt: u64,
    ) -> Result<bool, TonError> {
        let mut position = head.clone();
        let mut returns = Returns::default();
        for _ in 0..PAGES_PER_PASS {
            if position.lt <= before_lt || self.deadline.is_expired(self.clock) {
                break;
            }
            (position, _) = self.read_page(reader, None, position, before_lt, &mut returns).await?;
        }
        Ok(position.lt <= before_lt)
    }

    /// Call once the history has shown that the payment did not land by `account`'s block.
    async fn follow_up(&self, account: &Account) -> Result<(), TonError> {
        let address_id = self.entry.address_id;
        let Some(HeldSend { payment, stage }) = self.states.sends.at(address_id).pop() else {
            return Ok(());
        };
        let is_expired = account.sync_utime > payment.valid_until;
        match stage {
            SendStage::Sent(signed) if self.states.sends.is_in_first_attempt(&signed.txid) => {}
            SendStage::Sent(signed) if is_expired || account.has_used_sequence_of(&payment) => {
                // The message can never execute, so it charged no fee.
                let txid = signed.txid.clone();
                self.report_sent(&payment, txid, TxOutcome::Failed, Amount::ZERO).await;
                self.states.sends.settle(&signed.txid).await?;
            }
            SendStage::Sent(signed) => {
                // Its submission may never have got to record it.
                let fee = Amount::from(payment.cost_nanogram());
                self.report_sent(&payment, signed.txid, TxOutcome::Unknown, fee).await;
                let _ = self.client.broadcast(&signed.raw).await;
            }
            SendStage::Built | SendStage::Signed(_) if is_expired => {
                self.states.sends.release_unsent(|held| held.payment == payment);
            }
            SendStage::Built | SendStage::Signed(_) => {}
        }
        Ok(())
    }

    async fn report_sent(&self, payment: &Payment, txid: TxId, outcome: TxOutcome, fee: Amount) {
        let is_self = payment.to.parse().is_ok_and(|to: TonAddress| to == self.entry.address);
        let direction = if is_self { TxDirection::SelfTransfer } else { TxDirection::Outgoing };
        let address_id = self.entry.address_id;
        let source = match outcome {
            TxOutcome::Unknown => TxSource::Broadcast,
            TxOutcome::Success | TxOutcome::Failed | TxOutcome::Replaced => TxSource::Partial,
        };
        let record =
            TxRecord::builder(payment.asset(), address_id, txid, direction, payment.amount())
                .source(source)
                .counterparty(&payment.to)
                .outcome(outcome)
                .fee(fee)
                .build();
        self.events.emit(WalletEvent::TxDetected(record)).await;
    }

    /// A long wallet history takes many passes, and the balances don't wait for it.
    ///
    /// `wallet_head_lt` is where the wallet walk ends, or `None` while a jetton is unresolved.
    async fn sync_jetton(
        &self,
        reader: &Reader<'_>,
        cursor: &mut Cursor,
        index: usize,
        wallet_head_lt: Option<u64>,
    ) -> Result<bool, TonError> {
        let tip = reader.tip;
        let jetton = &mut cursor.jettons[index];
        let token = jetton.token;
        let wallet = jetton.address()?;
        let account = self.client.account(&wallet, tip).await?;
        let head = &account.last_transaction_id;
        if jetton.seen().is_newer_than(tip, head.lt, account.sync_utime) {
            return Ok(self.states.is_read(self.entry.address_id));
        }
        cursor.drop_false_head(Stream::Jetton(index), tip, &account);
        let jetton = &mut cursor.jettons[index];
        if account.state == AccountState::Uninitialized && head.lt == 0 {
            self.states.mark_idle(self.entry.address_id, &wallet);
        } else {
            self.states.wake(self.entry.address_id, &wallet);
        }
        match account.state {
            AccountState::Active if jetton.is_confirmed_at(head.lt) => {}
            AccountState::Active => {
                let owner = &self.entry.address;
                match self.client.jetton_data(&wallet, owner, token, tip).await {
                    Ok(data) => cursor.confirm(index, data.balance, head.lt),
                    Err(error) => {
                        // The master may have named someone else's wallet.
                        self.states.ask_again(self.entry.address_id, token);
                        return Err(error);
                    }
                }
            }
            AccountState::Uninitialized => jetton.empty(head.lt),
            AccountState::Frozen => {}
        }
        let jetton = &mut cursor.jettons[index];
        jetton.mark_seen(tip, account.seen_utime(self.clock));
        let is_recognized = jetton.is_recognized();
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: self.entry.address_id,
            asset: AssetId::Token(token),
            balance: jetton.balance(),
        }));
        self.states.advance(self.entry.address_id, cursor).await?;
        // Confirming a jetton can start the wallet walk over. A refused transfer belongs to the
        // nearest send before it, so the sends come first.
        let is_wallet_read = wallet_head_lt
            .is_some_and(|head_lt| cursor.walk_mut(Stream::Wallet).unread_below(head_lt).is_some());
        if !is_wallet_read || !is_recognized {
            return Ok(is_wallet_read);
        }
        self.walk(reader, cursor, Stream::Jetton(index), head, None).await
    }

    async fn walk(
        &self,
        reader: &Reader<'_>,
        cursor: &mut Cursor,
        stream: Stream,
        head: &Position,
        floor: Option<u64>,
    ) -> Result<bool, TonError> {
        let jetton_wallet = match stream {
            Stream::Wallet => None,
            Stream::Jetton(index) => Some(cursor.jettons[index].jetton_wallet()?),
        };
        let mut failure = None;
        cursor.walk_mut(stream).begin(head, floor);
        for _ in 0..PAGES_PER_PASS {
            cursor.walk_mut(stream).mark_head(head.lt, reader.sync_utime);
            if self.deadline.is_expired(self.clock) {
                break;
            }
            let Some((position, stop_lt)) = cursor.walk_mut(stream).unread() else {
                break;
            };
            let wallet = jetton_wallet.as_ref();
            let returns = cursor.returns.clone();
            match self.read_page(reader, wallet, position, stop_lt, &mut cursor.returns).await {
                Ok((previous, utime)) => {
                    cursor.walk_mut(stream).mark_read(previous, utime);
                    self.states.advance(self.entry.address_id, cursor).await?;
                }
                Err(error) => {
                    if !is_answer(&error) {
                        return Err(error);
                    }
                    cursor.returns = returns;
                    let has_more = cursor.walk_mut(stream).pass_over(head, floor);
                    failure.get_or_insert(error);
                    if !has_more {
                        break;
                    }
                }
            }
        }
        failure.map_or_else(|| Ok(cursor.walk_mut(stream).is_at(head.lt)), Err)
    }

    async fn read_page(
        &self,
        reader: &Reader<'_>,
        jetton_wallet: Option<&JettonWallet>,
        position: Position,
        stop_lt: u64,
        returns: &mut Returns,
    ) -> Result<(Position, u32), TonError> {
        let address_id = self.entry.address_id;
        let address = jetton_wallet.map_or(&self.entry.address, |wallet| &wallet.address);
        let rows = self.client.transactions(address, &position).await?;
        let mut expected = position;
        let mut last_utime = reader.sync_utime;
        for row in rows {
            if row.transaction_id != expected {
                return Err(TonError::Protocol);
            }
            let tx = row.read(address)?;
            if let Inbound::Internal { ref from, .. } = tx.inbound {
                self.states.wake(address_id, from);
            }
            let (mut reading, landed) = match jetton_wallet {
                None => {
                    (reader.wallet_tx(&tx, returns)?, self.states.sent_as(address_id, &tx.txid))
                }
                Some(wallet) => (reader.jetton_tx(&tx, wallet, returns)?, None),
            };
            // A jetton payment reads as Gram alone when it failed before the transfer left, or when
            // the user removed the jetton. The Gram record carries the fee.
            let records = &mut reading.records;
            if let Some((payment, _)) = &landed
                && records.iter().all(|record| record.asset != payment.asset())
                && let Some(gram) = records.iter().find(|record| record.txid.value() == tx.txid)
            {
                let mut record = gram.clone();
                record.asset = payment.asset();
                record.amount =
                    if gram.outcome == TxOutcome::Failed { Amount::ZERO } else { payment.amount() };
                record.fee = None;
                record.source = TxSource::Whole;
                record.counterparty = Some(payment.to.clone());
                records.push(record);
            }
            self.report(reading).await;
            if let Some((_, txid)) = landed {
                self.states.sends.settle(&txid).await?;
            }
            expected = tx.previous;
            last_utime = tx.utime;
            if expected.lt <= stop_lt {
                break;
            }
        }
        Ok((expected, last_utime))
    }

    async fn report(&self, Reading { records, retractions }: Reading) {
        for record in records {
            self.events.emit(WalletEvent::TxDetected(record)).await;
        }
        for retraction in retractions {
            self.events.emit(WalletEvent::TxRetracted(retraction)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        ChainId, CustomToken, EndpointAttempt, FailureKind, TokenId, test_util::endpoint,
    };
    use jelly_net::NetError;

    use super::*;

    #[test]
    fn a_failure_only_the_added_contract_can_cause_is_a_refusal_and_an_outage_is_not() {
        let failed = |kinds: &[FailureKind]| {
            let attempts =
                kinds.iter().map(|kind| EndpointAttempt::new(endpoint(), *kind, "")).collect();
            let operation = "runGetMethod";
            TonError::Net(NetError::AllFailed { chain: CHAIN, operation, attempts, has_sent: true })
        };
        let master = "EQAvlWFDxGF2lXm67y4yzC17wYKD9A0guwPkMs1gOsM__NOT";
        let added = Token::Custom(CustomToken::new(ChainId::Ton, master, 9).unwrap());
        for (error, expected) in [
            (failed(&[FailureKind::Protocol]), true),
            (failed(&[FailureKind::Timeout, FailureKind::Server]), true),
            (failed(&[FailureKind::Connect, FailureKind::RateLimited]), false),
            (failed(&[FailureKind::Unavailable]), false),
            (TonError::Net(NetError::NoneReady { chain: CHAIN, operation: "sync" }), false),
            (TonError::Protocol, true),
            (TonError::MethodFailed, true),
            (TonError::Internal("a stored cursor"), false),
        ] {
            assert_eq!(is_refusal(added, &error), expected, "{error:?}");
            assert!(!is_refusal(TokenId::UsdtJetton.into(), &error), "{error:?}");
        }
    }
}
