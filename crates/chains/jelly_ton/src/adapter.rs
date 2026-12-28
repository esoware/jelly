use std::sync::Arc;
use std::{iter, mem};

use async_trait::async_trait;
use jelly_core::{
    Address, AddressSearch, Amount, ChainAdapter, ChainError, ChainSyncProgress, Clock,
    CursorStore, CustomToken, Deadline, EventSink, FeeQuote, KeyMaterial, PendingTracker,
    ScriptProbe, SendBookError, SignedTx, TokenFacts, TokenReader, TxPayload, TxRequest,
    Undelivered, UnsignedTx, WatchedAddress, sole_key,
};
use parking_lot::RwLock;
use tokio::sync::Mutex;

use crate::address::TonDestination;
use crate::client::TonClient;
use crate::config::CHAIN;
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

const TARGET: &str = "jelly::ton::probe";

#[derive(Debug)]
pub struct TonAdapter {
    client: TonClient,
    states: States,
    clock: Arc<dyn Clock>,
    watch: RwLock<Arc<[Watched]>>,
    pass: Mutex<()>,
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
            pass: Mutex::new(()),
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

    fn check(&self, tx: &SignedTx) -> Result<(), TonError> {
        if tx.chain() != CHAIN {
            return Err(TonError::Invalid("The signed TON payment is not valid."));
        }
        self.states.sends.ensure_readable()?;
        let held = self.states.sends.find(&tx.txid).ok_or(SendBookError::NotHeld)?;
        held.payment.ensure_unexpired(self.clock.as_ref())?;
        sign::verify(&held.payment, tx)
    }
}

#[async_trait]
impl ChainAdapter for TonAdapter {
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
        let tx = UnsignedTx {
            preview: preview::of(&payment),
            payload: TxPayload::new(payment.clone()),
            replaces: None,
        };
        if !self.states.sends.hold_alone(source_id, payment) {
            return Err(TonError::Busy.into());
        }
        Ok(tx)
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        let key = sole_key(keys)?;
        self.states.sends.ensure_readable()?;
        let payment = Payment::of(tx)?;
        payment
            .ensure_unexpired(self.clock.as_ref())
            .inspect_err(|_| self.states.sends.release_unsent(|held| held.payment == *payment))?;
        let signed = sign::sign(payment, &tx.preview, key)?;
        if !self.states.sends.attach_signed(payment, &signed)? {
            return Err(TonError::Busy.into());
        }
        Ok(signed)
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<(), ChainError> {
        let sends = &self.states.sends;
        if let Err(error) = self.check(tx) {
            return Err(sends.give_up(&tx.txid, error));
        }
        let attempt = async |_payment| {
            let sent = self.client.broadcast(&tx.raw).await;
            sent.map_err(|error| Undelivered { is_absent: error.is_unsent(), error: error.into() })
        };
        sends.submit(tx, attempt).await
    }

    fn address_search(&self) -> Option<&dyn AddressSearch> {
        Some(self)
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

#[async_trait]
impl AddressSearch for TonAdapter {
    /// Keyless servers take a request a second, and each address takes several.
    fn gap_limit(&self) -> u32 {
        5
    }

    async fn search(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        self.find_used(addresses, found).await
    }
}

/// A wallet that only ever received jettons has no Gram history, so its deployed jetton wallet is
/// the only sign of use. Calls are paced, so an address is asked about no further once it shows
/// one, and the likeliest signs come first.
#[async_trait]
impl ScriptProbe for TonAdapter {
    async fn used(&self, addresses: &[Address]) -> Result<Vec<Address>, ChainError> {
        let used = parking_lot::Mutex::new(Vec::new());
        let outcome = self.find_used(addresses, &|address| used.lock().push(address)).await;
        let used = used.into_inner();
        match outcome {
            Err(error) if used.is_empty() => Err(error),
            Err(error) => {
                tracing::warn!(target: TARGET, %error, "not every wallet version could be checked");
                Ok(used)
            }
            Ok(()) => Ok(used),
        }
    }

    async fn find_used(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        let mut unused = Vec::with_capacity(addresses.len());
        for address in addresses {
            let invalid = TonError::Invalid("The TON address is not valid.");
            let owner = TonDestination::parse(address.value()).map_err(|_| invalid)?.address;
            unused.push((address, owner));
        }
        let mut failure = None;
        for token in iter::once(None).chain(LISTED.into_iter().map(Some)) {
            for (address, owner) in mem::take(&mut unused) {
                let account = match token {
                    None => Some(owner.clone()),
                    Some(token) => listed_wallet(token.into(), &owner)?,
                };
                let Some(account) = account else { continue };
                match self.client.is_used(&account).await {
                    Ok(Some(true)) => found(address.clone()),
                    Ok(Some(false)) => unused.push((address, owner)),
                    Ok(None) => {}
                    Err(error) => {
                        failure.get_or_insert(error);
                        unused.push((address, owner));
                    }
                }
            }
        }
        failure.map_or(Ok(()), |error| Err(error.into()))
    }
}
