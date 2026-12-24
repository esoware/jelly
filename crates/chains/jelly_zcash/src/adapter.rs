use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use jelly_core::{
    Amount, ChainAdapter, ChainError, ChainId, ChainSyncProgress, Clock, CursorStore, Deadline,
    EventSink, FeeLevel, FeeQuote, FeeSelection, KeyMaterial, LevelFee, PendingTracker, SendAmount,
    SignedTx, TxId, TxRequest, UnsignedTx, WatchedAddress,
};
use parking_lot::RwLock;
use tokio::sync::Mutex;
use tokio::time::timeout;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::bundle::{OutPoint, TxOut};

use crate::client::ZcashClient;
use crate::config::CHAIN;
use crate::error::ZcashError;
use crate::node::ZcashNode;
use crate::payload::Payment;
use crate::pending::SignedHex;
use crate::preview;
use crate::send::{self, Inputs, Resolved};
use crate::sign;
use crate::state::States;
use crate::sync;
use crate::watched::{self, Watched};

#[derive(Debug)]
pub struct ZcashAdapter {
    client: ZcashClient,
    states: States,
    clock: Arc<dyn Clock>,
    watch: RwLock<Arc<[Watched]>>,
    /// The map holds previous outputs of history transactions not yet summarized, so a
    /// transaction with more inputs than one pass can fetch resumes on the next pass.
    gate: Mutex<BTreeMap<OutPoint, TxOut<Zatoshis>>>,
    /// Txids an endpoint may have read this session. `states` forgets one once it settles.
    submitted: RwLock<BTreeSet<String>>,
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
            submitted: RwLock::default(),
        }
    }

    fn watch_set(&self) -> Arc<[Watched]> {
        Arc::clone(&self.watch.read())
    }

    /// Fails with anything but [`ChainError::Unresolved`] only when this attempt reached no
    /// endpoint. `may_have_landed` says whether an earlier one could have.
    async fn submit(&self, tx: &SignedTx, may_have_landed: bool) -> Result<(), ChainError> {
        self.states.ensure_readable()?;
        let decoded = sign::decode(tx.raw.as_bytes())
            .ok()
            .filter(|decoded| tx.chain() == CHAIN && decoded.txid().to_string() == tx.txid.value())
            .ok_or(ZcashError::Internal("a signed Zcash transaction does not match its txid"))?;
        let presented = SignedHex::from(tx);
        let payment = self.states.signed_payment(&presented)?;
        let checked = async {
            if !sign::matches_payment(&decoded, &payment) {
                return Err(ZcashError::Internal(
                    "a signed Zcash transaction does not match its payment",
                ));
            }
            let tip = self.client.signing_tip(self.clock.as_ref()).await?;
            if tip.height >= payment.expiry_height || tip.branch != payment.branch() {
                return Err(ZcashError::Invalid("This Zcash payment has expired. Build it again."));
            }
            self.states.mark_sent(&payment).await
        };
        if let Err(error) = checked.await {
            // Nothing reached the network and the engine never resubmits a refused payment,
            // so holding its coins would only block the next one.
            self.states.release_unsent(&payment);
            return Err(error.into());
        }
        self.submitted.write().insert(presented.txid.clone());
        let Err(error) = self.client.broadcast(&presented.raw_hex, &presented.txid).await else {
            return Ok(());
        };
        // No pass resends a payment, so one that no endpoint read is simply not sent.
        if !may_have_landed && error.is_unsent() && self.states.withdraw(&payment).await.is_ok() {
            self.submitted.write().remove(&presented.txid);
            return Err(error.into());
        }
        Err(ChainError::unresolved(error))
    }

    async fn resolve(&self, request: &TxRequest) -> Result<Resolved, ZcashError> {
        let watched = self.watch_set();
        let inputs = Inputs {
            client: &self.client,
            states: &self.states,
            clock: self.clock.as_ref(),
            watched: &watched,
        };
        send::resolve(&inputs, request).await
    }
}

#[async_trait]
impl ChainAdapter for ZcashAdapter {
    fn chain(&self) -> ChainId {
        CHAIN
    }

    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let _guard = self.gate.lock().await;
        let resolved = watched::resolve(addresses)?;
        let address_ids: Vec<i64> = resolved.iter().map(|entry| entry.address_id).collect();
        let current = self.watch_set();
        let admitted: Vec<i64> = resolved
            .iter()
            .filter(|entry| !current.contains(entry))
            .map(|entry| entry.address_id)
            .collect();
        self.states.load(&address_ids, &admitted).await?;
        *self.watch.write() = Arc::from(resolved);
        Ok(())
    }

    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        let running = async {
            let mut fetched_previous_outputs = self.gate.lock().await;
            let watched = self.watch_set();
            sync::run(
                &self.client,
                &self.states,
                &watched,
                &mut fetched_previous_outputs,
                self.clock.as_ref(),
                deadline,
                events,
            )
            .await
        };
        timeout(deadline.cutoff(self.clock.as_ref()), running)
            .await
            .map_err(|_| ChainError::endpoints_down(CHAIN, "Zcash sync", Vec::new()))?
            .map_err(ChainError::from)
    }

    /// The custom fee excludes dropped change, so choosing it rebuilds the same
    /// transaction.
    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        let _guard = self.gate.lock().await;
        let Resolved { payment, normal_fee_zat } = self.resolve(request).await?;
        let paid_zat = payment.fee_zat - payment.dropped_change_zat;
        Ok(FeeQuote {
            fee: Amount::from(payment.fee_zat),
            custom: Some(FeeSelection::Total { fee: Amount::from(paid_zat) }),
            max_amount: (request.amount == SendAmount::Max)
                .then(|| Amount::from(payment.amount_zat)),
            levels: normal_fee_zat
                .map(|zat| LevelFee { level: FeeLevel::Normal, fee: Amount::from(zat) })
                .into_iter()
                .collect(),
        })
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let _guard = self.gate.lock().await;
        let Resolved { payment, .. } = self.resolve(request).await?;
        let tx = UnsignedTx { preview: preview::of(&payment), payload: payment.encode() };
        self.states.hold(&payment);
        Ok(tx)
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        self.states.ensure_readable()?;
        let payment = Payment::decode(&tx.payload)?;
        let signed = sign::sign(&payment, &tx.preview, keys)?;
        self.states.attach_signed(&payment, &signed)?;
        Ok(signed)
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<TxId, ChainError> {
        let _guard = self.gate.lock().await;
        let txid = tx.txid.value();
        let may_have_landed = self.submitted.read().contains(txid) || self.states.is_own_send(txid);
        match self.submit(tx, may_have_landed).await {
            Ok(()) => Ok(tx.txid.clone()),
            Err(error) if may_have_landed && !matches!(error, ChainError::Unresolved(_)) => {
                Err(ChainError::unresolved(error))
            }
            Err(error) => Err(error),
        }
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }
}

#[async_trait]
impl PendingTracker for ZcashAdapter {
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let _guard = self.gate.lock().await;
        let payment = Payment::decode(&tx.payload)?;
        self.states.release_unsent(&payment);
        Ok(())
    }
}
