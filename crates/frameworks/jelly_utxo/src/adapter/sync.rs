use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;

use bitcoin::{OutPoint, Script};
use jelly_core::{
    AssetId, BalanceUpdate, ChainSyncProgress, CursorBytes, CursorScope, Deadline, EventSink,
    HeldReason, HeldSend, TxOutcome, WalletEvent,
};

use crate::adapter::UtxoAdapter;
use crate::adapter::client::Horizon;
use crate::adapter::state::ChainState;
use crate::adapter::watched::Watched;
use crate::cursor::SyncCursor;
use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::pass::{
    self, AddressPass, CONFIRMATION_WATCH_DEPTH, Fetched, Round, Snapshot, WatchedScript,
};
use crate::prevout::PrevoutMap;
use crate::record::{Viewpoint, tx_record};
use crate::sent::SentTx;
use crate::utxo::{Utxo, sum};

const TARGET: &str = "jelly::utxo::sync";

/// The history one round decodes before it saves. A first sync of a busy address takes many.
const ROUND_TXS: usize = 400;

const TX_CHUNK: usize = 100;
const HEADER_CHUNK: usize = 200;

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
        let mut scripts: Vec<WatchedScript<'_>> = watched
            .iter()
            .map(|entry| WatchedScript {
                address_id: entry.address_id,
                script: &entry.script,
                cursor: stored.remove(&entry.address_id),
                has_listed_coins: self.state.read().has_listed_coins(entry.address_id),
            })
            .collect();
        let followed = self.follow(&mut scripts);
        // Two servers a block apart are both current.
        let last_tip = self.state.read().tip().map(|tip| tip.saturating_sub(1));
        let mined = scripts
            .iter()
            .filter_map(|entry| entry.cursor.as_ref())
            .flat_map(SyncCursor::mined)
            .map(|(_, height)| height)
            .max();
        let horizon = Horizon {
            highest_seen: last_tip.max(mined).unwrap_or(0),
            // Without a clock no tip counts as young.
            now_unix_seconds: self.clock.now_secs().unwrap_or(i64::MAX),
            block_interval_seconds: params.block_interval_seconds,
        };
        let snapshot = self.client.snapshot(&scripts, horizon).await?;
        snapshot.forget_reshared(&mut scripts);
        for sent in &followed {
            self.report_unlisted(sent, &scripts, &snapshot, events).await;
        }
        let is_late = deadline.is_expired(self.clock.as_ref());
        loop {
            let mut round = snapshot.next_round(&scripts, ROUND_TXS);
            if !self.fetch_round(&snapshot, &round, fetched, deadline).await? {
                self.is_behind.store(!is_late, Ordering::Release);
                let tip = u64::from(snapshot.tip.height);
                return Ok((!is_late).then(|| ChainSyncProgress::at_tip(params.chain, tip, false)));
            }
            // No server has these, so another round wouldn't get further.
            let unread = snapshot.unread(&round, fetched);
            round.txids.retain(|txid| !unread.contains(txid));
            let outcome = pass::reconcile(params, &scripts, &snapshot, &round, fetched, events);
            fetched.keep_later(&round);

            let progress = outcome.progress(params);
            let is_caught_up = outcome.is_caught_up;
            let is_stuck = !unread.is_empty() || outcome.has_unsigned;
            let live = outcome.live_outpoints();
            let mut state = ChainState::at_tip(outcome.tip_height);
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
            let ended: Vec<&SentTx> = followed
                .iter()
                .filter(|sent| {
                    !state.unsettled().contains(&sent.txid())
                        || state.confirmations(&sent.txid()) >= CONFIRMATION_WATCH_DEPTH
                })
                .collect();
            *self.state.write() = state;
            // After the state, or a build could read a spent coin whose claim is already gone.
            self.claims.retain_live(&live);
            for sent in ended {
                self.sends.settle(&params.txid(sent.txid())).await.map_err(UtxoError::Cursor)?;
            }
            if is_stuck {
                self.client.outdated.lock().insert(snapshot.server.clone());
            }
            if is_caught_up || is_stuck || deadline.is_expired(self.clock.as_ref()) {
                self.is_behind.store(!is_caught_up && !is_stuck, Ordering::Release);
                return Ok(Some(progress));
            }
        }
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

    /// The app may have closed before the engine recorded the payment.
    async fn report_unlisted(
        &self,
        sent: &SentTx,
        scripts: &[WatchedScript<'_>],
        snapshot: &Snapshot,
        events: &dyn EventSink,
    ) {
        if snapshot.heights.contains_key(&sent.txid()) {
            return;
        }
        let own_scripts: Vec<&Script> =
            scripts.iter().map(|entry| entry.script.script_pubkey()).collect();
        let known = sent.spends().into_iter().zip(sent.prevouts.iter().cloned()).collect();
        let prevouts = PrevoutMap { known };
        let touched: HashSet<&Script> = sent
            .prevouts
            .iter()
            .chain(&sent.tx.output)
            .map(|txout| txout.script_pubkey.as_script())
            .collect();
        for entry in scripts {
            let script_pubkey = entry.script.script_pubkey();
            if !touched.contains(script_pubkey) {
                continue;
            }
            let viewpoint = Viewpoint {
                address_id: entry.address_id,
                script_pubkey,
                own_scripts: &own_scripts,
                heights: &snapshot.heights,
            };
            let (mut record, _) =
                tx_record(&self.params, &viewpoint, &sent.tx, &prevouts, None, snapshot.tip.height);
            record.outcome = TxOutcome::Unknown;
            record.is_whole = false;
            events.emit(WalletEvent::TxDetected(record)).await;
        }
    }

    fn balance(&self, pass: &AddressPass, tip_height: u32) -> BalanceUpdate {
        let sending: HashSet<OutPoint> = self.sent().flat_map(|sent| sent.spends()).collect();
        let asset = AssetId::Native(self.params.chain);
        let mut balance = BalanceUpdate::new(pass.address_id, asset, Utxo::total(&pass.coins));
        for coin in &pass.coins {
            let reason = if coin.has_tokens() {
                HeldReason::WithTokens
            } else if coin.blocks_to_maturity(&self.params, tip_height) > 0 {
                HeldReason::Maturing
            } else if sending.contains(&coin.outpoint()) {
                HeldReason::Sending
            } else if !coin.is_trusted() {
                HeldReason::Confirming
            } else {
                continue;
            };
            let held = balance.held.entry(reason).or_default();
            *held = sum([*held, coin.value()]);
        }
        balance
    }

    /// False when time ran out first. What it did fetch stays in `fetched`.
    async fn fetch_round(
        &self,
        snapshot: &Snapshot,
        round: &Round,
        fetched: &mut Fetched,
        deadline: Deadline,
    ) -> Result<bool, UtxoError> {
        for chunk in fetched.missing(round).chunks(TX_CHUNK) {
            if deadline.is_expired(self.clock.as_ref()) {
                return Ok(false);
            }
            self.client.fetch_txs(chunk, fetched).await?;
        }
        for chunk in snapshot.missing_parents(round, fetched).chunks(TX_CHUNK) {
            if deadline.is_expired(self.clock.as_ref()) {
                return Ok(false);
            }
            self.client.fetch_txs(chunk, fetched).await?;
        }
        let missing: Vec<u32> = round
            .heights
            .iter()
            .filter(|height| !fetched.headers.contains_key(*height))
            .copied()
            .collect();
        for chunk in missing.chunks(HEADER_CHUNK) {
            if deadline.is_expired(self.clock.as_ref()) {
                return Ok(false);
            }
            self.client.fetch_headers(chunk, fetched).await?;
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
