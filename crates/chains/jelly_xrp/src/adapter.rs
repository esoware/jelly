use std::sync::Arc;

use async_trait::async_trait;
use jelly_core::{
    Address, AddressSearch, Amount, ChainAdapter, ChainError, ChainSyncProgress, Clock,
    CursorStore, Deadline, EventSink, FeeLevel, FeeQuote, FeeSelection, KeyMaterial, LevelFee,
    PendingTracker, SendAmount, SignedTx, TxPayload, TxRequest, Undelivered, UnsignedTx,
    WatchedAddress, sole_key,
};
use parking_lot::RwLock;
use tokio::sync::Mutex;

use crate::client::{Submission, XrpClient};
use crate::config::CHAIN;
use crate::error::XrpError;
use crate::node::XrpNode;
use crate::payload::{Payment, SendKind};
use crate::preview;
use crate::send::{self, Resolved};
use crate::sign;
use crate::state::States;
use crate::sync;
use crate::watched::{self, Watched};

#[derive(Debug)]
pub struct XrpAdapter {
    client: XrpClient,
    states: States,
    clock: Arc<dyn Clock>,
    watch: RwLock<Arc<[Watched]>>,
    pass: Mutex<()>,
}

impl XrpAdapter {
    pub fn new(
        node: Arc<dyn XrpNode>,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            client: XrpClient::new(node),
            states: States::new(cursors),
            clock,
            watch: RwLock::new(Arc::from([])),
            pass: Mutex::new(()),
        }
    }

    fn watch_set(&self) -> Arc<[Watched]> {
        Arc::clone(&self.watch.read())
    }

    async fn resolve(&self, request: &TxRequest) -> Result<Resolved, XrpError> {
        let watched = self.watch_set();
        send::resolve(&self.client, &self.states, self.clock.as_ref(), &watched, request).await
    }
}

#[async_trait]
impl ChainAdapter for XrpAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let _pass = self.pass.lock().await;
        self.states.sends.ensure_readable()?;
        let resolved = watched::resolve(addresses)?;
        let address_ids: Vec<i64> = resolved.iter().map(|entry| entry.address_id).collect();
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
        let _pass = self.pass.lock().await;
        let watched = self.watch_set();
        let clock = self.clock.as_ref();
        Ok(sync::run(&self.client, &self.states, &watched, clock, deadline, events).await?)
    }

    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        let Resolved { payment, normal_fee_drops, .. } = self.resolve(request).await?;
        let fee = Amount::from(payment.fee_drops);
        Ok(FeeQuote {
            fee,
            custom: matches!(payment.kind, SendKind::Payment)
                .then_some(FeeSelection::Total { fee }),
            max_amount: (request.amount == SendAmount::Max)
                .then(|| Amount::from(payment.amount_drops)),
            levels: normal_fee_drops
                .map(|drops| LevelFee {
                    level: FeeLevel::Normal,
                    fee: Amount::from(drops),
                    target_blocks: None,
                })
                .into_iter()
                .collect(),
        })
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let Resolved { source_id, payment, .. } = self.resolve(request).await?;
        let tx = UnsignedTx {
            preview: preview::of(&payment),
            payload: TxPayload::new(payment.clone()),
            replaces: None,
        };
        if !self.states.sends.hold_alone(source_id, payment) {
            return Err(XrpError::Busy.into());
        }
        Ok(tx)
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        let key = sole_key(keys)?;
        self.states.sends.ensure_readable()?;
        let payment = Payment::of(tx)?;
        let signed = sign::sign(payment, &tx.preview, key)?;
        if !self.states.sends.attach_signed(payment, &signed)? {
            return Err(XrpError::Busy.into());
        }
        Ok(signed)
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<(), ChainError> {
        if tx.chain() != CHAIN || sign::txid(tx.raw.as_bytes()) != tx.txid.value() {
            return Err(XrpError::Invalid("The signed XRP payment is not valid.").into());
        }
        let sends = &self.states.sends;
        // Without an answer the payment still goes out, and a pass finds out how it ends.
        if let Some(held) = sends.find(&tx.txid).filter(|held| !held.is_sent())
            && self.client.ledger().await.is_ok_and(|ledger| ledger.seq >= held.payment.last_ledger)
        {
            sends.release_unsent(|other| other.payment == held.payment);
            return Err(XrpError::Expired.into());
        }
        let attempt = async |payment: Payment| match self.client.submit(&tx.raw, payment.kind).await
        {
            Ok(Submission::Accepted) => Ok(()),
            Ok(Submission::Unresolved) => {
                let error = ChainError::rpc("the server did not accept the XRP submission");
                Err(Undelivered { error, is_absent: false })
            }
            Err(error) => Err(Undelivered { is_absent: error.is_unsent(), error: error.into() }),
        };
        sends.submit(tx, attempt).await
    }

    fn address_search(&self) -> Option<&dyn AddressSearch> {
        Some(self)
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }
}

#[async_trait]
impl AddressSearch for XrpAdapter {
    /// The ledger keeps an account until its owner deletes it.
    async fn search(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        let ledger = self.client.ledger().await?;
        for address in addresses {
            if self.client.account(address.value(), &ledger).await?.is_some() {
                found(address.clone());
            }
        }
        Ok(())
    }
}

#[async_trait]
impl PendingTracker for XrpAdapter {
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let payment = Payment::of(tx)?;
        self.states.sends.release_unsent(|held| held.payment == *payment);
        Ok(())
    }
}
