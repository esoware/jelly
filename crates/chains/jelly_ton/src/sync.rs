use std::sync::atomic::Ordering;

use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, HeldSend,
    SendStage, Token, TxDirection, TxId, TxOutcome, TxRecord, WalletEvent,
};

use crate::client::{Account, AccountState, Position, TonClient};
use crate::config::CHAIN;
use crate::cursor::{Cursor, Stream};
use crate::error::TonError;
use crate::history::{JettonWallet, Reader, Reading, Returns};
use crate::recent::{Head, Holding, ReadAt};
use crate::state::States;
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
    number: usize,
    read_at: ReadAt,
    /// A payment from the address was on its way when the pass got to it.
    has_send: bool,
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
    let half = clock.deadline_in(deadline.remaining(clock) / 2);
    let mut order: Vec<&Watched> = watched.iter().collect();
    order.sort_by_cached_key(|entry| {
        let turn = states.turns.lock().get(&entry.address_id).copied().unwrap_or(0);
        (!states.sends.has_any_at(entry.address_id), turn)
    });
    let mut stored = states.stored_cursors(watched.iter().map(|entry| entry.address_id)).await?;
    let mut tip = None;
    let mut failure = None;
    // Every balance comes before any history, which can take many passes.
    let mut accounts = Vec::new();
    for entry in order {
        if half.is_expired(clock) {
            break;
        }
        let cursor = states.cursor(entry.address_id, stored.remove(&entry.address_id));
        // Every address of a pass is read at one block.
        let read = if let Some((height, read_at)) = tip {
            let account = client.account(&entry.address, height).await;
            account.map(|account| Head { tip: height, account, read_at })
        } else {
            let seen = cursor.seen();
            let is_usable = |tip: u64, account: &Account| seen.can_follow(tip, account, clock);
            let newest = client.head(&entry.address, is_usable).await;
            newest.map(|(tip, account)| Head { tip, account, read_at: ReadAt::now(clock) })
        };
        let head = match read {
            Ok(head) => head,
            Err(error) => {
                let is_down = !is_answer(&error);
                failure.get_or_insert(error);
                // Another address can only take as long again, so the next pass begins with those. One
                // with a payment on its way goes first in every pass, so it ends none.
                if is_down && !states.sends.has_any_at(entry.address_id) {
                    states.next_turn(entry.address_id);
                    break;
                }
                continue;
            }
        };
        tip = Some((head.tip, head.read_at));
        if cursor.is_ahead_of(head.tip, &head.account) {
            let height = head.tip;
            tracing::debug!(target: TARGET, height, "a node answered from an older block");
            continue;
        }
        // The event makes an open form quote again, and that quote takes this.
        states.keep_head(entry.address_id, head.clone());
        events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
            entry.address_id,
            AssetId::Native(CHAIN),
            Amount::from(head.account.balance_nanogram),
        )));
        accounts.push((entry, cursor, head));
    }
    for (place, (entry, cursor, head)) in accounts.into_iter().enumerate() {
        if deadline.is_expired(clock) {
            break;
        }
        let number = states.next_turn(entry.address_id);
        let read_at = head.read_at;
        let has_send = states.sends.has_any_at(entry.address_id);
        let pass =
            Pass { client, states, entry, clock, deadline, events, number, read_at, has_send };
        match pass.sync_address(cursor, head.tip, &head.account).await {
            Ok(is_read) => {
                states.mark_read(entry.address_id, is_read);
                // Paced requests can end every pass at the same address, so it begins the next one.
                if !is_read && place > 0 && deadline.is_expired(clock) {
                    states.turns.lock().insert(entry.address_id, number - 1);
                }
            }
            Err(error) if is_answer(&error) => {
                failure.get_or_insert(error);
            }
            Err(error) => return Err(error),
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    let tip = match tip {
        Some((tip, _)) => tip,
        None => client.tip().await?,
    };
    let is_complete = watched.iter().all(|entry| states.is_read(entry.address_id));
    Ok(ChainSyncProgress::at_tip(CHAIN, tip, is_complete))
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
        cursor.drop_false_head(Stream::Wallet, head.lt);
        cursor.mark_seen(
            tip,
            account,
            self.clock,
            self.states.uncut.lock().entry((entry.address_id, None)).or_default(),
        );
        let is_resolved = self.find_jettons(&mut cursor, tip).await?;
        // Before any row goes out, so a pass cut short still says which tokens it read with.
        self.states.advance(entry.address_id, &cursor).await?;
        let jetton_wallets = cursor.jetton_wallets();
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
        for index in turns(cursor.jettons.len(), self.number) {
            if self.deadline.is_expired(self.clock) {
                is_read &= self.states.is_read(entry.address_id);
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

    async fn find_jettons(&self, cursor: &mut Cursor, tip: u64) -> Result<bool, TonError> {
        let address_id = self.entry.address_id;
        let mut is_resolved = true;
        for token in self.states.tokens() {
            let is_known = cursor.jettons.iter().any(|known| known.token == token);
            let is_late = self.deadline.is_expired(self.clock);
            if is_late && !is_known {
                return Ok(false);
            }
            // The wallet of an added jetton is a single node's word, so each session asks again.
            let should_ask = !is_late && self.states.ask_once(address_id, token);
            if is_known && !should_ask {
                continue;
            }
            match self.learn(cursor, token, tip).await {
                // Saved one by one, since the pass can end before the last.
                Ok(()) => self.states.advance(address_id, cursor).await?,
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

    async fn learn(&self, cursor: &mut Cursor, token: Token, tip: u64) -> Result<(), TonError> {
        let owner = &self.entry.address;
        let wallet = self.client.jetton_wallet_address(token, owner, tip).await?;
        if cursor.has_wallet(token, &wallet) {
            return Ok(());
        }
        let answered = match token {
            Token::Listed(_) => None,
            Token::Custom(_) => {
                match self.client.jetton_balance(&wallet, owner, token, tip).await {
                    Ok(balance) => Some(balance),
                    // Nor does a wallet that isn't deployed yet answer.
                    Err(error) if is_refusal(token, &error) => None,
                    Err(error) => return Err(error),
                }
            }
        };
        self.states.ask_again(self.entry.address_id, token);
        cursor.learn(token, wallet, answered);
        Ok(())
    }

    async fn sync_wallet(
        &self,
        reader: &Reader<'_>,
        cursor: &mut Cursor,
        account: &Account,
    ) -> Result<bool, TonError> {
        let head = &account.last_transaction_id;
        let address_id = self.entry.address_id;
        // The walk reaches back to this lt to see the sent payment settle.
        let sent = self.states.sends.at(address_id).pop().filter(HeldSend::is_sent);
        let floor = sent.map(|held| held.payment.before_lt);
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
                reading.records.extend(reader.settle(&mut cursor.returns));
            } else if let Some(utime) = gap_utime {
                reading.records.extend(reader.expire(utime, &mut cursor.returns));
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

    /// Call once the history shows that the payment did not land by `account`'s block.
    async fn follow_up(&self, account: &Account) -> Result<(), TonError> {
        let address_id = self.entry.address_id;
        let Some(HeldSend { payment, stage }) = self.states.sends.followed_at(address_id).pop()
        else {
            return Ok(());
        };
        // Another app with the same key can have used the number, but only in a later transaction.
        let is_seqno_used = account.last_transaction_id.lt > payment.before_lt
            && account
                .sequence(&payment.pubkey, payment.version)
                .is_ok_and(|sequence| sequence.next_seqno > payment.seqno);
        let is_dead = is_seqno_used || account.sync_utime > payment.valid_until;
        let SendStage::Sent(signed) = stage else {
            self.states.sends.release_unsent(|held| is_dead && held.payment == payment);
            return Ok(());
        };
        let (outcome, fee) = if is_dead {
            // A message that never executes charges no fee.
            (TxOutcome::Failed, Amount::ZERO)
        } else {
            // The app can have stopped before it recorded the payment.
            (TxOutcome::Unknown, Amount::from(payment.cost_nanogram()))
        };
        let record = TxRecord::builder(
            payment.asset(),
            address_id,
            signed.txid.clone(),
            TxDirection::Outgoing,
            payment.amount(),
        )
        .counterparty(&payment.to)
        .outcome(outcome)
        .fee(fee)
        .build();
        self.events.emit(WalletEvent::TxDetected(record)).await;
        if is_dead {
            self.states.sends.settle(&signed.txid).await?;
        } else {
            let _ = self.client.broadcast(&signed.raw).await;
        }
        Ok(())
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
        let jetton = &cursor.jettons[index];
        let token = jetton.token;
        let wallet = jetton.wallet.clone();
        let account = self.client.account(&wallet, tip).await?;
        let head = &account.last_transaction_id;
        let seen = jetton.seen();
        if seen.is_newer_than(tip, head.lt, account.sync_utime) {
            return Ok(self.states.is_read(self.entry.address_id));
        }
        cursor.drop_false_head(Stream::Jetton(index), head.lt);
        let jetton = &mut cursor.jettons[index];
        let has_new_balance = match account.state {
            AccountState::Active if jetton.is_confirmed_at(head.lt) => false,
            AccountState::Uninitialized if jetton.is_empty_at(head.lt) => false,
            AccountState::Frozen => false,
            AccountState::Active => {
                let owner = &self.entry.address;
                match self.client.jetton_balance(&wallet, owner, token, tip).await {
                    Ok(balance) => {
                        cursor.confirm(index, balance, head.lt);
                        true
                    }
                    Err(error) => {
                        // The master may have named someone else's wallet.
                        self.states.ask_again(self.entry.address_id, token);
                        return Err(error);
                    }
                }
            }
            AccountState::Uninitialized => {
                jetton.empty(head.lt);
                true
            }
        };
        let jetton = &mut cursor.jettons[index];
        jetton.mark_seen(
            seen,
            tip,
            &account,
            self.clock,
            self.states.uncut.lock().entry((self.entry.address_id, Some(token))).or_default(),
        );
        let is_recognized = jetton.is_recognized();
        // The tokens of a payment leave this wallet some blocks after the payment leaves the owner.
        if !self.has_send {
            let is_active = account.state == AccountState::Active;
            let holding = Holding {
                wallet,
                code: account.code.clone(),
                lt: head.lt,
                balance: if is_active { jetton.balance() } else { Amount::ZERO },
                read_at: self.read_at,
            };
            self.states.keep_holding(self.entry.address_id, token, holding);
        }
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
            self.entry.address_id,
            AssetId::Token(token),
            jetton.balance(),
        )));
        // Otherwise at most the time it was seen has changed, which the end of the pass stores.
        if has_new_balance {
            self.states.advance(self.entry.address_id, cursor).await?;
        }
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
            Stream::Jetton(index) => Some(cursor.jettons[index].jetton_wallet()),
        };
        // Only the end of a jetton send needs it, and it would change the cursor in every pass.
        let head_utime = match &jetton_wallet {
            Some(wallet) if cursor.returns.has_send_of(wallet.token) => reader.sync_utime,
            Some(_) | None => 0,
        };
        let mut failure = None;
        let mut has_read_page = false;
        cursor.walk_mut(stream).begin(head, floor);
        for _ in 0..PAGES_PER_PASS {
            cursor.walk_mut(stream).mark_head(head.lt, head_utime);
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
                    has_read_page = true;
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
        if let Some(error) = failure {
            return Err(error);
        }
        let walk = cursor.walk_mut(stream);
        if has_read_page && walk.unread().is_some() {
            self.states.is_behind.store(true, Ordering::Release);
        }
        Ok(walk.is_at(head.lt))
    }

    async fn read_page(
        &self,
        reader: &Reader<'_>,
        jetton_wallet: Option<&JettonWallet>,
        position: Position,
        stop_lt: u64,
        returns: &mut Returns,
    ) -> Result<(Position, u32), TonError> {
        let address = jetton_wallet.map_or(&self.entry.address, |wallet| &wallet.address);
        let rows = self.client.transactions(address, &position, stop_lt).await?;
        let mut expected = position;
        let mut last_utime = reader.sync_utime;
        for row in rows {
            if row.transaction_id != expected {
                return Err(TonError::Protocol);
            }
            let tx = row.read(address)?;
            let txid = TxId::new(CHAIN, &tx.txid);
            let (mut reading, landed) = match jetton_wallet {
                None => (reader.wallet_tx(&tx, returns)?, self.states.sends.find(&txid)),
                Some(wallet) => (reader.jetton_tx(&tx, wallet, returns)?, None),
            };
            // A jetton payment reads as Gram alone when it failed before the transfer left, or when
            // the user removed the jetton. The Gram record carries the fee.
            let records = &mut reading.records;
            if let Some(HeldSend { payment, .. }) = &landed
                && records.iter().all(|record| record.asset != payment.asset())
                && let Some(gram) = records.iter().find(|record| record.txid.value() == tx.txid)
            {
                let mut record = gram.clone();
                record.asset = payment.asset();
                record.amount =
                    if gram.outcome == TxOutcome::Failed { Amount::ZERO } else { payment.amount() };
                record.fee = None;
                record.is_whole = true;
                record.counterparty = Some(payment.to.clone());
                records.push(record);
            }
            self.report(reading).await;
            if let Some(HeldSend { payment, .. }) = landed {
                // Before the send is let go, since a quote can read the jetton wallet right after.
                if let AssetId::Token(token) = payment.asset() {
                    self.states.mark_paid(self.entry.address_id, token, tx.lt);
                }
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
