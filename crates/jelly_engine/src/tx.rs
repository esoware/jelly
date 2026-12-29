use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainAdapter, ChainError, ChainId, ChainSpec, CoreError, FeeQuote,
    FeeSelection, PaymentRequest, PendingTxId, RequestedAsset, SignedTx, TxDirection, TxId,
    TxOutcome, TxPreview, TxRecord, TxRequest, TxWarning, TxWarningKind, UnsignedTx,
    clean_reference, random_bytes, wire_enum,
};
use jelly_store::{AddressRow, SyncBatch, TxFilter, TxRow};
use secrecy::SecretString;
use tokio::sync::OwnedMutexGuard;

use crate::engine::Inner;
use crate::error::task_error;
use crate::events::announcement;
use crate::pending::{PendingTx, PreparedTx};
use crate::session::{Moment, Session};
use crate::{WalletEngine, derive};

const TARGET: &str = "jelly::engine::tx";

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// To a sent transaction that no block has taken yet.
    pub enum PendingChange {
        SpeedUp => "speed_up",
        Cancel => "cancel",
    }
}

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
        let _paused = self.inner.chains.slot(chain).pause().await;
        self.release_abandoned().await;
        let unsigned = session.until_locked(adapter.build_tx(&request)).await?;
        let signers = signers_of(&unsigned.preview, &sources)?;
        let repeat = self.repeat_warning(session.wallet_id(), &unsigned.preview).await;
        self.hold(chain, signers, &adapter, unsigned, repeat).await
    }

    /// A fee level is raised to the network's floor for a replacement, so
    /// [`WalletEngine::prepare_change`] never refuses it as too cheap.
    pub async fn quote_change(
        &self,
        txid: &TxId,
        change: PendingChange,
        fee: &FeeSelection,
    ) -> Result<FeeQuote, CoreError> {
        let session = self.require_session().await?;
        let adapter = self.adapter(txid.chain())?;
        match change {
            PendingChange::SpeedUp => {
                let bump = adapter.fee_bump().ok_or_else(no_replacement)?;
                session.until_locked(bump.quote_bump(txid, fee)).await
            }
            PendingChange::Cancel => {
                let cancel = adapter.tx_cancel().ok_or_else(no_cancel)?;
                session.until_locked(cancel.quote_cancel(txid, fee)).await
            }
        }
    }

    /// Only the price comes from `fee`. Everything else comes from the transaction being
    /// changed, so a speed-up can't redirect a payment.
    pub async fn prepare_change(
        &self,
        txid: &TxId,
        change: PendingChange,
        fee: &FeeSelection,
    ) -> Result<PreparedTx, CoreError> {
        let (session, _sending) = self.begin_send().await?;
        self.require_sent_tx(session.wallet_id(), txid).await?;
        let adapter = self.adapter(txid.chain())?;
        let _paused = self.inner.chains.slot(txid.chain()).pause().await;
        self.release_abandoned().await;
        let unsigned = match change {
            PendingChange::SpeedUp => {
                let bump = adapter.fee_bump().ok_or_else(no_replacement)?;
                session.until_locked(bump.build_bump(txid, fee)).await?
            }
            PendingChange::Cancel => {
                let cancel = adapter.tx_cancel().ok_or_else(no_cancel)?;
                session.until_locked(cancel.build_cancel(txid, fee)).await?
            }
        };
        self.hold_replacement(&session, txid.chain(), &adapter, unsigned).await
    }

    /// Offers a sent payment to servers again, as it was signed.
    ///
    /// Only for a user who asks, since they may have paid another way meanwhile. The payment stays
    /// pending whatever this returns.
    pub async fn resend_tx(&self, txid: &TxId) -> Result<(), CoreError> {
        let (session, _sending) = self.begin_send().await?;
        self.require_sent_tx(session.wallet_id(), txid).await?;
        let adapter = self.adapter(txid.chain())?;
        let refused = CoreError::Unsupported("this chain sends a pending payment again by itself");
        let resender = adapter.resender().ok_or(refused)?;
        match session.until_locked(resender.resend(txid)).await {
            Err(CoreError::Chain(ChainError::Unresolved(source))) => Err(CoreError::Chain(*source)),
            resent => resent,
        }
    }

    /// Keeps the authorization through the password check and signing, so those failures
    /// stay retryable, and consumes it just before broadcast.
    ///
    /// After a successful send, a local persistence failure is not reported as a failed payment.
    pub async fn submit_tx(
        &self,
        id: PendingTxId,
        password: SecretString,
    ) -> Result<TxId, CoreError> {
        let (session, sending) = self.begin_send().await?;
        self.authorized(id).await?;
        session.verify_password(password).await?;

        // Password checking and signing can each outlast the review.
        let authorized = self.authorized(id).await?;
        let chain = authorized.chain();
        let adapter = self.adapter(chain)?;
        let _paused = self.inner.chains.slot(chain).pause().await;
        let (signed, _sending) = sign(
            Arc::clone(&session),
            Arc::clone(&adapter),
            authorized.signers,
            authorized.unsigned,
            sending,
        )
        .await?;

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
        let unresolved = match adapter.broadcast(&signed).await {
            Ok(_) => None,
            // Recorded like a sent one, so Activity shows it until a sync pass reports its end.
            Err(ChainError::Unresolved(source)) => Some(source),
            Err(error) => {
                release(&self.inner, &spent).await;
                return Err(CoreError::Chain(error));
            }
        };
        let txid = signed.txid;
        let to = self.inner.table.entry(chain).listed_spelling(&spent.preview().to);
        let record = sent_record(&spent, to, &txid, seen_unix_secs);
        let batch = SyncBatch { txs: vec![record.clone()], ..SyncBatch::default() };
        match self.inner.store.apply_sync_batch(batch).await {
            Ok(writes) => {
                if let Some(event) = announcement(record, writes.txs[0]) {
                    self.inner.events.publish(event);
                }
            }
            Err(error) => tracing::warn!(
                target: TARGET,
                %error,
                "a broadcast transaction could not be recorded; the next sync pass reports it"
            ),
        }
        self.inner.chains.slot(chain).kick();
        if let Some(source) = unresolved {
            tracing::warn!(
                target: TARGET,
                chain = chain.as_str(),
                error = %source,
                "a transaction may have been broadcast"
            );
            return Err(CoreError::Unresolved { txid, source });
        }
        tracing::info!(target: TARGET, chain = chain.as_str(), "transaction broadcast");
        Ok(txid)
    }

    pub async fn delete_pending_tx(&self, id: PendingTxId) -> Result<(), CoreError> {
        let (_session, _sending) = self.begin_send().await?;
        let pending = self.inner.pending.take(id)?;
        release(&self.inner, &pending).await;
        Ok(())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) async fn list_pending_txs(&self) -> Result<Vec<PreparedTx>, CoreError> {
        let (_session, _sending) = self.begin_send().await?;
        self.evict_stale().await;
        Ok(self.inner.pending.views())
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

    async fn authorized(&self, id: PendingTxId) -> Result<PendingTx, CoreError> {
        self.evict_stale().await;
        self.inner.pending.get(id)
    }

    async fn hold_replacement(
        &self,
        session: &Arc<Session>,
        chain: ChainId,
        adapter: &Arc<dyn ChainAdapter>,
        unsigned: UnsignedTx,
    ) -> Result<PreparedTx, CoreError> {
        let rows = self.inner.store.list_addresses(session.wallet_id(), Some(chain)).await?;
        let signers = signers_of(&unsigned.preview, &rows)?;
        // These rows' keys sign the replacement, so verify them like a fresh send's.
        let signers = derive::verify_rows(session, signers).await?;
        self.hold(chain, signers, adapter, unsigned, None).await
    }

    /// The preview's chain is what the user approves and what picks the adapter that signs
    /// and broadcasts, so a preview whose chain differs from its sources' is refused.
    async fn hold(
        &self,
        chain: ChainId,
        signers: Vec<AddressRow>,
        adapter: &Arc<dyn ChainAdapter>,
        unsigned: UnsignedTx,
        repeat: Option<TxWarning>,
    ) -> Result<PreparedTx, CoreError> {
        if unsigned.chain() != chain || signers.iter().any(|row| row.chain != chain) {
            return Err(CoreError::internal_without_source(
                "the adapter built a transaction for another chain",
            ));
        }
        let spec = self.inner.table.spec(chain);
        let warnings = high_fee_warning(spec, unsigned.preview.fee).into_iter().chain(repeat);
        let now = Moment::now(self.inner.clock.as_ref());
        let review = Duration::from_secs(spec.review_secs.into());
        let id = PendingTxId::from_bytes(*random_bytes::<{ PendingTxId::LEN }>()?);
        let wallet_id = signers[0].wallet_id;
        let pending = PendingTx::new(signers, unsigned, warnings.collect(), adapter, now, review);
        let view = pending.view(id);
        // Before the rest can fail, so the next build releases it.
        self.inner.pending.insert(id, pending);
        let to = self.inner.table.entry(chain).listed_spelling(&view.preview.to);
        let reference = Some(reference_of(&view.preview)).filter(|text| !text.is_empty());
        let payee = self.parties(wallet_id).await?.find(chain, &to, reference.as_deref());
        Ok(PreparedTx { payee, ..view })
    }

    /// A replacement adapter never saw the old reservations and could hand the same coins
    /// or nonce to another send, so its predecessor's authorizations mustn't stay
    /// submittable.
    async fn evict_stale(&self) {
        let now = Moment::now(self.inner.clock.as_ref());
        let adapters = self.inner.chains.adapters();
        for pending in self.inner.pending.stale(now, &adapters) {
            release(&self.inner, &pending).await;
        }
    }

    async fn release_abandoned(&self) {
        for pending in self.inner.pending.abandoned() {
            release(&self.inner, &pending).await;
        }
    }

    /// Compared as [`sent_record`] files a send. Another tag or comment can name
    /// another payee at the same address.
    async fn repeat_warning(&self, wallet_id: i64, preview: &TxPreview) -> Option<TxWarning> {
        let to = self.inner.table.entry(preview.chain).listed_spelling(&preview.to);
        let filter = TxFilter { asset: Some(preview.asset), ..TxFilter::new(wallet_id) };
        let rows = self.inner.store.list_txs(filter).await.ok()?.rows;
        let is_repeat = rows.iter().any(|row| {
            is_pending_send(row)
                && row.counterparty.as_ref() == Some(&to)
                && row.amount == preview.amount
                && row.reference.clone().unwrap_or_default() == reference_of(preview)
        });
        is_repeat.then(|| {
            TxWarning::new(
                TxWarningKind::RepeatedPayment,
                "You already sent this amount to this address, and that payment is still pending.",
            )
        })
    }

    /// Verifies each sending address, so a command can't smuggle in a foreign address or a
    /// different key.
    ///
    /// Of a payment link, only the bare address goes on as the recipient.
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
            return Err(CoreError::invalid_input("Only TON and Solana payments use a comment."));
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
        let asked = self.inner.table.payment_request(chain, &request.to)?;
        fill_from_link(&mut request, asked)?;
        let now_unix_secs = self.inner.clock.now_secs().unwrap_or_default();
        if request.expires_at_unix_secs.is_some_and(|expiry| expiry <= now_unix_secs) {
            return Err(CoreError::invalid_input(
                "This payment link has expired. Ask the recipient for a new one.",
            ));
        }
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

/// The review shows what a payment link adds to the form. One that contradicts it is refused.
fn fill_from_link(request: &mut TxRequest, asked: PaymentRequest) -> Result<(), CoreError> {
    let chosen = match request.asset {
        AssetId::Native(_) => RequestedAsset::Native,
        AssetId::Token(token) => RequestedAsset::Token { contract: token.contract().to_owned() },
    };
    let is_other_asset = asked.asset.is_some_and(|asked| asked != chosen);
    let tag = asked.destination_tag.or(request.destination_tag);
    let comment = asked.comment.or_else(|| request.comment.clone());
    if is_other_asset
        || (request.destination_tag.is_some() && request.destination_tag != tag)
        || (request.comment.is_some() && request.comment != comment)
    {
        return Err(CoreError::invalid_input(
            "The payment link asks for another asset, tag, or comment than you entered.",
        ));
    }
    request.to = asked.address;
    request.destination_tag = tag;
    request.comment = comment;
    request.expires_at_unix_secs = asked.expires_at_unix_secs.or(request.expires_at_unix_secs);
    Ok(())
}

/// Until it settles, it can fail and return its funds, or needs Jelly to follow it.
pub(crate) fn is_pending_send(row: &TxRow) -> bool {
    row.height.is_none()
        && row.direction != TxDirection::Incoming
        && matches!(row.outcome, TxOutcome::Success | TxOutcome::Unknown)
}

/// As a record keeps it.
fn reference_of(preview: &TxPreview) -> String {
    let tag = preview.destination_tag.map(|tag| tag.to_string());
    tag.or_else(|| preview.comment.as_deref().map(clean_reference)).unwrap_or_default()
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
/// market, and this judges its size.
fn high_fee_warning(spec: &ChainSpec, fee: Amount) -> Option<TxWarning> {
    if fee <= spec.high_fee {
        return None;
    }
    Some(TxWarning::new(
        TxWarningKind::HighFee,
        format!(
            "The {} fee is more than {}. Make sure you mean to pay this much.",
            spec.chain.format_amount(fee),
            spec.chain.format_amount(spec.high_fee)
        ),
    ))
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
    .replaced(pending.unsigned.replaces.clone())
    .reference(&reference_of(preview))
    .seen_at(seen_unix_secs);
    if let Some(rent) = preview.rent {
        record = record.rent(rent);
    }
    record.build()
}

/// Only the adapter that built a transaction holds its reservations. Asking another
/// one could free coins or a nonce it reserved for a different send.
async fn release(inner: &Inner, pending: &PendingTx) {
    let Some(adapter) = pending.adapter.upgrade() else {
        return;
    };
    let Some(tracker) = adapter.pending_tracker() else {
        return;
    };
    // Zcash's waits for the pass, as a send does.
    inner.chains.slot(pending.chain()).interrupt.notify_waiters();
    if let Err(error) = tracker.discard(&pending.unsigned).await {
        tracing::warn!(
            target: TARGET,
            %error,
            "the adapter could not release a discarded transaction"
        );
    }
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
    use super::*;

    #[test]
    fn a_fee_above_the_chains_limit_is_flagged_with_both_amounts() {
        let bitcoin = jelly_chains::chains().spec(ChainId::Bitcoin);
        let spec = ChainSpec { high_fee: Amount::from_base_units(1_000_000), ..bitcoin.clone() };
        assert_eq!(high_fee_warning(&spec, Amount::from_base_units(1_000_000)), None);
        let expected =
            "The 0.01000001 BTC fee is more than 0.01 BTC. Make sure you mean to pay this much.";
        assert_eq!(
            high_fee_warning(&spec, Amount::from_base_units(1_000_001)),
            Some(TxWarning::new(TxWarningKind::HighFee, expected))
        );
    }
}
