use std::ptr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use jelly_core::{
    AdapterSet, ChainAdapter, ChainId, CoreError, PendingTxId, TxPreview, TxWarning, UnsignedTx,
};
use jelly_store::AddressRow;
use parking_lot::Mutex;
use serde::Serialize;

use crate::party::{KnownParty, Payee};
use crate::session::Moment;

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedTx {
    pub id: PendingTxId,
    pub preview: TxPreview,
    /// Whose address the preview's `to` is. Beside the preview, because a contact that is renamed
    /// changes nothing about the payment.
    pub payee: Option<KnownParty>,
    /// The wallet's whole history is known, and nothing in it went to this address.
    pub is_first_payment: bool,
}

/// The user approves the preview by the ID handed out with it, which names this entry and no
/// other.
///
/// `unsigned` stays exactly as the adapter built it, because a signer may rebuild the
/// preview from the payload and refuse one that differs. The engine's own warnings join
/// only the preview the user sees.
#[derive(Debug, Clone)]
pub(crate) struct PendingTx {
    /// In the preview's source order.
    pub(crate) signers: Vec<AddressRow>,
    pub(crate) record_address_id: i64,
    pub(crate) unsigned: UnsignedTx,
    engine_warnings: Vec<TxWarning>,
    payee: Payee,
    /// Holds the outpoint locks or nonce slot, so the transaction is spendable only while
    /// this adapter is the published one. Weak, so it never keeps a retired adapter alive.
    pub(crate) adapter: Weak<dyn ChainAdapter>,
    built_at: Moment,
    /// Once it's over, the reservation is released at the next prepare or submit, not by a timer.
    review: Duration,
}

impl PendingTx {
    pub(crate) fn new(
        signers: Vec<AddressRow>,
        unsigned: UnsignedTx,
        engine_warnings: Vec<TxWarning>,
        payee: Payee,
        adapter: &Arc<dyn ChainAdapter>,
        built_at: Moment,
        review: Duration,
    ) -> Self {
        let record_address_id = signers.first().expect("a preview names at least one source").id;
        Self {
            signers,
            record_address_id,
            unsigned,
            engine_warnings,
            payee,
            adapter: Arc::downgrade(adapter),
            built_at,
            review,
        }
    }

    fn is_held_by(&self, adapter: &Arc<dyn ChainAdapter>) -> bool {
        ptr::addr_eq(self.adapter.as_ptr(), Arc::as_ptr(adapter))
    }

    pub(crate) const fn preview(&self) -> &TxPreview {
        &self.unsigned.preview
    }

    pub(crate) const fn chain(&self) -> ChainId {
        self.unsigned.chain()
    }

    pub(crate) fn view(&self, id: PendingTxId) -> PreparedTx {
        let mut preview = self.unsigned.preview.clone();
        preview.warnings.extend(self.engine_warnings.iter().cloned());
        let Payee { party, is_first_payment } = self.payee.clone();
        PreparedTx { id, preview, payee: party, is_first_payment }
    }

    fn is_expired(&self, now: Moment) -> bool {
        now.since(self.built_at) >= self.review
    }
}

#[derive(Debug)]
struct Held {
    id: PendingTxId,
    /// `None` proves expiry or a rebuild kept this ID from being sent.
    tx: Option<PendingTx>,
}

/// The one transaction under review. Its token is removed at the point of no return and never put
/// back, so the same preview can't reach the network twice.
///
/// A consumed, discarded, or superseded ID is absent and never authorizes an automatic retry.
#[derive(Debug, Default)]
pub(crate) struct PendingTxs {
    held: Mutex<Option<Held>>,
}

impl PendingTxs {
    /// The caller releases what [`PendingTxs::supersede`] hands out first.
    pub(crate) fn hold(&self, id: PendingTxId, tx: PendingTx) {
        *self.held.lock() = Some(Held { id, tx: Some(tx) });
    }

    /// Hands out a review the interface abandoned, as when its page crashed, for release.
    pub(crate) fn supersede(&self) -> Option<PendingTx> {
        self.held.lock().take()?.tx
    }

    pub(crate) fn get(&self, id: PendingTxId) -> Result<PendingTx, CoreError> {
        let held = self.held.lock();
        let held = held.as_ref().filter(|held| held.id == id);
        held.ok_or(CoreError::UnknownPendingTx(id))?.tx.clone().ok_or(CoreError::RebuildRequired)
    }

    pub(crate) fn take(&self, id: PendingTxId) -> Result<PendingTx, CoreError> {
        self.held
            .lock()
            .take_if(|held| held.id == id)
            .and_then(|held| held.tx)
            .ok_or(CoreError::UnknownPendingTx(id))
    }

    /// Checks expiry and the adapter under the same lock as the spend. A refused entry
    /// stays for [`PendingTxs::stale`] to hand out for release.
    pub(crate) fn take_spendable(
        &self,
        id: PendingTxId,
        now: Moment,
        adapter: &Arc<dyn ChainAdapter>,
    ) -> Result<PendingTx, CoreError> {
        let mut held = self.held.lock();
        let tx = held
            .as_ref()
            .filter(|held| held.id == id)
            .ok_or(CoreError::UnknownPendingTx(id))?
            .tx
            .as_ref()
            .ok_or(CoreError::RebuildRequired)?;
        if tx.is_expired(now) || !tx.is_held_by(adapter) {
            return Err(CoreError::RebuildRequired);
        }
        Ok(held.take().and_then(|held| held.tx).expect("read above under the same lock"))
    }

    pub(crate) fn stale(&self, now: Moment, adapters: &AdapterSet) -> Option<PendingTx> {
        let mut held = self.held.lock();
        held.as_mut()?.tx.take_if(|tx| {
            tx.is_expired(now)
                || !adapters.adapter(tx.chain()).is_some_and(|adapter| tx.is_held_by(adapter))
        })
    }

    /// On lock the adapters holding the reservations drop with the session, so nothing
    /// needs releasing.
    pub(crate) fn clear(&self) {
        *self.held.lock() = None;
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn view(&self) -> Option<PreparedTx> {
        let held = self.held.lock();
        let held = held.as_ref()?;
        Some(held.tx.as_ref()?.view(held.id))
    }
}

#[cfg(test)]
mod tests {
    use std::iter::once;

    use async_trait::async_trait;
    use jelly_core::{
        ChainError, ChainOutcome, ChainSyncProgress, Deadline, DerivationPath, EventSink, FeeQuote,
        KeyMaterial, KeySource, SignedTx, TxPayload, TxRequest, TxWarningKind, WatchedAddress,
        test_util::FakeClock,
    };

    use super::*;
    use crate::fixtures::preview;

    #[derive(Debug)]
    struct StandIn;

    #[async_trait]
    impl ChainAdapter for StandIn {
        async fn set_watch_set(&self, _addresses: &[WatchedAddress]) -> Result<(), ChainError> {
            Ok(())
        }

        async fn sync(
            &self,
            _deadline: Deadline,
            _events: &dyn EventSink,
        ) -> Result<ChainSyncProgress, ChainError> {
            Ok(ChainSyncProgress {
                chain: ChainId::Bitcoin,
                tip_height: None,
                blocks_left: None,
                is_history_complete: true,
            })
        }

        async fn quote_fee(&self, _request: &TxRequest) -> Result<FeeQuote, ChainError> {
            Err(ChainError::unsupported("the stand-in quotes nothing"))
        }

        async fn build_tx(&self, _request: &TxRequest) -> Result<UnsignedTx, ChainError> {
            Err(ChainError::unsupported("the stand-in builds nothing"))
        }

        fn sign_tx(&self, _tx: &UnsignedTx, _keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
            Err(ChainError::unsupported("the stand-in signs nothing"))
        }

        async fn broadcast(&self, _tx: &SignedTx) -> Result<(), ChainError> {
            Err(ChainError::unsupported("the stand-in broadcasts nothing"))
        }
    }

    fn adapter() -> Arc<dyn ChainAdapter> {
        Arc::new(StandIn)
    }

    fn published(adapter: &Arc<dyn ChainAdapter>) -> AdapterSet {
        once((ChainId::Bitcoin, ChainOutcome::Built(Arc::clone(adapter)))).collect()
    }

    fn unsigned() -> UnsignedTx {
        UnsignedTx { preview: preview(), payload: TxPayload::new(1), replaces: None }
    }

    const REVIEW: Duration = Duration::from_secs(12);

    fn at(elapsed_millis: u64) -> Moment {
        let clock = FakeClock::default();
        clock.advance(Duration::from_millis(elapsed_millis));
        Moment::now(&clock)
    }

    fn built(adapter: &Arc<dyn ChainAdapter>, built_millis: u64) -> PendingTx {
        PendingTx::new(
            vec![row()],
            unsigned(),
            Vec::new(),
            Payee::default(),
            adapter,
            at(built_millis),
            REVIEW,
        )
    }

    #[test]
    fn the_engines_warnings_are_approved_but_never_handed_to_the_signer() {
        let warning = TxWarning::new(TxWarningKind::HighFee, "The fee is high.");
        let warnings = vec![warning.clone()];
        let held = PendingTx::new(
            vec![row()],
            unsigned(),
            warnings,
            Payee::default(),
            &adapter(),
            at(0),
            REVIEW,
        );
        assert_eq!(held.unsigned.preview, unsigned().preview);

        let view = held.view(PendingTxId::from_bytes([1u8; PendingTxId::LEN]));
        assert_eq!(view.preview.warnings, [warning]);
    }

    #[test]
    fn expiry_releases_only_what_has_run_out() {
        let pending = PendingTxs::default();
        let adapter = adapter();
        let id = PendingTxId::from_bytes([1u8; PendingTxId::LEN]);
        pending.hold(id, built(&adapter, 5_000));

        assert!(pending.stale(at(16_999), &published(&adapter)).is_none());
        assert!(pending.view().is_some());
        assert!(pending.stale(at(17_000), &published(&adapter)).is_some());
        assert!(pending.view().is_none());
        assert!(matches!(pending.get(id), Err(CoreError::RebuildRequired)));
    }

    #[test]
    fn a_superseded_token_is_released_once_and_never_known_again() {
        let pending = PendingTxs::default();
        let adapter = adapter();
        let [first, second] =
            [1u8, 2].map(|byte| PendingTxId::from_bytes([byte; PendingTxId::LEN]));
        assert!(pending.supersede().is_none());
        pending.hold(first, built(&adapter, 0));
        assert!(pending.supersede().is_some());
        pending.hold(second, built(&adapter, 0));

        assert!(matches!(pending.get(first), Err(CoreError::UnknownPendingTx(_))));
        assert!(matches!(pending.take(first), Err(CoreError::UnknownPendingTx(_))));
        let spent = pending.take_spendable(first, at(0), &adapter);
        assert!(matches!(spent, Err(CoreError::UnknownPendingTx(_))));
        pending.take_spendable(second, at(0), &adapter).unwrap();
        assert!(pending.supersede().is_none());
    }

    #[test]
    fn an_expired_token_cannot_be_spent_and_waits_to_be_released() {
        let pending = PendingTxs::default();
        let adapter = adapter();
        let id = PendingTxId::from_bytes([1u8; PendingTxId::LEN]);
        pending.hold(id, built(&adapter, 0));

        assert!(matches!(
            pending.take_spendable(id, at(12_000), &adapter),
            Err(CoreError::RebuildRequired)
        ));
        assert!(
            pending.stale(at(12_000), &published(&adapter)).is_some(),
            "it is still there to release"
        );

        pending.hold(id, built(&adapter, 0));
        let last_moment = at(11_999);
        pending.take_spendable(id, last_moment, &adapter).unwrap();
        assert!(matches!(
            pending.take_spendable(id, last_moment, &adapter),
            Err(CoreError::UnknownPendingTx(_))
        ));
    }

    #[test]
    fn only_the_adapter_that_built_a_token_can_spend_it() {
        let pending = PendingTxs::default();
        let (retired, rebuilt) = (adapter(), adapter());
        let id = PendingTxId::from_bytes([1u8; PendingTxId::LEN]);
        pending.hold(id, built(&retired, 0));

        assert!(matches!(
            pending.take_spendable(id, at(0), &rebuilt),
            Err(CoreError::RebuildRequired)
        ));
        assert!(pending.stale(at(0), &published(&retired)).is_none());
        assert!(pending.stale(at(0), &published(&rebuilt)).is_some());
        assert!(pending.view().is_none());
    }

    fn row() -> AddressRow {
        AddressRow {
            id: 1,
            wallet_id: 1,
            chain: ChainId::Bitcoin,
            address: String::from("bc1qfrom"),
            source: KeySource::Derived { path: DerivationPath::new("m/84'/0'/0'/0/0") },
            script_kind: None,
            derivation_index: Some(0),
            label: None,
            has_unchecked_scripts: false,
        }
    }
}
