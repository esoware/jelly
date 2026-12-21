use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, Token,
    TxDirection, TxId, TxOutcome, TxRecord, TxRetraction, WalletEvent,
};

use crate::client::{AccountState, Position, TonClient};
use crate::config::CHAIN;
use crate::cursor::{Cursor, Stream};
use crate::error::TonError;
use crate::history::Reader;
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

/// A contract the user added can answer anything, so it stops only its own reads.
const fn is_refusal(token: Token, error: &TonError) -> bool {
    matches!(token, Token::Custom(_)) && matches!(error, TonError::MethodFailed)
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
            match self.client.jetton_wallet_address(token, &entry.address, Some(tip)).await {
                Ok(wallet) => {
                    cursor.learn(token, &wallet);
                    self.states.advance(entry.address_id, &cursor).await?;
                }
                Err(error) => {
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
        }
        // The wallet walk recognizes a jetton transfer only by its jetton wallet, so every one
        // must be known first.
        if !is_resolved {
            return Ok(false);
        }
        let jetton_wallets = cursor.jetton_wallets()?;
        let reader = Reader {
            address_id: entry.address_id,
            owner: &entry.address,
            jetton_wallets: &jetton_wallets,
            tip,
            sync_utime: account.sync_utime,
        };
        let floor = self.states.sent_floor(entry.address_id);
        if !self
            .walk(&reader, &mut cursor, Stream::Wallet, &account.last_transaction_id, floor)
            .await?
        {
            return Ok(false);
        }
        for record in reader.settle(&mut cursor.returns)? {
            self.events.emit(WalletEvent::TxDetected(record)).await;
        }
        self.states.advance(entry.address_id, &cursor).await?;
        self.follow_up(account.sync_utime).await?;
        let mut is_read = true;
        for index in turns(cursor.jettons.len(), self.number) {
            if self.deadline.is_expired(self.clock) {
                return Ok(false);
            }
            let token = cursor.jettons[index].token;
            match self.sync_jetton(&reader, &mut cursor, index, tip).await {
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

    async fn sync_jetton(
        &self,
        reader: &Reader<'_>,
        cursor: &mut Cursor,
        index: usize,
        tip: u64,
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
                jetton.confirm(balance, head_lt);
            }
            AccountState::Uninitialized => jetton.empty(head_lt),
            AccountState::Frozen => {}
        }
        self.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
            address_id: self.entry.address_id,
            asset: AssetId::Token(jetton.token),
            balance: jetton.balance(),
        }));
        self.states.advance(self.entry.address_id, cursor).await?;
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
        let address = jetton_wallet.as_ref().map_or(&self.entry.address, |wallet| &wallet.address);
        cursor.walk_mut(stream).begin(head, floor);
        for _ in 0..PAGES_PER_PASS {
            if self.deadline.is_expired(self.clock) {
                break;
            }
            let Some(position) = cursor.walk_mut(stream).take_next() else {
                break;
            };
            let rows = self.client.transactions(address, &position).await?;
            let stop_lt = cursor.walk_mut(stream).stop_lt();
            let mut expected = position;
            for row in rows {
                if row.transaction_id != expected {
                    return Err(TonError::Protocol);
                }
                let tx = row.read(address)?;
                let records = match jetton_wallet {
                    None => reader.wallet_tx(&tx, &mut cursor.returns)?,
                    Some(ref wallet) => reader.jetton_tx(&tx, wallet, &mut cursor.returns)?,
                };
                // The wallet's own transaction that yields no Gram record only carried a jetton.
                let is_retracted = jetton_wallet.is_none()
                    && !records.iter().any(|record| {
                        record.asset == AssetId::Native(CHAIN) && record.txid.value() == tx.txid
                    });
                for record in records {
                    let should_settle = jetton_wallet.is_none()
                        && self.states.is_settled_by(self.entry.address_id, record.txid.value());
                    self.events.emit(WalletEvent::TxDetected(record)).await;
                    if should_settle {
                        self.states.settle(self.entry.address_id).await?;
                    }
                }
                if is_retracted {
                    let txid = TxId::new(CHAIN, &tx.txid);
                    let retraction = TxRetraction { address_id: self.entry.address_id, txid };
                    self.events.emit(WalletEvent::TxRetracted(retraction)).await;
                }
                expected = tx.previous;
                if expected.lt <= stop_lt {
                    break;
                }
            }
            cursor.walk_mut(stream).mark_read(expected);
            self.states.advance(self.entry.address_id, cursor).await?;
        }
        Ok(cursor.walk_mut(stream).is_at(head.lt))
    }
}
