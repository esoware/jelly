use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    AssetId, BalanceUpdate, ChainSyncProgress, CursorBytes, CursorScope, Deadline, EventSink,
    TxConfirmation, WalletEvent,
};

use crate::adapter::UtxoAdapter;
use crate::adapter::state::ChainState;
use crate::adapter::watched::Watched;
use crate::cursor::SyncCursor;
use crate::error::UtxoError;
use crate::params::UtxoParams;
use crate::pass::{self, AddressPass, Fetched, PendingTx, Round, WatchedScript};
use crate::utxo::Utxo;

const TARGET: &str = "jelly::utxo::sync";

/// The history one round decodes before it saves. A first sync of a busy address takes many.
const ROUND_TXS: usize = 400;

/// Small enough that a slow server answers inside the pool's per-attempt timeout.
const TX_CHUNK: usize = 100;
const HEADER_CHUNK: usize = 200;

impl UtxoAdapter {
    /// Never advances a cursor past records that haven't been emitted.
    ///
    /// Each round saves what it decoded, so a pass that runs out of time, or a restart, goes on
    /// from there.
    pub(super) async fn run_pass(
        &self,
        watched: &[Watched],
        mut pending: BTreeMap<i64, Arc<[PendingTx]>>,
        fetched: &mut Fetched,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, UtxoError> {
        let params = &self.params;
        // A pass that fails waits out its backoff.
        self.is_behind.store(false, Ordering::Release);
        let mut stored = self.load_cursors(watched).await?;
        let mut snapshot = None;
        loop {
            let scripts: Vec<WatchedScript<'_>> = watched
                .iter()
                .map(|entry| WatchedScript {
                    address_id: entry.address_id,
                    script: &entry.script,
                    cursor: stored.remove(&entry.address_id),
                    pending: pending.get(&entry.address_id).map_or(&[], |decoded| &**decoded),
                })
                .collect();
            let snapshot = match snapshot {
                Some(ref taken) => taken,
                None => snapshot.insert(self.client.snapshot(&scripts).await?),
            };
            let round = snapshot.next_round(&scripts, ROUND_TXS);
            let heights = snapshot.heights(&scripts, &round);
            if !self.fetch_round(&round, &heights, fetched, deadline).await? {
                self.is_behind.store(true, Ordering::Release);
                return Ok(ChainSyncProgress {
                    chain: params.chain,
                    synced_height: None,
                    tip_height: Some(u64::from(snapshot.tip_height)),
                    is_history_complete: false,
                });
            }
            let outcome = pass::reconcile(params, &scripts, snapshot, &round, fetched, events);
            *fetched = Fetched::default();

            let progress = outcome.progress(params);
            let is_complete = outcome.is_complete();
            let live = outcome.live_outpoints();
            let mut state = ChainState::at_tip(outcome.tip_height);
            let mut decoded = BTreeMap::new();
            for pass in outcome.addresses {
                for refused in &pass.refused {
                    tracing::warn!(
                        target: TARGET,
                        chain = params.chain.as_str(),
                        address_id = pass.address_id,
                        detail = %refused,
                        "an unspent entry the server listed was dropped"
                    );
                }
                publish(params, events, &pass).await;
                if !pass.is_unchanged {
                    self.store_cursor(pass.address_id, &pass.cursor).await?;
                }
                let kept: Arc<[PendingTx]> = pass.pending.into();
                state.record(pass.address_id, pass.coins, &pass.history, Arc::clone(&kept));
                decoded.insert(pass.address_id, kept);
                stored.insert(pass.address_id, pass.cursor);
            }
            self.claims.retain_live(&live);
            *self.state.write() = state;
            if is_complete || deadline.is_expired(self.clock.as_ref()) {
                self.is_behind.store(!is_complete, Ordering::Release);
                return Ok(progress);
            }
            pending = decoded;
        }
    }

    /// False when time ran out first. What it did fetch stays in `fetched`.
    async fn fetch_round(
        &self,
        round: &Round,
        heights: &[u32],
        fetched: &mut Fetched,
        deadline: Deadline,
    ) -> Result<bool, UtxoError> {
        for chunk in fetched.missing(round).chunks(TX_CHUNK) {
            if deadline.is_expired(self.clock.as_ref()) {
                return Ok(false);
            }
            fetched.add(self.client.txs(chunk).await?);
        }
        for chunk in fetched.missing_parents(round).chunks(TX_CHUNK) {
            if deadline.is_expired(self.clock.as_ref()) {
                return Ok(false);
            }
            fetched.add(self.client.txs(chunk).await?);
        }
        let missing: Vec<u32> = heights
            .iter()
            .filter(|height| !fetched.headers.contains_key(*height))
            .copied()
            .collect();
        for chunk in missing.chunks(HEADER_CHUNK) {
            if deadline.is_expired(self.clock.as_ref()) {
                return Ok(false);
            }
            let headers = self.client.headers(chunk).await?;
            fetched.headers.extend(chunk.iter().copied().zip(headers));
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
async fn publish(params: &UtxoParams, events: &dyn EventSink, pass: &AddressPass) {
    let balance = Utxo::total(&pass.coins);
    for record in &pass.records {
        events.emit(WalletEvent::TxDetected(record.clone())).await;
        if record.confirmations > 0 && record.confirmations <= params.confirmation_watch_depth {
            events
                .emit(WalletEvent::TxConfirmed(TxConfirmation {
                    txid: record.txid.clone(),
                    confirmations: record.confirmations,
                }))
                .await;
        }
    }
    events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
        address_id: pass.address_id,
        asset: AssetId::Native(params.chain),
        balance,
    }));
}
