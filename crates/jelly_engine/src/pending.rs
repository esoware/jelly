use std::ptr;
use std::sync::{Arc, Weak};
use std::time::Duration;

use jelly_core::{ChainAdapter, ChainId, PendingTxId, TxPreview, TxWarning, UnsignedTx};
use jelly_store::AddressRow;
use serde::Serialize;

use crate::contact::KnownParty;
use crate::session::Moment;

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedTx {
    pub id: PendingTxId,
    pub preview: TxPreview,
    /// Whose address the preview's `to` is.
    pub payee: Option<KnownParty>,
}

/// The preview is the only copy of the chain, asset, and amounts, because the user approved it.
///
/// `unsigned` stays exactly as the adapter built it, because a signer may rebuild the
/// preview from the payload and refuse one that differs. The engine's own warnings join
/// only the preview the user sees.
#[derive(Debug, Clone)]
pub(crate) struct PendingTx {
    pub(crate) id: PendingTxId,
    /// In the preview's source order.
    pub(crate) signers: Vec<AddressRow>,
    pub(crate) record_address_id: i64,
    pub(crate) unsigned: UnsignedTx,
    engine_warnings: Vec<TxWarning>,
    /// Weak, so it never keeps a retired adapter alive.
    pub(crate) adapter: Weak<dyn ChainAdapter>,
    built_at: Moment,
    /// Once it's over, the next prepare or submit releases the reservations, not a timer.
    review: Duration,
}

impl PendingTx {
    pub(crate) fn new(
        id: PendingTxId,
        signers: Vec<AddressRow>,
        unsigned: UnsignedTx,
        engine_warnings: Vec<TxWarning>,
        adapter: &Arc<dyn ChainAdapter>,
        built_at: Moment,
        review: Duration,
    ) -> Self {
        let record_address_id = signers.first().expect("a preview names at least one source").id;
        Self {
            id,
            signers,
            record_address_id,
            unsigned,
            engine_warnings,
            adapter: Arc::downgrade(adapter),
            built_at,
            review,
        }
    }

    pub(crate) fn is_held_by(&self, adapter: &Arc<dyn ChainAdapter>) -> bool {
        ptr::addr_eq(self.adapter.as_ptr(), Arc::as_ptr(adapter))
    }

    pub(crate) const fn preview(&self) -> &TxPreview {
        &self.unsigned.preview
    }

    pub(crate) const fn chain(&self) -> ChainId {
        self.unsigned.chain()
    }

    pub(crate) fn view(&self) -> PreparedTx {
        let mut preview = self.unsigned.preview.clone();
        preview.warnings.extend(self.engine_warnings.iter().cloned());
        PreparedTx { id: self.id, preview, payee: None }
    }

    pub(crate) fn is_expired(&self, now: Moment) -> bool {
        now.since(self.built_at) >= self.review
    }
}
