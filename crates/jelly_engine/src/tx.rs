use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    AssetId, ChainAdapter, ChainError, ChainId, ChainSpec, CoreError, FeeQuote, FeeSelection,
    PendingTxId, SecretText, SignedTx, TxDirection, TxId, TxOutcome, TxPreview, TxRecord,
    TxRequest, TxWarning, TxWarningKind, UnsignedTx, random_bytes,
};
use jelly_store::{AddressRow, StoreError, SyncBatch, TxFilter, TxWrite};
use tokio::sync::OwnedMutexGuard;
use tokio::time::sleep;

use crate::address::own_spelling;
use crate::chains::PassPause;
use crate::digest::PreviewDigest;
use crate::engine::Inner;
use crate::error::task_error;
use crate::events::announcement;
use crate::pending::{PendingTx, PreparedTx};
use crate::session::{Moment, Session};
use crate::{WalletEngine, derive};

const TARGET: &str = "jelly::engine::tx";

const HIGH_FEE_PERCENT: u128 = 5;

impl WalletEngine {
    /// Quotes reserve nothing, so none waits for a send or holds one up.
    pub async fn quote_fees(&self, request: TxRequest) -> Result<FeeQuote, CoreError> {
        let session = self.require_session().await?;
        let (request, _sources) = self.resolve_request(&session, request).await?;
        let adapter = self.adapter(request.asset.chain())?;
        session.until_locked(adapter.quote_fee(&request)).await
    }

    pub async fn prepare_tx(&self, request: TxRequest) -> Result<PreparedTx, CoreError> {
        let (session, _sending) = self.begin_send().await?;
        let (request, sources) = self.resolve_request(&session, request).await?;
        let chain = request.asset.chain();
        let adapter = self.adapter(chain)?;
        self.release_abandoned().await;
        let _paused = self.pause_passes(chain);
        let unsigned = session.until_locked(adapter.build_tx(&request)).await?;
        let holding = async {
            let signers = signers_of(&unsigned.preview, &sources)?;
            let repeat = self.repeat_warning(session.wallet_id(), &unsigned.preview).await?;
            self.hold(chain, signers, &adapter, &unsigned, repeat)
        };
        let held = holding.await;
        self.discard_unless_held(chain, &adapter, &unsigned, held).await
    }

    /// A fee level is raised to the network's floor for the bump, so
    /// [`WalletEngine::bump_fee`] never refuses it as too cheap.
    pub async fn quote_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, CoreError> {
        let session = self.require_session().await?;
        let adapter = self.adapter(txid.chain())?;
        let bump = adapter.fee_bump().ok_or_else(no_replacement)?;
        session.until_locked(bump.quote_bump(txid, fee)).await
    }

    /// Only the price comes from `fee`. Everything else comes from the transaction being
    /// sped up, so an adapter that reads it from a server has to check that this wallet signed it,
    /// or a bump could redirect a payment.
    pub async fn bump_fee(&self, txid: &TxId, fee: &FeeSelection) -> Result<PreparedTx, CoreError> {
        let (session, _sending) = self.begin_send().await?;
        self.require_sent_tx(session.wallet_id(), txid).await?;
        let adapter = self.adapter(txid.chain())?;
        let bump = adapter.fee_bump().ok_or_else(no_replacement)?;
        self.release_abandoned().await;
        let _paused = self.pause_passes(txid.chain());
        let unsigned = session.until_locked(bump.build_bump(txid, fee)).await?;
        let held = self.hold_replacement(&session, txid.chain(), &adapter, &unsigned).await;
        self.discard_unless_held(txid.chain(), &adapter, &unsigned, held).await
    }

    pub async fn quote_cancel(
        &self,
        txid: &TxId,
        fee: &FeeSelection,
    ) -> Result<FeeQuote, CoreError> {
        let session = self.require_session().await?;
        let adapter = self.adapter(txid.chain())?;
        let cancel = adapter.tx_cancel().ok_or_else(no_cancel)?;
        session.until_locked(cancel.quote_cancel(txid, fee)).await
    }

    /// Only the price comes from `fee`, as in [`WalletEngine::bump_fee`].
    pub async fn cancel_tx(
        &self,
        txid: &TxId,
        fee: &FeeSelection,
    ) -> Result<PreparedTx, CoreError> {
        let (session, _sending) = self.begin_send().await?;
        self.require_sent_tx(session.wallet_id(), txid).await?;
        let adapter = self.adapter(txid.chain())?;
        let cancel = adapter.tx_cancel().ok_or_else(no_cancel)?;
        self.release_abandoned().await;
        let _paused = self.pause_passes(txid.chain());
        let unsigned = session.until_locked(cancel.build_cancel(txid, fee)).await?;
        let held = self.hold_replacement(&session, txid.chain(), &adapter, &unsigned).await;
        self.discard_unless_held(txid.chain(), &adapter, &unsigned, held).await
    }

    /// Keeps the authorization through the password check and signing, so those failures
    /// stay retryable, and consumes it just before broadcast.
    ///
    /// After a successful send, a local persistence failure is retried in the background,
    /// not reported as a failed payment.
    pub async fn submit_tx(
        &self,
        id: PendingTxId,
        password: SecretText,
        digest: PreviewDigest,
    ) -> Result<TxId, CoreError> {
        let (session, sending) = self.begin_send().await?;
        self.authorized(id, digest).await?;
        session.verify_password(password).await?;

        // Password checking and signing can each outlast the review.
        let authorized = self.authorized(id, digest).await?;
        let adapter = self.adapter(authorized.chain())?;
        let _paused = self.pause_passes(authorized.chain());
        let signing = sign(
            Arc::clone(&session),
            Arc::clone(&adapter),
            authorized.signers,
            authorized.unsigned,
            sending,
        );
        let (signed, _sending) = match signing.await {
            Err(CoreError::Chain(ChainError::Expired)) => {
                if let Ok(expired) = self.inner.pending.take(id) {
                    self.release(&expired).await;
                }
                return Err(CoreError::RebuildRequired);
            }
            signed => signed?,
        };

        if session.cancel.is_cancelled() {
            return Err(CoreError::Locked);
        }
        // Read now, while a failure still leaves the authorization to retry. Nothing after
        // the broadcast may fail the send.
        let seen_unix_secs = self
            .inner
            .clock
            .now_secs()
            .map_err(|error| CoreError::internal("the system clock is unusable", error))?;
        // The guard still excludes publication, eviction, and other builds.
        let now = Moment::now(self.inner.clock.as_ref());
        let spent = match self.inner.pending.take_spendable(id, now, &adapter) {
            Ok(spent) => spent,
            Err(error) => {
                self.evict_stale().await;
                return Err(error);
            }
        };
        let (txid, unresolved) = match adapter.broadcast(&signed).await {
            Ok(txid) => (txid, None),
            // Recorded like a sent one, so Activity shows it until a sync pass reports its end.
            Err(error @ ChainError::Unresolved(_))
                if self.inner.table.spec(spent.chain()).can_track_sends =>
            {
                (signed.txid, Some(error))
            }
            Err(error) => {
                if !matches!(error, ChainError::Unresolved(_)) {
                    self.release(&spent).await;
                }
                return Err(if matches!(error, ChainError::Expired) {
                    CoreError::RebuildRequired
                } else {
                    CoreError::Chain(error)
                });
            }
        };
        let to = spent.preview().to.clone();
        let to = own_spelling(&self.inner, session.wallet_id(), spent.chain(), to).await;
        let record = sent_record(&spent, to, &txid, seen_unix_secs);
        // Persist before announcing, so a record the database refused is announced only by
        // the retry that lands it.
        match record_sent(&self.inner, record.clone()).await {
            Ok(write) => {
                if let Some(event) = announcement(record, write) {
                    self.inner.events.publish(event);
                }
            }
            Err(error) => {
                tracing::warn!(
                    target: TARGET,
                    %error,
                    "a broadcast transaction's local record failed"
                );
                self.retry_record(record);
            }
        }
        self.wake_chain(spent.chain());
        if let Some(error) = unresolved {
            tracing::warn!(
                target: TARGET,
                chain = spent.chain().as_str(),
                %error,
                "a transaction may have been broadcast"
            );
            return Err(CoreError::Chain(error));
        }
        tracing::info!(target: TARGET, chain = spent.chain().as_str(), "transaction broadcast");
        Ok(txid)
    }

    pub async fn delete_pending_tx(&self, id: PendingTxId) -> Result<(), CoreError> {
        let (_session, _sending) = self.begin_send().await?;
        let pending = self.inner.pending.take(id)?;
        self.release(&pending).await;
        Ok(())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) async fn list_pending_txs(&self) -> Result<Vec<PreparedTx>, CoreError> {
        let (_session, _sending) = self.begin_send().await?;
        self.evict_stale().await;
        Ok(self.inner.pending.view().into_iter().collect())
    }

    /// Refuses a session a lock canceled while this waited for the guard.
    async fn begin_send(&self) -> Result<(Arc<Session>, OwnedMutexGuard<()>), CoreError> {
        let session = self.require_session().await?;
        let sending = Arc::clone(&self.inner.sends).lock_owned().await;
        if session.cancel.is_cancelled() {
            return Err(CoreError::Locked);
        }
        Ok((session, sending))
    }

    async fn authorized(
        &self,
        id: PendingTxId,
        digest: PreviewDigest,
    ) -> Result<PendingTx, CoreError> {
        self.evict_stale().await;
        let pending = self.inner.pending.get(id)?;
        if pending.digest == digest { Ok(pending) } else { Err(CoreError::RebuildRequired) }
    }

    async fn hold_replacement(
        &self,
        session: &Arc<Session>,
        chain: ChainId,
        adapter: &Arc<dyn ChainAdapter>,
        unsigned: &UnsignedTx,
    ) -> Result<PreparedTx, CoreError> {
        let rows = self.inner.store.list_addresses(session.wallet_id(), Some(chain)).await?;
        let signers = signers_of(&unsigned.preview, &rows)?;
        // These rows' keys sign the replacement, so verify them like a fresh send's.
        let signers = derive::verify_rows(session, signers).await?;
        self.hold(chain, signers, adapter, unsigned, None)
    }

    /// The preview's chain is what the digest covers and what picks the adapter that signs
    /// and broadcasts, so a preview whose chain differs from its sources' is refused.
    fn hold(
        &self,
        chain: ChainId,
        signers: Vec<AddressRow>,
        adapter: &Arc<dyn ChainAdapter>,
        unsigned: &UnsignedTx,
        repeat_warning: Option<TxWarning>,
    ) -> Result<PreparedTx, CoreError> {
        if unsigned.chain() != chain || signers.iter().any(|row| row.chain != chain) {
            return Err(CoreError::internal_without_source(
                "the adapter built a transaction for another chain",
            ));
        }
        let spec = self.inner.table.spec(chain);
        let fee_warning = high_fee_warning(spec, &unsigned.preview);
        let now = Moment::now(self.inner.clock.as_ref());
        let review = Duration::from_secs(spec.review_secs.into());
        let id = PendingTxId::from_bytes(*random_bytes::<{ PendingTxId::LEN }>()?);
        let warnings = fee_warning.into_iter().chain(repeat_warning).collect();
        let pending = PendingTx::new(signers, unsigned.clone(), warnings, adapter, now, review);
        let view = pending.view(id);
        self.inner.pending.hold(id, pending);
        Ok(view)
    }

    /// A build nothing holds would keep its coins or nonce until the wallet locks.
    async fn discard_unless_held(
        &self,
        chain: ChainId,
        adapter: &Arc<dyn ChainAdapter>,
        unsigned: &UnsignedTx,
        held: Result<PreparedTx, CoreError>,
    ) -> Result<PreparedTx, CoreError> {
        if held.is_err() {
            self.discard(chain, adapter, unsigned).await;
        }
        held
    }

    /// Compared as [`sent_record`] files a send. A destination tag isn't stored, and it can name
    /// another payee at the same address.
    async fn repeat_warning(
        &self,
        wallet_id: i64,
        preview: &TxPreview,
    ) -> Result<Option<TxWarning>, CoreError> {
        let &TxPreview { chain, asset, ref to, amount, destination_tag, .. } = preview;
        let to = own_spelling(&self.inner, wallet_id, chain, to.clone()).await;
        let is_repeat = destination_tag.is_none()
            && self.inner.store.has_pending_send(wallet_id, asset, to, amount).await?;
        Ok(is_repeat.then(|| {
            TxWarning::new(
                TxWarningKind::RepeatedPayment,
                "You already sent this amount to this address, and that payment is still pending.",
            )
        }))
    }

    /// A replacement adapter never saw the old reservations and could hand the same coins
    /// or nonce to another send, so its predecessor's authorizations mustn't stay
    /// submittable.
    async fn evict_stale(&self) {
        let now = Moment::now(self.inner.clock.as_ref());
        let adapters = self.inner.chains.adapters();
        if let Some(pending) = self.inner.pending.stale(now, &adapters) {
            self.release(&pending).await;
        }
    }

    /// The interface reviews one transaction at a time, so an earlier one is one it lost, as when
    /// its page crashed.
    async fn release_abandoned(&self) {
        if let Some(pending) = self.inner.pending.supersede() {
            self.release(&pending).await;
        }
    }

    /// Some adapters make a send wait for the pass that is running, which can take minutes.
    fn pause_passes(&self, chain: ChainId) -> PassPause {
        PassPause::new(self.inner.chains.slot(chain))
    }

    /// Only the adapter that built a transaction holds its reservations. Asking another
    /// one could free coins or a nonce it reserved for a different send.
    async fn release(&self, pending: &PendingTx) {
        if let Some(adapter) = pending.adapter.upgrade() {
            self.discard(pending.chain(), &adapter, &pending.unsigned).await;
        }
    }

    async fn discard(
        &self,
        chain: ChainId,
        adapter: &Arc<dyn ChainAdapter>,
        unsigned: &UnsignedTx,
    ) {
        let Some(tracker) = adapter.pending_tracker() else {
            return;
        };
        let _paused = self.pause_passes(chain);
        if let Err(error) = tracker.discard(unsigned).await {
            tracing::warn!(
                target: TARGET,
                %error,
                "the adapter could not release a discarded transaction"
            );
        }
    }

    /// Runs on the engine's tracker so shutdown waits for it. The attempt that lands is the
    /// only announcement until a sync pass finds the transaction.
    fn retry_record(&self, record: TxRecord) {
        let weak = Arc::downgrade(&self.inner);
        let cancel = self.inner.cancel.clone();
        let delay = self.inner.config.retry_delay;
        let attempts = self.inner.config.write_attempts.get() - 1;
        self.inner.tasks.spawn(async move {
            for _ in 0..attempts {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    () = sleep(delay) => {}
                }
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                match record_sent(&inner, record.clone()).await {
                    Ok(write) => {
                        if let Some(event) = announcement(record, write) {
                            inner.events.publish(event);
                        }
                        return;
                    }
                    Err(error) => tracing::warn!(
                        target: TARGET,
                        %error,
                        "a broadcast transaction is still not recorded locally"
                    ),
                }
            }
            tracing::error!(
                target: TARGET,
                "a broadcast transaction could not be recorded; the next sync pass has to find it"
            );
        });
    }

    /// Verifies each sending address, so a command can't smuggle in a foreign address or a
    /// different key.
    ///
    /// TON keeps the validated payment URI as the recipient, because its comment is part of
    /// the signed transfer.
    async fn resolve_request(
        &self,
        session: &Arc<Session>,
        mut request: TxRequest,
    ) -> Result<(TxRequest, Vec<AddressRow>), CoreError> {
        let ids = &request.from_address_ids;
        if ids.is_empty() {
            return Err(CoreError::invalid_input("Choose an address to send from."));
        }
        let mut named = BTreeSet::new();
        if !ids.iter().all(|id| named.insert(id)) {
            return Err(CoreError::invalid_input("Choose each address once."));
        }
        let mut rows = Vec::with_capacity(ids.len());
        for &address_id in ids {
            rows.push(self.require_row(session.wallet_id(), address_id).await?);
        }
        let chain = request.asset.chain();
        if rows.iter().any(|row| row.chain != chain) {
            return Err(CoreError::invalid_input("Choose an asset on this chain."));
        }
        if !chain.is_utxo() && rows.len() != 1 {
            return Err(CoreError::invalid_input("Choose one address to send from."));
        }
        let rows = derive::verify_rows(session, rows).await?;
        let spec = self.inner.table.spec(chain);
        if request.destination_tag.is_some() && !spec.has_destination_tags {
            return Err(CoreError::invalid_input("Only XRP payments use a destination tag."));
        }
        if request.comment.is_some() && !spec.has_comments {
            return Err(CoreError::invalid_input("Only TON payments use a comment."));
        }
        if request.should_delete_account && !spec.can_delete_account {
            return Err(CoreError::invalid_input("Only an XRP account can be deleted."));
        }
        if request.nonce.is_some() && !spec.can_pin_nonce {
            return Err(CoreError::invalid_input("Only an EVM send takes a nonce."));
        }
        if request.data.is_some() && !spec.can_carry_data {
            return Err(CoreError::invalid_input("Only an EVM send carries data."));
        }
        request.to = self.inner.table.payment_target(chain, &request.to)?;
        Ok((request, rows))
    }

    /// An incoming row isn't enough, since a send between the wallet's own addresses leaves
    /// one for an address whose key signed nothing.
    async fn require_sent_tx(&self, wallet_id: i64, txid: &TxId) -> Result<(), CoreError> {
        for direction in [TxDirection::Outgoing, TxDirection::SelfTransfer] {
            let filter = TxFilter {
                chain: Some(txid.chain()),
                txid: Some(txid.value().to_owned()),
                direction: Some(direction),
                ..TxFilter::new(wallet_id)
            };
            let page = self.inner.store.list_txs(filter).await?;
            if !page.rows.is_empty() {
                return Ok(());
            }
        }
        Err(CoreError::not_found("transaction", txid.value()))
    }
}

/// An adapter that names an address the request didn't offer is refused, so it can't
/// sign with a key the user didn't choose.
fn signers_of(
    preview: &TxPreview,
    candidates: &[AddressRow],
) -> Result<Vec<AddressRow>, CoreError> {
    if preview.from.is_empty() {
        return Err(CoreError::internal_without_source(
            "the adapter built a transaction from no address",
        ));
    }
    preview
        .from
        .iter()
        .map(|address| {
            candidates.iter().find(|row| row.address == *address).cloned().ok_or(
                CoreError::internal_without_source(
                    "the adapter built a transaction from an address the request did not name",
                ),
            )
        })
        .collect()
}

/// Applies even when the adapter already warns. The adapter judges the fee against its
/// market, and this judges its size. A token amount and its fee share no unit to compare in.
fn high_fee_warning(spec: &ChainSpec, preview: &TxPreview) -> Option<TxWarning> {
    let fee = preview.fee;
    let message = if fee > spec.high_fee {
        format!(
            "The {} fee is more than {}. Make sure you mean to pay this much.",
            spec.chain.format_amount(fee),
            spec.chain.format_amount(spec.high_fee)
        )
    } else {
        let percent = fee_percent(preview).filter(|percent| *percent >= HIGH_FEE_PERCENT)?;
        format!(
            "The {} fee is {percent} percent of the amount. Make sure you mean to pay this much.",
            spec.chain.format_amount(fee)
        )
    };
    Some(TxWarning::new(TxWarningKind::HighFee, message))
}

const fn fee_percent(preview: &TxPreview) -> Option<u128> {
    match preview.asset {
        AssetId::Native(_) => {
            preview.fee.base_units().saturating_mul(100).checked_div(preview.amount.base_units())
        }
        AssetId::Token(_) => None,
    }
}

/// Built from the approved preview, not the request. Filed under the first source, which
/// the transaction always spends from, so the sync pass that sees it rewrites the row with
/// that address's own share.
fn sent_record(pending: &PendingTx, to: String, txid: &TxId, seen_unix_secs: i64) -> TxRecord {
    let preview = pending.preview();
    let direction =
        if preview.from.contains(&to) { TxDirection::SelfTransfer } else { TxDirection::Outgoing };
    let mut record = TxRecord::builder(
        preview.asset,
        pending.record_address_id,
        txid.clone(),
        direction,
        preview.amount,
    )
    .fee(preview.fee)
    .counterparty(to)
    .outcome(TxOutcome::Unknown)
    .seen_at(seen_unix_secs);
    if let Some(rent) = preview.rent {
        record = record.rent(rent);
    }
    record.build()
}

async fn record_sent(inner: &Inner, record: TxRecord) -> Result<TxWrite, StoreError> {
    let batch = SyncBatch { txs: vec![record], ..SyncBatch::default() };
    let writes = inner.store.apply_sync_batch(batch).await?;
    Ok(writes.txs[0])
}

/// Resolves key material inside the blocking task, so it never exists on a runtime worker
/// and a slow signer like Monero's stalls none.
async fn sign(
    session: Arc<Session>,
    adapter: Arc<dyn ChainAdapter>,
    signers: Vec<AddressRow>,
    unsigned: UnsignedTx,
    sending: OwnedMutexGuard<()>,
) -> Result<(SignedTx, OwnedMutexGuard<()>), CoreError> {
    let tasks = session.tasks.clone();
    tasks
        .spawn_blocking(move || {
            let keys = signers
                .iter()
                .map(|row| derive::resolve_key(&session, row))
                .collect::<Result<Vec<_>, _>>()?;
            let signed = adapter.sign_tx(&unsigned, &keys)?;
            // The task holds the send guard, so a dropped caller can't let anything retire
            // the adapter or release its nonce before signing finishes.
            Ok((signed, sending))
        })
        .await
        .map_err(task_error)?
}

const fn no_replacement() -> CoreError {
    CoreError::Unsupported("this chain cannot replace a transaction")
}

const fn no_cancel() -> CoreError {
    CoreError::Unsupported("this chain cannot cancel a transaction")
}

#[cfg(test)]
mod tests {
    use jelly_core::{Amount, TokenId};

    use super::*;

    fn preview(asset: AssetId, amount: u128, fee: u128) -> TxPreview {
        TxPreview {
            chain: asset.chain(),
            asset,
            from: Vec::new(),
            to: String::new(),
            destination_tag: None,
            amount: Amount::from_base_units(amount),
            fee: Amount::from_base_units(fee),
            rent: None,
            details: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn a_fee_above_the_chains_limit_is_flagged_with_both_amounts() {
        const ONE_BITCOIN: u128 = 100_000_000;
        let bitcoin = jelly_chains::chains().spec(ChainId::Bitcoin);
        let spec = ChainSpec { high_fee: Amount::from_base_units(1_000_000), ..bitcoin.clone() };
        let paying = |fee| preview(AssetId::Native(ChainId::Bitcoin), ONE_BITCOIN, fee);
        assert_eq!(high_fee_warning(&spec, &paying(1_000_000)), None);
        let expected =
            "The 0.01000001 BTC fee is more than 0.01 BTC. Make sure you mean to pay this much.";
        assert_eq!(
            high_fee_warning(&spec, &paying(1_000_001)),
            Some(TxWarning::new(TxWarningKind::HighFee, expected))
        );
    }

    #[test]
    fn a_fee_of_five_percent_of_the_same_coin_is_flagged() {
        let bitcoin = jelly_chains::chains().spec(ChainId::Bitcoin);
        let coin = AssetId::Native(ChainId::Bitcoin);
        let expected = "The 0.00002397 BTC fee is 79 percent of the amount. Make sure you mean to pay this much.";
        assert_eq!(
            high_fee_warning(bitcoin, &preview(coin, 3_000, 2_397)),
            Some(TxWarning::new(TxWarningKind::HighFee, expected))
        );
        assert!(high_fee_warning(bitcoin, &preview(coin, 40_000, 2_000)).is_some(), "5 percent");
        assert_eq!(high_fee_warning(bitcoin, &preview(coin, 40_001, 2_000)), None);
        assert_eq!(high_fee_warning(bitcoin, &preview(coin, 0, 2_397)), None, "no amount");

        let ethereum = jelly_chains::chains().spec(ChainId::Ethereum);
        let token = AssetId::Token(TokenId::UsdcErc20.into());
        assert_eq!(high_fee_warning(ethereum, &preview(token, 1, 2_397)), None, "another unit");
    }
}
