use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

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
    /// from there. `None` is a pass whose time ran out before it fetched or decoded anything.
    pub(super) async fn run_pass(
        &self,
        watched: &[Watched],
        mut pending: BTreeMap<i64, Arc<[PendingTx]>>,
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
                pending: pending.remove(&entry.address_id).unwrap_or_default(),
            })
            .collect();
        let snapshot = self.client.snapshot(&scripts).await?;
        snapshot.forget_reshared(&mut scripts);
        let is_late = deadline.is_expired(self.clock.as_ref());
        loop {
            let round = snapshot.next_round(&scripts, ROUND_TXS);
            if !self.fetch_round(&round, fetched, deadline).await? {
                let tip = u64::from(snapshot.tip_height);
                return Ok((!is_late).then(|| ChainSyncProgress::at_tip(params.chain, tip, false)));
            }
            let outcome = pass::reconcile(params, &scripts, &snapshot, &round, fetched, events);
            fetched.keep_later(&round);

            let progress = outcome.progress(params);
            let live = outcome.live_outpoints();
            let mut state = ChainState::at_tip(outcome.tip_height);
            let read = outcome.addresses.into_iter().zip(&snapshot.histories);
            for (entry, (pass, history)) in scripts.iter_mut().zip(read) {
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
                if !pass.is_unchanged && entry.cursor.as_ref() != Some(&pass.cursor) {
                    self.store_cursor(pass.address_id, &pass.cursor).await?;
                }
                let kept: Arc<[PendingTx]> = pass.pending.into();
                state.record(pass.address_id, pass.coins, history, Arc::clone(&kept));
                entry.cursor = Some(pass.cursor);
                entry.pending = kept;
            }
            self.claims.retain_live(&live);
            *self.state.write() = state;
            if progress.is_history_complete || deadline.is_expired(self.clock.as_ref()) {
                return Ok(Some(progress));
            }
        }
    }

    /// False when time ran out first. What it did fetch stays in `fetched`.
    async fn fetch_round(
        &self,
        round: &Round,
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
