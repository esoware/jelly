use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use jelly_core::{
    Address, AddressSearch, Amount, ChainAdapter, ChainError, ChainSyncProgress, Clock,
    CursorStore, Deadline, EventSink, FeeLevel, FeeQuote, FeeSelection, KeyMaterial, LevelFee,
    PendingTracker, SendAmount, SignedTx, TxPayload, TxRequest, UnsignedTx, WatchedAddress,
};
use parking_lot::RwLock;
use tokio::sync::Mutex;

use crate::client::ZcashClient;
use crate::config::CHAIN;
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

    /// Any error but [`ChainError::Unresolved`] means no endpoint read this attempt.
    async fn submit(&self, tx: &SignedTx, can_have_landed: bool) -> Result<(), ChainError> {
        self.states.ensure_readable()?;
        let decoded = sign::decode(tx.raw.as_bytes())
            .ok()
            .filter(|decoded| tx.chain() == CHAIN && decoded.txid().to_string() == tx.txid.value())
            .ok_or(ZcashError::Internal("a signed Zcash transaction does not match its txid"))?;
        let payment = self.states.signed_payment(tx)?;
        let checked = async {
            if !sign::matches_payment(&decoded, &payment) {
                return Err(ZcashError::Internal(
                    "a signed Zcash transaction does not match its payment",
                ));
            }
            let tip = self.client.signing_tip(self.clock.as_ref()).await?;
            if tip.height >= payment.expiry_height || tip.branch != decoded.consensus_branch_id() {
                return Err(ZcashError::Expired);
            }
            self.states.mark_sent(&payment).await
        };
        if let Err(error) = checked.await {
            // Nothing reached the network and the engine never resubmits a refused payment,
            // so holding its coins would only block the next one.
            self.states.release_unsent(&payment);
            return Err(error.into());
        }
        let txid = tx.txid.value();
        self.submitted.write().insert(txid.to_owned());
        let raw_hex = hex::encode(tx.raw.as_bytes());
        let Err(error) = self.client.broadcast(&raw_hex, txid).await else {
            return Ok(());
        };
        // A pass sends a stored payment again, so one the user is told wasn't sent has to go.
        if !can_have_landed && error.is_unsent() && self.states.withdraw(&payment).await.is_ok() {
            self.submitted.write().remove(txid);
            return Err(error.into());
        }
        Err(ChainError::unresolved(error))
    }

    async fn resolve(&self, request: &TxRequest) -> Result<Resolved, ZcashError> {
        let watched = self.watch_set();
        send::resolve(&self.client, &self.states, self.clock.as_ref(), &watched, request).await
    }
}

#[async_trait]
impl ChainAdapter for ZcashAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let _guard = self.gate.lock().await;
        self.states.ensure_readable()?;
        let resolved = watched::resolve(addresses)?;
        let address_ids: Vec<i64> = resolved.iter().map(|entry| entry.address_id).collect();
        let current = self.watch_set();
        let admitted: Vec<i64> = resolved
            .iter()
            .filter(|entry| !current.contains(entry))
            .map(|entry| entry.address_id)
            .collect();
        if !admitted.is_empty() {
            self.states.load(&admitted).await?;
        }
        self.states.retain(&address_ids);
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
        let progressed = sync::run(
            &self.client,
            &self.states,
            &watched,
            &mut progress,
            self.clock.as_ref(),
            deadline,
            events,
        );
        Ok(progressed.await?)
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
        let tx = UnsignedTx {
            preview: preview::of(&payment),
            payload: TxPayload::new(payment.clone()),
            replaces: None,
        };
        self.states.hold(&payment);
        Ok(tx)
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        self.states.ensure_readable()?;
        let payment = Payment::of(tx)?;
        let signed = sign::sign(payment, &tx.preview, keys)?;
        self.states.attach_signed(payment, &signed)?;
        Ok(signed)
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<(), ChainError> {
        let _guard = self.gate.lock().await;
        let txid = tx.txid.value();
        let can_have_landed = self.submitted.read().contains(txid) || self.states.is_own_send(txid);
        match self.submit(tx, can_have_landed).await {
            Ok(()) => Ok(()),
            Err(error) if can_have_landed && !matches!(error, ChainError::Unresolved(_)) => {
                Err(ChainError::unresolved(error))
            }
            Err(error) => Err(error),
        }
    }

    fn address_search(&self) -> Option<&dyn AddressSearch> {
        Some(self)
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }
}

#[async_trait]
impl AddressSearch for ZcashAdapter {
    async fn search(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        for address in addresses {
            if !self.client.is_unused(address.value()).await? {
                found(address.clone());
            }
        }
        Ok(())
    }
}

#[async_trait]
impl PendingTracker for ZcashAdapter {
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let _guard = self.gate.lock().await;
        self.states.release_unsent(Payment::of(tx)?);
        Ok(())
    }
}
