use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, Clock, Deadline, EventSink, TxDirection,
    TxId, TxOutcome, TxRecord, WalletEvent,
};

use crate::client::{AccountState, Position, TonClient};
use crate::config::CHAIN;
use crate::cursor::{Cursor, JettonCursor, Stream};
use crate::error::TonError;
use crate::history::Reader;
use crate::jetton::JETTONS;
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
    let mut is_complete = true;
    for entry in watched {
        if deadline.is_expired(clock) {
            is_complete = false;
            break;
        }
        let pass = Pass { client, states, entry, clock, deadline, events };
        if !pass.sync_address(tip).await? {
            is_complete = false;
        }
    }
    Ok(ChainSyncProgress {
        chain: CHAIN,
        synced_height: is_complete.then_some(tip),
        tip_height: Some(tip),
        is_history_complete: is_complete,
    })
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
        for jetton in JETTONS {
            if cursor.jettons.iter().any(|known| known.token == jetton.token) {
                continue;
            }
            match self.client.jetton_wallet_address(jetton.token, &entry.address, Some(tip)).await {
                Ok(wallet) => {
                    cursor.jettons.push(JettonCursor::named(jetton.token, &wallet));
                    self.states.advance(entry.address_id, &cursor).await?;
                }
                Err(error) => {
                    tracing::warn!(
                        target: TARGET,
                        token = jetton.token.as_str(),
                        %error,
                        "a jetton wallet lookup failed"
                    );
                    is_resolved = false;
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
        for index in 0..cursor.jettons.len() {
            if self.deadline.is_expired(self.clock) {
                return Ok(false);
            }
            if !self.sync_jetton(&reader, &mut cursor, index, tip).await? {
                is_read = false;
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
                for record in records {
                    let should_settle = jetton_wallet.is_none()
                        && self.states.is_settled_by(self.entry.address_id, record.txid.value());
                    self.events.emit(WalletEvent::TxDetected(record)).await;
                    if should_settle {
                        self.states.settle(self.entry.address_id).await?;
                    }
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
