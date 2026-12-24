use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, FailureKind,
    Token, TxDirection, TxId, TxOutcome, TxRecord, WalletEvent,
};
use jelly_net::NetError;

use crate::client::{AccountState, Position, TonClient};
use crate::config::CHAIN;
use crate::cursor::{Cursor, Stream};
use crate::error::TonError;
use crate::history::{JettonWallet, Reader, Reading, Returns};
use crate::pending::{Pending, Stage};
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
}

pub(crate) async fn run(
    client: &TonClient,
    states: &States,
    watched: &[Watched],
    clock: &dyn Clock,
    deadline: Deadline,
    events: &dyn EventSink,
) -> Result<ChainSyncProgress, TonError> {
    states.ensure_readable()?;
    let tip = client.tip().await?;
    let number = states.begin_pass();
    for index in turns(watched.len(), number) {
        if deadline.is_expired(clock) {
            break;
        }
        let entry = &watched[index];
        let pass = Pass { client, states, entry, clock, deadline, events, number };
        let is_read = pass.sync_address(tip).await?;
        states.mark_read(entry.address_id, is_read);
    }
    let is_complete = watched.iter().all(|entry| states.is_read(entry.address_id));
    Ok(ChainSyncProgress::at_tip(CHAIN, tip, is_complete))
}

/// A contract the user added can answer anything, even what a node fails to pass on, so it stops
/// only its own reads.
fn is_refusal(token: Token, error: &TonError) -> bool {
    let is_answer = match error {
        TonError::Net(NetError::AllFailed { attempts, .. }) => attempts.iter().any(|attempt| {
            !attempt.kind.is_unreachable() && attempt.kind != FailureKind::RateLimited
        }),
        TonError::Protocol | TonError::MethodFailed | TonError::Cell(_) | TonError::Message(_) => {
            true
        }
        TonError::Net(_)
        | TonError::Invalid(_)
        | TonError::Busy
        | TonError::Funds { .. }
        | TonError::Key(_)
        | TonError::Storage(_)
        | TonError::Clock(_)
        | TonError::Internal(_) => false,
    };
    matches!(token, Token::Custom(_)) && is_answer
}

fn turns(count: usize, start: usize) -> impl Iterator<Item = usize> {
    (0..count).map(move |offset| (start % count + offset) % count)
}

impl Pass<'_> {
    async fn sync_address(&self, tip: u64) -> Result<bool, TonError> {
        let entry = self.entry;
        let account = self.client.account(&entry.address, tip).await?;
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: entry.address_id,
            asset: AssetId::Native(CHAIN),
            balance: Amount::from(account.balance_nanogram()?),
        }));
        let mut cursor = self.states.cursor(entry.address_id).await?;
        let mut is_resolved = true;
        for token in self.states.tokens() {
            if cursor.jettons.iter().any(|known| known.token == token) {
                continue;
            }
            if let Err(error) = self.learn(&mut cursor, token, tip).await {
                tracing::warn!(
                    target: TARGET,
                    contract = token.contract(),
                    %error,
                    "a jetton wallet lookup failed"
                );
                if !is_refusal(token, &error) {
                    is_resolved = false;
                }
            }
        }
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
        let floor = self.states.sent_floor(entry.address_id);
        // The wallet walk recognizes a jetton transfer only by its jetton wallet, so every one
        // must be known first.
        let is_wallet_read = is_resolved
            && self
                .walk(&reader, &mut cursor, Stream::Wallet, &account.last_transaction_id, floor)
                .await?;
        if is_wallet_read {
            for record in reader.settle(&mut cursor.returns)? {
                self.events.emit(WalletEvent::TxDetected(record)).await;
            }
            self.states.advance(entry.address_id, &cursor).await?;
        }
        if is_wallet_read
            || (is_resolved && self.walk_to_payment(&reader, &account.last_transaction_id).await?)
        {
            self.follow_up(account.sync_utime).await?;
        }
        let wallet_head_lt = is_resolved.then_some(account.last_transaction_id.lt);
        let mut is_read = is_wallet_read;
        for index in turns(cursor.jettons.len(), self.number) {
            if self.deadline.is_expired(self.clock) {
                return Ok(false);
            }
            let token = cursor.jettons[index].token;
            match self.sync_jetton(&reader, &mut cursor, index, tip, wallet_head_lt).await {
                Ok(is_current) => is_read &= is_current,
                Err(error) if is_refusal(token, &error) => tracing::warn!(
                    target: TARGET,
                    contract = token.contract(),
                    %error,
                    "a jetton wallet could not be read"
                ),
                Err(error) => return Err(error),
            }
        }
        Ok(is_read)
    }

    async fn learn(&self, cursor: &mut Cursor, token: Token, tip: u64) -> Result<(), TonError> {
        let owner = &self.entry.address;
        let wallet = self.client.jetton_wallet_address(token, owner, Some(tip)).await?;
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
        cursor.learn(token, &wallet, answered);
        Ok(())
    }

    /// A long walk takes many passes and keeps the head it began at, so what happened to a sent
    /// payment is read from the current head instead. Says whether the read got back to it.
    async fn walk_to_payment(
        &self,
        reader: &Reader<'_>,
        head: &Position,
    ) -> Result<bool, TonError> {
        let Some(before_lt) = self.states.sent_floor(self.entry.address_id) else {
            return Ok(true);
        };
        let mut position = head.clone();
        let mut returns = Returns::default();
        for _ in 0..PAGES_PER_PASS {
            if position.lt <= before_lt || self.deadline.is_expired(self.clock) {
                break;
            }
            position = self.read_page(reader, None, position, before_lt, &mut returns).await?;
        }
        Ok(position.lt <= before_lt)
    }

    async fn follow_up(&self, sync_utime: u32) -> Result<(), TonError> {
        let address_id = self.entry.address_id;
        let Some(Pending { payment, stage }) = self.states.held(address_id) else {
            return Ok(());
        };
        if sync_utime > payment.valid_until {
            if let Stage::Sent(signed) = &stage {
                // An expired external message never executed, so it charged no fee.
                let record = TxRecord::builder(
                    payment.asset(),
                    address_id,
                    TxId::new(CHAIN, &signed.hash),
                    TxDirection::Outgoing,
                    Amount::ZERO,
                )
                .counterparty(&payment.to)
                .outcome(TxOutcome::Failed)
                .fee(Amount::ZERO)
                .build();
                self.events.emit(WalletEvent::TxDetected(record)).await;
            }
            self.states.settle(address_id).await?;
        } else if let Stage::Sent(signed) = &stage {
            self.states.persist_sent(address_id, &payment, signed).await?;
            let _ = self.client.broadcast(&signed.boc).await;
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
        tip: u64,
        wallet_head_lt: Option<u64>,
    ) -> Result<bool, TonError> {
        let jetton = &mut cursor.jettons[index];
        let wallet = jetton.address()?;
        let account = self.client.account(&wallet, tip).await?;
        let head_lt = account.last_transaction_id.lt;
        match account.state {
            AccountState::Active if jetton.is_confirmed_at(head_lt) => {}
            AccountState::Active => {
                let balance = self
                    .client
                    .jetton_balance(&wallet, &self.entry.address, jetton.token, tip)
                    .await?;
                cursor.confirm(index, balance, head_lt);
            }
            AccountState::Uninitialized => jetton.empty(head_lt),
            AccountState::Frozen => {}
        }
        let jetton = &cursor.jettons[index];
        let is_recognized = jetton.is_recognized();
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: self.entry.address_id,
            asset: AssetId::Token(jetton.token),
            balance: jetton.balance(),
        }));
        self.states.advance(self.entry.address_id, cursor).await?;
        // Confirming a jetton can start the wallet walk over.
        let is_wallet_read =
            wallet_head_lt.is_some_and(|head_lt| cursor.walk_mut(Stream::Wallet).is_at(head_lt));
        if !is_wallet_read || !is_recognized {
            return Ok(is_wallet_read);
        }
        self.walk(reader, cursor, Stream::Jetton(index), &account.last_transaction_id, None).await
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
        cursor.walk_mut(stream).begin(head, floor);
        for _ in 0..PAGES_PER_PASS {
            if self.deadline.is_expired(self.clock) {
                break;
            }
            let Some(position) = cursor.walk_mut(stream).position() else {
                break;
            };
            let stop_lt = cursor.walk_mut(stream).stop_lt();
            let wallet = jetton_wallet.as_ref();
            let previous =
                self.read_page(reader, wallet, position, stop_lt, &mut cursor.returns).await?;
            cursor.walk_mut(stream).mark_read(previous);
            self.states.advance(self.entry.address_id, cursor).await?;
        }
        Ok(cursor.walk_mut(stream).is_at(head.lt))
    }

    /// Returns where the next page starts.
    async fn read_page(
        &self,
        reader: &Reader<'_>,
        jetton_wallet: Option<&JettonWallet>,
        position: Position,
        stop_lt: u64,
        returns: &mut Returns,
    ) -> Result<Position, TonError> {
        let address_id = self.entry.address_id;
        let address = jetton_wallet.map_or(&self.entry.address, |wallet| &wallet.address);
        let rows = self.client.transactions(address, &position).await?;
        let mut expected = position;
        for row in rows {
            if row.transaction_id != expected {
                return Err(TonError::Protocol);
            }
            let tx = row.read(address)?;
            let (Reading { mut records, retractions }, landed) = match jetton_wallet {
                None => {
                    (reader.wallet_tx(&tx, returns)?, self.states.sent_as(address_id, &tx.txid))
                }
                Some(wallet) => (reader.jetton_tx(&tx, wallet, returns)?, None),
            };
            // A jetton payment reads as Gram alone when it failed before the transfer left, or when
            // the user removed the jetton. The Gram record carries the fee.
            if let Some(payment) = &landed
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
            for record in records {
                self.events.emit(WalletEvent::TxDetected(record)).await;
            }
            for retraction in retractions {
                self.events.emit(WalletEvent::TxRetracted(retraction)).await;
            }
            if landed.is_some() {
                self.states.settle(address_id).await?;
            }
            expected = tx.previous;
            if expected.lt <= stop_lt {
                break;
            }
        }
        Ok(expected)
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, CustomToken, EndpointAttempt, TokenId, test_util::endpoint};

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
