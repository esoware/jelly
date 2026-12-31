use std::sync::Arc;

use async_trait::async_trait;
use jelly_core::{
    Amount, ChainAdapter, ChainError, ChainSyncProgress, Clock, CursorStore, Deadline, EventSink,
    FeeLevel, FeeQuote, FeeSelection, KeyMaterial, LevelFee, PendingTracker, SendAmount, SignedTx,
    TxId, TxPayload, TxRequest, Undelivered, UnsignedTx, WatchedAddress,
};
use parking_lot::RwLock;
use tokio::sync::Mutex;

use crate::client::ZcashClient;
use crate::error::ZcashError;
use crate::node::ZcashNode;
use crate::payload::Payment;
use crate::preview;
use crate::send::{self, Resolved};
use crate::sign;
use crate::state::States;
use crate::sync::{self, Progress};
use crate::watched::{self, Watched};

#[derive(Debug)]
pub struct ZcashAdapter {
    client: ZcashClient,
    states: States,
    clock: Arc<dyn Clock>,
    watch: RwLock<Arc<[Watched]>>,
    gate: Mutex<Progress>,
}

impl ZcashAdapter {
    pub fn new(
        node: Arc<dyn ZcashNode>,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            client: ZcashClient::new(node),
            states: States::new(cursors),
            clock,
            watch: RwLock::new(Arc::from([])),
            gate: Mutex::default(),
        }
    }

    fn watch_set(&self) -> Arc<[Watched]> {
        Arc::clone(&self.watch.read())
    }

    async fn resolve(&self, request: &TxRequest) -> Result<Resolved, ZcashError> {
        let watched = self.watch_set();
        let resolved =
            send::resolve(&self.client, &self.states, self.clock.as_ref(), &watched, request).await;
        // An answer that can't be right is asked for again at the next try.
        if matches!(resolved, Err(ZcashError::Protocol)) {
            self.client.forget_coins().await;
        }
        resolved
    }
}

#[async_trait]
impl ChainAdapter for ZcashAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let _guard = self.gate.lock().await;
        let resolved = watched::resolve(addresses)?;
        let address_ids: Vec<i64> = resolved.iter().map(|entry| entry.address_id).collect();
        self.states.sends.ensure_readable()?;
        let current = self.watch_set();
        let admitted: Vec<i64> = resolved
            .iter()
            .filter(|entry| !current.contains(entry))
            .map(|entry| entry.address_id)
            .collect();
        if !admitted.is_empty() {
            self.states.sends.load(&admitted).await?;
        }
        self.states.sends.retain(&address_ids);
        *self.watch.write() = Arc::from(resolved);
        Ok(())
    }

    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        let mut progress = self.gate.lock().await;
        let watched = self.watch_set();
        sync::run(
            &self.client,
            &self.states,
            &watched,
            &mut progress,
            self.clock.as_ref(),
            deadline,
            events,
        )
        .await
        .map_err(ChainError::from)
    }

    /// The custom fee excludes dropped change, so choosing it rebuilds the same
    /// transaction.
    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        let Resolved { payment, normal_fee_zat } = self.resolve(request).await?;
        let paid_zat = payment.fee_zat - payment.dropped_change_zat;
        Ok(FeeQuote {
            fee: Amount::from(payment.fee_zat),
            custom: Some(FeeSelection::Total { fee: Amount::from(paid_zat) }),
            max_amount: (request.amount == SendAmount::Max)
                .then(|| Amount::from(payment.amount_zat)),
            levels: normal_fee_zat
                .map(|zat| LevelFee {
                    level: FeeLevel::Normal,
                    fee: Amount::from(zat),
                    target_blocks: None,
                })
                .into_iter()
                .collect(),
        })
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let _guard = self.gate.lock().await;
        let Resolved { payment, .. } = self.resolve(request).await?;
        let preview = preview::of(&payment);
        Ok(UnsignedTx { preview, payload: TxPayload::new(payment), replaces: None })
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        self.states.sends.ensure_readable()?;
        let payment = Payment::of(tx)?;
        let signed = sign::sign(payment, &tx.preview, keys)?;
        let address_ids = payment.sources.iter().map(|source| source.address_id).collect();
        Ok(self.states.sends.track(address_ids, payment.clone(), signed))
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<TxId, ChainError> {
        let _guard = self.gate.lock().await;
        let attempt = async |payment: Payment| {
            let absent = |error: ZcashError| Undelivered { error: error.into(), is_absent: true };
            self.client.forget_coins().await;
            let tip = self.client.signing_tip(self.clock.as_ref()).await.map_err(absent)?;
            if tip.height >= payment.expiry_height || tip.branch != payment.branch() {
                return Err(absent(ZcashError::Expired));
            }
            let raw_hex = hex::encode(tx.raw.as_bytes());
            let delivered = self.client.broadcast(&raw_hex, tx.txid.value()).await;
            delivered
                .map_err(|error| Undelivered { is_absent: error.is_unsent(), error: error.into() })
        };
        self.states.sends.submit(tx, attempt).await
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }
}

#[async_trait]
impl PendingTracker for ZcashAdapter {
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let payment = Payment::of(tx)?;
        self.states.sends.release_unsent(|held| held.payment == *payment);
        Ok(())
    }
}
