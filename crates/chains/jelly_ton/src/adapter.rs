use std::future::pending;
use std::iter::once;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use jelly_core::{
    Address, Amount, ChainAdapter, ChainError, ChainSyncProgress, Clock, CursorStore, CustomToken,
    Deadline, EventSink, FeeQuote, KeyMaterial, PendingTracker, ScriptProbe, SignedTx, TokenFacts,
    TokenReader, TxId, TxPayload, TxRequest, Undelivered, UnsignedTx, WatchedAddress, sole_key,
};
use parking_lot::RwLock;
use tokio::sync::Mutex;

use crate::address::TonDestination;
use crate::client::TonClient;
use crate::error::TonError;
use crate::jetton::{LISTED, listed_wallet};
use crate::node::TonNode;
use crate::payload::Payment;
use crate::preview;
use crate::send::{self, Inputs};
use crate::sign;
use crate::state::States;
use crate::sync;
use crate::watched::{self, Watched};

#[derive(Debug)]
pub struct TonAdapter {
    client: TonClient,
    states: States,
    clock: Arc<dyn Clock>,
    watch: RwLock<Arc<[Watched]>>,
    gate: Mutex<()>,
    /// Lets overlapping quotes reuse each other's reads. A build never takes it, since a quote can
    /// hang.
    quoting: Mutex<()>,
}

impl TonAdapter {
    pub fn new(
        node: Arc<dyn TonNode>,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
        tokens: Vec<CustomToken>,
    ) -> Self {
        Self {
            client: TonClient::new(node),
            states: States::new(cursors, tokens),
            clock,
            watch: RwLock::new(Arc::from([])),
            gate: Mutex::new(()),
            quoting: Mutex::new(()),
        }
    }

    fn watch_set(&self) -> Arc<[Watched]> {
        Arc::clone(&self.watch.read())
    }

    async fn resolve(&self, request: &TxRequest) -> Result<(i64, Payment), TonError> {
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
impl ChainAdapter for TonAdapter {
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
        self.states.sends.load(&admitted).await?;
        self.states.sends.retain(&address_ids);
        *self.watch.write() = Arc::from(resolved);
        Ok(())
    }

    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        let _guard = self.gate.lock().await;
        self.states.is_behind.store(false, Ordering::Release);
        let watched = self.watch_set();
        let clock = self.clock.as_ref();
        Ok(sync::run(&self.client, &self.states, &watched, clock, deadline, events).await?)
    }

    async fn wait_activity(&self) {
        if !self.states.is_behind.load(Ordering::Acquire) {
            pending::<()>().await;
        }
    }

    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        let _quoting = self.quoting.lock().await;
        let (_, payment) = self.resolve(request).await?;
        Ok(FeeQuote {
            fee: Amount::from(payment.cost_nanogram()),
            custom: None,
            max_amount: payment.is_max.then(|| payment.amount()),
            levels: Vec::new(),
        })
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let (source_id, payment) = self.resolve(request).await?;
        if !self.states.sends.hold_alone(source_id, payment.clone()) {
            return Err(TonError::Busy.into());
        }
        Ok(UnsignedTx {
            preview: preview::of(&payment),
            payload: TxPayload::new(payment),
            replaces: None,
        })
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        let key = sole_key(keys)?;
        let payment = Payment::of(tx)?;
        payment.ensure_unexpired(self.clock.as_ref())?;
        let signed = sign::sign(payment, &tx.preview, key)?;
        self.states.sends.attach_signed(payment, &signed)?;
        Ok(signed)
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<TxId, ChainError> {
        let attempt = async |payment: Payment| {
            self.states.forget_sources();
            if let Err(error) = payment.ensure_unexpired(self.clock.as_ref()) {
                return Err(Undelivered { error: error.into(), is_absent: true });
            }
            self.client.broadcast(&tx.raw).await.map_err(|error| Undelivered {
                is_absent: matches!(&error, TonError::Net(error) if error.is_unsent()),
                error: error.into(),
            })
        };
        self.states.sends.submit(tx, attempt).await
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }

    fn script_probe(&self) -> Option<&dyn ScriptProbe> {
        Some(self)
    }

    fn token_reader(&self) -> Option<&dyn TokenReader> {
        Some(self)
    }
}

#[async_trait]
impl TokenReader for TonAdapter {
    async fn token_facts(&self, contract: &str) -> Result<Option<TokenFacts>, ChainError> {
        let master = TonDestination::parse(contract).map_err(ChainError::invalid_address)?.address;
        Ok(self.client.token_facts(&master).await?)
    }
}

#[async_trait]
impl PendingTracker for TonAdapter {
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let payment = Payment::of(tx)?;
        self.states.sends.release_unsent(|held| held.payment == *payment);
        Ok(())
    }
}

/// A wallet that only ever received jettons has no Gram history, so its deployed jetton
/// wallet is the only sign of use. Calls are paced, so the probe stops at the first sign.
#[async_trait]
impl ScriptProbe for TonAdapter {
    async fn used(&self, addresses: &[Address]) -> Result<Vec<Address>, ChainError> {
        let mut used = Vec::new();
        let mut failure = None;
        for address in addresses {
            let invalid = TonError::Invalid("The TON address is not valid.");
            let owner = TonDestination::parse(address.value()).map_err(|_| invalid)?.address;
            let wallets = LISTED.into_iter().map(|token| listed_wallet(token, &owner));
            for account in once(Ok(owner.clone())).chain(wallets) {
                match self.client.is_used(&account?).await {
                    Ok(true) => {
                        used.push(address.clone());
                        break;
                    }
                    Ok(false) => {}
                    Err(error) => failure = Some(error),
                }
            }
        }
        match failure {
            Some(error) if used.is_empty() => Err(error.into()),
            Some(_) | None => Ok(used),
        }
    }
}
