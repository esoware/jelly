use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use jelly_core::{
    Address, AddressSearch, ChainAdapter, ChainError, ChainSyncProgress, Clock, CursorStore,
    CustomToken, Deadline, EventSink, FeeQuote, KeyMaterial, PendingTracker, SignedTx, TokenFacts,
    TokenReader, TxRequest, Undelivered, UnsignedTx, WatchedAddress, sole_key,
};
use parking_lot::RwLock;
use tokio::sync::Mutex as AsyncMutex;

use crate::broadcast::{self, BroadcastReply};
use crate::client::TronClient;
use crate::config::{CHAIN, TronConfig};
use crate::error::TronError;
use crate::gate::Gate;
use crate::node::TronNode;
use crate::params::ParamCache;
use crate::payload::TronPayload;
use crate::pending::Tracked;
use crate::send::{self, Inputs, Purpose};
use crate::state::States;
use crate::sync::{self, PassInputs};
use crate::token::TokenTable;
use crate::watched::{self, Watched};
use crate::{address, sign};

const TARGET: &str = "jelly::tron::adapter";

pub struct TronAdapter {
    config: TronConfig,
    client: TronClient,
    params: ParamCache,
    states: States,
    clock: Arc<dyn Clock>,
    tokens: TokenTable,
    watch: RwLock<Arc<[Watched]>>,
    pass: AsyncMutex<HashMap<i64, Gate>>,
    is_hurried: AtomicBool,
}

impl fmt::Debug for TronAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TronAdapter")
            .field("watched", &self.watch.read().len())
            .field("in_flight", &self.states.sends.all().len())
            .finish_non_exhaustive()
    }
}

impl TronAdapter {
    pub fn new(
        node: Arc<dyn TronNode>,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
        tokens: &[CustomToken],
    ) -> Self {
        let tokens = TokenTable::new(tokens);
        Self {
            config: TronConfig::default(),
            client: TronClient::new(node),
            params: ParamCache::default(),
            states: States::new(cursors, &tokens),
            clock,
            tokens,
            watch: RwLock::new(Arc::from([])),
            pass: AsyncMutex::new(HashMap::new()),
            is_hurried: AtomicBool::new(false),
        }
    }

    #[cfg(feature = "test-util")]
    #[must_use]
    pub const fn config(mut self, config: TronConfig) -> Self {
        self.config = config;
        self
    }

    #[cfg(feature = "test-util")]
    pub fn in_flight(&self) -> usize {
        self.states.sends.all().len()
    }

    fn watch_set(&self) -> Arc<[Watched]> {
        Arc::clone(&self.watch.read())
    }

    async fn resolve(
        &self,
        request: &TxRequest,
        purpose: Purpose,
    ) -> Result<send::Plan, TronError> {
        let address_id = request.sole_source().ok_or(TronError::NotOneSource)?;
        self.states.sends.ensure_readable()?;
        let watched = self.watch_set();
        let sender = watched
            .iter()
            .find(|entry| entry.address_id == address_id)
            .ok_or(TronError::NotWatched { address_id })?;
        let inputs = Inputs {
            client: &self.client,
            config: &self.config,
            params: self.params.get(&self.client, self.clock.as_ref()).await,
            tokens: &self.tokens,
            clock: self.clock.as_ref(),
            states: &self.states,
        };
        send::resolve(&inputs, request, sender, purpose).await
    }

    async fn deliver(&self, tx: &SignedTx) -> Result<(), Undelivered> {
        match broadcast::deliver(&self.client, tx.raw.as_bytes()).await {
            Ok(BroadcastReply::Accepted { txid: echoed, .. }) => {
                // Harmless, since follow-up only asks about our own txid.
                if echoed.is_some_and(|echoed| !echoed.is_empty() && echoed != tx.txid.value()) {
                    tracing::warn!(
                        target: TARGET,
                        "the endpoint echoed a txid other than the one it was sent"
                    );
                }
                Ok(())
            }
            Ok(BroadcastReply::Refused { rejection, .. }) => Err(Undelivered {
                is_absent: rejection.retry.proves_absent(),
                error: TronError::Rejected(rejection).into(),
            }),
            Err(error) => Err(Undelivered { is_absent: error.is_unsent(), error: error.into() }),
        }
    }
}

#[async_trait]
impl ChainAdapter for TronAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let _pass = self.pass.lock().await;
        let resolved = watched::resolve(addresses)?;
        let ids: Vec<i64> = resolved.iter().map(|entry| entry.address_id).collect();
        self.states.sends.ensure_readable()?;
        let current = self.watch_set();
        let admitted: Vec<i64> = resolved
            .iter()
            .filter(|entry| !current.contains(entry))
            .map(|entry| entry.address_id)
            .collect();
        if !admitted.is_empty() {
            self.states.sends.load(&admitted).await.map_err(TronError::from)?;
            self.states.load(&admitted).await?;
        }
        self.states.retain(&ids);
        *self.watch.write() = Arc::from(resolved);
        Ok(())
    }

    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        let mut gates = self.pass.lock().await;
        self.states.sends.ensure_readable().map_err(TronError::from)?;
        if self.is_hurried.swap(false, Ordering::AcqRel) {
            gates.values_mut().for_each(Gate::hurry);
        }
        let watched = self.watch_set();
        self.states.load(&watched.iter().map(|entry| entry.address_id).collect::<Vec<_>>()).await?;
        let inputs = PassInputs {
            client: &self.client,
            config: &self.config,
            states: &self.states,
            tokens: &self.tokens,
            clock: self.clock.as_ref(),
        };
        Ok(sync::run(&inputs, &watched, &mut gates, deadline, events).await?)
    }

    fn hurry(&self) {
        self.is_hurried.store(true, Ordering::Release);
    }

    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        let plan = self.resolve(request, Purpose::Quote).await?;
        Ok(plan.quote(request.amount, &self.tokens)?)
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let plan = self.resolve(request, Purpose::Build).await?;
        Ok(plan.unsigned(&self.tokens)?)
    }

    /// Tracks in memory only, since a build that's never broadcast isn't a transaction.
    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        let (facts, signed) = sign::sign(tx, sole_key(keys)?, &self.tokens)?;
        self.states.sends.ensure_readable()?;
        let address_id = self
            .watch_set()
            .iter()
            .find(|entry| entry.body == facts.owner)
            .map(|entry| entry.address_id)
            .ok_or(TronError::OwnerNotWatched)?;
        let send = Tracked {
            txid: signed.txid.value().to_owned(),
            address_id,
            owner: facts.owner.to_string(),
            recipient: facts.recipient.to_string(),
            asset: facts.asset,
            amount: facts.amount,
            expiration_millis: facts.header.expiration_millis,
            raw: hex::encode(signed.raw.as_bytes()),
            height: None,
        };
        Ok(self.states.sends.track(vec![address_id], send, signed))
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<(), ChainError> {
        let chain = tx.chain();
        if chain != CHAIN {
            return Err(TronError::ForeignChain { chain }.into());
        }
        self.states.sends.submit(tx, async |_send| self.deliver(tx).await).await
    }

    fn address_search(&self) -> Option<&dyn AddressSearch> {
        Some(self)
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }

    fn token_reader(&self) -> Option<&dyn TokenReader> {
        Some(self)
    }
}

#[async_trait]
impl TokenReader for TronAdapter {
    async fn token_facts(&self, contract: &str) -> Result<Option<TokenFacts>, ChainError> {
        let contract = address::Body::parse("the token", contract)?;
        Ok(self.client.token_facts(&contract).await?)
    }
}

#[async_trait]
impl AddressSearch for TronAdapter {
    /// Keyless endpoints take a few requests a second, and each address takes several.
    fn gap_limit(&self) -> u32 {
        5
    }

    /// Tokens alone don't activate an account.
    async fn search(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        let now_millis = self.clock.now_millis().ok().and_then(|now| i64::try_from(now).ok());
        let head = self.client.newest_head(now_millis).await?;
        for address in addresses {
            let body = address::Body::parse("searched address", address.value())?;
            let account = self.client.account(address.value(), &head).await?;
            let mut is_used = account.is_activated();
            for &token in self.tokens.all() {
                if is_used {
                    break;
                }
                is_used = match self.client.token_balance(&body, token, &head).await {
                    Ok(balance) => !balance.is_zero(),
                    // The contract's own fault.
                    Err(TronError::CallFailed { .. }) => false,
                    Err(error) => return Err(error.into()),
                };
            }
            if is_used {
                found(address.clone());
            }
        }
        Ok(())
    }
}

#[async_trait]
impl PendingTracker for TronAdapter {
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let txid = TronPayload::of(tx)?.txid_hex();
        self.states.sends.release_unsent(|held| held.payment.txid == txid);
        Ok(())
    }
}
