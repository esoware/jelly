use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::Ordering;

use bitcoin::{OutPoint, Txid};
use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainSyncProgress, CursorBytes, CursorScope, Deadline,
    EventSink, HeldReason, HeldSend, WalletEvent,
};

use crate::adapter::UtxoAdapter;
use crate::adapter::client::Horizon;
use crate::adapter::state::ChainState;
use crate::adapter::watched::Watched;
use crate::cursor::SyncCursor;
use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::pass::{
    self, AddressPass, Blame, CONFIRMATION_WATCH_DEPTH, Failed, Fetched, Round, Snapshot,
    WatchedScript,
};
use crate::sent::SentTx;
use crate::utxo::{Utxo, sum};

const TARGET: &str = "jelly::utxo::sync";

/// The history one round decodes before it saves. A first sync of a busy address takes many.
const ROUND_TXS: usize = 400;

/// What one round holds in memory, give or take a chunk. A server can serve transactions of any
/// size as fast as the line allows.
const ROUND_BYTES: usize = 64 * 1024 * 1024;

const TX_CHUNK: usize = 100;
const BLOCK_CHUNK: usize = 100;

impl UtxoAdapter {
    /// Never advances a cursor past records that haven't been emitted.
    ///
    /// Each round saves what it decoded, so a pass that runs out of time, or a restart, goes on
    /// from there. `None` is a pass whose time ran out before it fetched or decoded anything.
    pub(super) async fn run_pass(
        &self,
        watched: &[Watched],
        fetched: &mut Fetched,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<Option<ChainSyncProgress>, UtxoError> {
        let params = &self.params;
        let mut stored = self.load_cursors(watched).await?;
        let mut scripts: Vec<WatchedScript<'_>> = {
            let state = self.state.read();
            watched
                .iter()
                .map(|entry| WatchedScript {
                    address_id: entry.address_id,
                    script: &entry.script,
                    cursor: stored.remove(&entry.address_id),
                    has_listed_coins: state.has_listed_coins(entry.address_id),
                })
                .collect()
        };
        let mut followed = self.follow(&mut scripts);
        let mined = scripts
            .iter()
            .filter_map(|entry| entry.cursor.as_ref())
            .flat_map(SyncCursor::mined)
            .map(|(_, height)| height)
            .max();
        let horizon = self.horizon(mined);
        let mut snapshot = self.client.snapshot(&scripts, horizon, fetched).await?;
        snapshot.forget_reshared(&mut scripts);
        for sent in followed.iter().filter(|sent| !snapshot.lists(&sent.txid())) {
            // The app may have closed before the engine recorded it.
            events.emit(WalletEvent::TxDetected(sent.record())).await;
        }
        let is_late = deadline.is_expired(self.clock.as_ref());
        loop {
            let mut round = snapshot.next_round(params, &scripts, fetched, ROUND_TXS);
            if !self.fetch_round(&mut snapshot, &mut scripts, &mut round, fetched, deadline).await?
            {
                self.is_behind.store(!is_late, Ordering::Release);
                let tip = u64::from(snapshot.tip.height);
                return Ok((!is_late).then(|| ChainSyncProgress::at_tip(params.chain, tip, false)));
            }
            let unread = fetched.unread(&round);
            let withheld = round.withheld(&unread);
            if !withheld.is_empty() {
                self.client.demote(&snapshot.server);
                snapshot.refuse_listing(&withheld, &mut scripts);
            }
            round.leave_out(&unread);
            let outcome = pass::reconcile(params, &scripts, &mut snapshot, &round, fetched, events);
            for Failed { txid, servers, blame } in &outcome.failed {
                tracing::warn!(
                    target: TARGET,
                    chain = params.chain.as_str(),
                    %txid,
                    "a transaction the server listed spends the wallet's coins without its signature"
                );
                match blame {
                    Blame::Servers => servers.iter().for_each(|server| self.client.demote(server)),
                    Blame::Unclear => servers.iter().for_each(|server| self.client.suspect(server)),
                    Blame::Nobody => {}
                }
            }

            let progress = outcome.progress(params);
            let is_caught_up = outcome.is_caught_up;
            let live = outcome.live_outpoints();
            fetched.keep_later(&round, outcome.decoded);
            let mut state = ChainState::at_tip(outcome.tip_height, fetched.decoded.clone());
            for pass in outcome.addresses {
                let entry = &mut scripts[pass.index];
                let history = &snapshot.histories[pass.index];
                for refused in &pass.refused {
                    tracing::warn!(
                        target: TARGET,
                        chain = params.chain.as_str(),
                        address_id = pass.address_id,
                        detail = %refused,
                        "an unspent entry the server listed was dropped"
                    );
                }
                let balance = self.balance(&pass, snapshot.tip.height);
                publish(params, events, &pass, balance).await;
                if entry.cursor.as_ref() != Some(&pass.cursor) {
                    self.store_cursor(pass.address_id, &pass.cursor).await?;
                }
                state.record(pass.address_id, pass.coins, history, pass.has_listed_coins);
                state.remember(pass.cursor.pending());
                entry.cursor = Some(pass.cursor);
                entry.has_listed_coins = pass.has_listed_coins;
            }
            let ended: Vec<SentTx> = followed
                .extract_if(.., |sent| {
                    let txid = sent.txid();
                    !state.unsettled().contains(&txid)
                        || state.confirmations(&txid) >= CONFIRMATION_WATCH_DEPTH
                })
                .collect();
            {
                // Both at once, or a build could read a spent coin whose claim is already gone.
                let mut published = self.state.write();
                state.go_on_from(&published, self.unseen_at());
                *published = state;
                self.claims.retain_live(&live, |txid| {
                    snapshot.has_failed(txid)
                        || match published.unsettled().get(txid) {
                            Some(known) => known.is_new(),
                            // It was sent after this pass began.
                            None => {
                                ended.iter().all(|sent| sent.txid() != *txid)
                                    && self.sends.is_sent(&params.txid(*txid))
                            }
                        }
                });
            }
            for sent in ended {
                self.sends.settle(&params.txid(sent.txid())).await?;
            }
            if is_caught_up || deadline.is_expired(self.clock.as_ref()) {
                self.is_behind.store(!is_caught_up, Ordering::Release);
                return Ok(Some(progress));
            }
        }
    }

    fn balance(&self, pass: &AddressPass, tip_height: u32) -> BalanceUpdate {
        let taken: BTreeSet<OutPoint> =
            self.sent().flat_map(|sent| sent.pending().spends).collect();
        let mut held: BTreeMap<HeldReason, Amount> = BTreeMap::new();
        for coin in &pass.coins {
            let reason = if coin.has_tokens() {
                HeldReason::WithTokens
            } else if coin.blocks_to_maturity(&self.params, tip_height) > 0 {
                HeldReason::Maturing
            } else if taken.contains(&coin.outpoint()) {
                HeldReason::Sending
            } else if !coin.is_trusted() {
                HeldReason::Confirming
            } else {
                continue;
            };
            let total = held.entry(reason).or_default();
            *total = sum([*total, coin.value()]);
        }
        let asset = AssetId::Native(self.params.chain);
        let balance = BalanceUpdate::new(pass.address_id, asset, Utxo::total(&pass.coins));
        held.into_iter().fold(balance, |balance, (reason, amount)| balance.holding(reason, amount))
    }

    /// Has the cursors remember what the wallet sent, so a pass follows it before any server lists
    /// it.
    fn follow(&self, scripts: &mut [WatchedScript<'_>]) -> Vec<SentTx> {
        let mut followed: Vec<SentTx> = Vec::new();
        for entry in scripts {
            let Some(cursor) = &mut entry.cursor else { continue };
            let held = self.sends.followed_at(entry.address_id).into_iter();
            for HeldSend { payment, .. } in held.filter(HeldSend::is_sent) {
                cursor.remember(payment.pending());
                if !followed.contains(&payment) {
                    followed.push(payment);
                }
            }
        }
        followed
    }

    pub(super) fn horizon(&self, mined: Option<u32>) -> Horizon {
        // Two servers a block apart are both current.
        let last_tip = self.state.read().tip().map(|tip| tip.saturating_sub(1));
        Horizon {
            highest_seen: last_tip.max(mined).unwrap_or(0),
            now_unix_seconds: self.clock.now_secs().ok(),
            block_interval_seconds: self.params.block_interval_seconds,
        }
    }

    /// False when time ran out first. What it did fetch stays in `fetched`.
    ///
    /// Puts off the rest of a round whose transactions take too much memory.
    async fn fetch_round(
        &self,
        snapshot: &mut Snapshot,
        scripts: &mut [WatchedScript<'_>],
        round: &mut Round,
        fetched: &mut Fetched,
        deadline: Deadline,
    ) -> Result<bool, UtxoError> {
        for chunk in fetched.missing(round).chunks(TX_CHUNK) {
            if deadline.is_expired(self.clock.as_ref()) {
                return Ok(false);
            }
            self.client.fetch_txs(chunk, fetched).await?;
            if fetched.is_full(ROUND_BYTES) {
                round.put_off(fetched);
                break;
            }
        }
        for chunk in fetched.missing_blocks(round).chunks(BLOCK_CHUNK) {
            if deadline.is_expired(self.clock.as_ref()) {
                return Ok(false);
            }
            self.client.fetch_blocks(chunk, fetched).await?;
        }
        let unproven = fetched.unproven(&self.params, round);
        if !unproven.is_empty() {
            self.client.demote(&snapshot.server);
            snapshot.unmine(&unproven, scripts);
            round.unmine(&unproven);
        }
        let mut asked: BTreeSet<Txid> = BTreeSet::new();
        loop {
            let parents = fetched.missing_parents(&self.params, round);
            let parents: Vec<Txid> = parents.difference(&asked).copied().collect();
            if parents.is_empty() {
                break;
            }
            for chunk in parents.chunks(TX_CHUNK) {
                if deadline.is_expired(self.clock.as_ref()) {
                    return Ok(false);
                }
                self.client.fetch_txs(chunk, fetched).await?;
                fetched.shrink(round, ROUND_BYTES);
            }
            asked.extend(parents);
        }
        Ok(true)
    }

    /// A cursor that doesn't decode is [`UtxoError::UnreadableState`], not a missing one,
    /// since its pending bookkeeping can't be rebuilt from history.
    pub(super) async fn load_cursors<'a>(
        &self,
        watched: impl IntoIterator<Item = &'a Watched>,
    ) -> Result<HashMap<i64, SyncCursor>, UtxoError> {
        let scopes: Vec<CursorScope> =
            watched.into_iter().map(|entry| CursorScope::Address(entry.address_id)).collect();
        if scopes.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self
            .cursors
            .load_scans(&scopes, &[self.params.scan_stream])
            .await
            .map_err(UtxoError::Cursor)?;
        rows.into_iter()
            .map(|row| {
                row.scope
                    .address_id()
                    .zip(row.cursor.with_bytes(SyncCursor::decode))
                    .ok_or(UtxoError::UnreadableState)
            })
            .collect()
    }

    pub(super) async fn store_cursor(
        &self,
        address_id: i64,
        cursor: &SyncCursor,
    ) -> Result<(), UtxoError> {
        self.cursors
            .advance(
                CursorScope::Address(address_id),
                self.params.scan_stream,
                CursorBytes::new(cursor.encode()),
            )
            .await
            .map_err(UtxoError::Cursor)
    }
}

/// Records go before the balance, the order the pump expects.
///
/// An unchanged address still reports its balance, since `try_emit` may have dropped
/// the last one.
async fn publish(
    params: &UtxoParams,
    events: &dyn EventSink,
    pass: &AddressPass,
    balance: BalanceUpdate,
) {
    // A record without a height leaves the one its row holds, so this goes before a settled one.
    for txid in &pass.dropped {
        events.emit(WalletEvent::TxDropped(params.txid(*txid))).await;
    }
    for record in &pass.records {
        events.emit(WalletEvent::TxDetected(record.clone())).await;
        if record.confirmations > 0 && record.confirmations <= CONFIRMATION_WATCH_DEPTH {
            events.emit(WalletEvent::TxConfirmed(record.txid.clone())).await;
        }
    }
    events.try_emit(WalletEvent::BalanceChanged(balance));
}
