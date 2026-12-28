mod draft;
mod replacing;
mod search;

use std::fmt;
use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::Duration;

use alloy::primitives::{Address, B256};
use async_trait::async_trait;
use jelly_core::{
    AddressSearch, ChainAdapter, ChainError, ChainSyncProgress, Clock, CursorStore, CustomToken,
    Deadline, EventSink, FeeBump, FeeQuote, KeyMaterial, PendingTracker, RawTx, SignedTx,
    TokenFacts, TokenReader, TxCancel, TxId, TxRequest, UnsignedTx, WatchedAddress, sole_key,
};
use jelly_net::{Pool, WsClient, WsSubscription};
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::timeout;

use self::draft::Draft;
use crate::client::EvmClient;
use crate::config::EvmConfig;
use crate::error::EvmError;
use crate::history::HistoryApi;
use crate::ledger::{Ledger, Restored, Tracked};
use crate::node::EvmNode;
use crate::params::EvmParams;
use crate::sync::{self, Carried, PassInputs};
use crate::token::TokenTable;
use crate::watched::{self, Watched};
use crate::{address, send, sent_set, sign};

pub struct EvmAdapter {
    params: &'static EvmParams,
    config: EvmConfig,
    client: EvmClient,
    tokens: TokenTable,
    history: Option<Arc<dyn HistoryApi>>,
    pushes: Option<Arc<Pool<WsClient>>>,
    cursors: Arc<dyn CursorStore>,
    clock: Arc<dyn Clock>,
    watch: RwLock<Arc<[Watched]>>,
    ledger: Mutex<Ledger>,
    /// Held for a whole pass, which makes `sync` single-flight.
    pass: AsyncMutex<Carried>,
    /// Held for a whole build, so the next build sees this build's nonce in the ledger.
    building: AsyncMutex<()>,
    /// Keeps a slow write of an older sent set from overwriting a newer one.
    writing: AsyncMutex<sent_set::Stored>,
    /// Notified when a payment goes out.
    sent: Notify,
    early_wakes_left: AtomicU8,
    is_blocked: AtomicBool,
    /// No endpoint had a recent block in the last pass.
    has_old_tip: AtomicBool,
    /// The last pass left history it can read at once.
    is_behind: AtomicBool,
    is_hurried: AtomicBool,
}

impl fmt::Debug for EvmAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvmAdapter")
            .field("chain", &self.params.chain)
            .field("indexed_history", &self.history.is_some())
            .field("watched", &self.watch.read().len())
            .field("in_flight", &self.ledger.lock().len())
            .finish_non_exhaustive()
    }
}

impl EvmAdapter {
    pub fn builder(
        params: &'static EvmParams,
        node: Arc<dyn EvmNode>,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
    ) -> EvmAdapterBuilder {
        EvmAdapterBuilder {
            params,
            node,
            cursors,
            clock,
            config: EvmConfig::default(),
            history: None,
            pushes: None,
            tokens: Vec::new(),
        }
    }

    /// Transactions holding a nonce slot. A replacement and its original count separately.
    #[cfg(feature = "test-util")]
    pub fn in_flight(&self) -> usize {
        self.ledger.lock().len()
    }

    fn watch_set(&self) -> Arc<[Watched]> {
        Arc::clone(&self.watch.read())
    }

    fn ensure_readable(&self) -> Result<(), EvmError> {
        if self.is_blocked.load(Ordering::Acquire) {
            return Err(EvmError::UnreadableState);
        }
        Ok(())
    }

    /// Once stored state fails to read back, every later operation refuses, so nothing
    /// overwrites it.
    fn block_if_unreadable(&self, error: &EvmError) {
        if matches!(error, EvmError::UnreadableState) {
            self.is_blocked.store(true, Ordering::Release);
        }
    }

    async fn restore(&self, watched: &[Watched]) -> Result<(), EvmError> {
        let _writing = self.writing.lock().await;
        self.ensure_readable()?;
        let current = self.watch_set();
        let missing: Vec<i64> = watched
            .iter()
            .filter(|entry| !current.contains(entry))
            .map(|entry| entry.address_id)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let cursors = self.cursors.as_ref();
        let scans = sync::load_cursors(cursors, &missing)
            .await
            .inspect_err(|error| self.block_if_unreadable(error))?;
        let restored = sent_set::load(cursors, self.params.chain, watched, &missing, &scans)
            .await
            .inspect_err(|error| self.block_if_unreadable(error))?;
        self.ledger.lock().restore(restored);
        Ok(())
    }

    /// Resolves at once after a broadcast, and then a few times while the payment waits for a block.
    async fn wait_payment(&self) {
        let is_waiting = self.early_wakes_left.load(Ordering::Acquire) > 0
            && self.ledger.lock().is_waiting_for_a_block();
        if !is_waiting {
            self.sent.notified().await;
            return;
        }
        if timeout(EARLY_WAKE, self.sent.notified()).await.is_err() {
            self.early_wakes_left.fetch_sub(1, Ordering::AcqRel);
        }
    }

    async fn reserve(&self, txid: B256) -> Result<(), EvmError> {
        self.ensure_readable()?;
        let watched = self.watch_set();
        sent_set::reserve(self.cursors.as_ref(), &self.ledger, &self.writing, &watched, txid).await
    }

    async fn store_sent_set(&self, owner: Address) -> Result<(), EvmError> {
        self.ensure_readable()?;
        let watched = self.watch_set();
        sent_set::store(self.cursors.as_ref(), &self.ledger, &self.writing, &watched, owner).await
    }
}

/// How soon a pass looks for a payment that is in no block yet, and how often after each broadcast.
const EARLY_WAKE: Duration = Duration::from_secs(2);
const EARLY_WAKES: u8 = 5;

/// Ends the first attempt of a send also when the broadcast is dropped halfway.
struct FirstAttempt<'a> {
    ledger: &'a Mutex<Ledger>,
    txid: B256,
}

impl<'a> FirstAttempt<'a> {
    fn begin(ledger: &'a Mutex<Ledger>, txid: B256) -> Option<Self> {
        let is_first = ledger.lock().begin_attempt(txid);
        is_first.then(|| Self { ledger, txid })
    }
}

impl Drop for FirstAttempt<'_> {
    fn drop(&mut self) {
        self.ledger.lock().end_first_attempt(self.txid);
    }
}

fn txid_of(txid: &TxId) -> Result<B256, EvmError> {
    txid.value().parse::<B256>().map_err(|_| EvmError::NotATxid)
}

#[derive(Debug)]
pub struct EvmAdapterBuilder {
    params: &'static EvmParams,
    node: Arc<dyn EvmNode>,
    cursors: Arc<dyn CursorStore>,
    clock: Arc<dyn Clock>,
    config: EvmConfig,
    history: Option<Arc<dyn HistoryApi>>,
    pushes: Option<Arc<Pool<WsClient>>>,
    tokens: Vec<CustomToken>,
}

impl EvmAdapterBuilder {
    #[cfg(feature = "test-util")]
    #[must_use]
    pub const fn config(mut self, config: EvmConfig) -> Self {
        self.config = config;
        self
    }

    #[must_use]
    pub fn history(mut self, history: Arc<dyn HistoryApi>) -> Self {
        self.history = Some(history);
        self
    }

    #[must_use]
    pub fn pushes(mut self, pushes: Arc<Pool<WsClient>>) -> Self {
        self.pushes = Some(pushes);
        self
    }

    #[must_use]
    pub fn tokens(mut self, tokens: Vec<CustomToken>) -> Self {
        self.tokens = tokens;
        self
    }

    pub fn build(self) -> EvmAdapter {
        let params = self.params;
        let carried = Carried::new(params, &self.config);
        EvmAdapter {
            params,
            config: self.config,
            client: EvmClient::new(self.node, params),
            tokens: TokenTable::new(params, &self.tokens),
            history: self.history,
            pushes: self.pushes,
            cursors: self.cursors,
            clock: self.clock,
            watch: RwLock::new(Arc::from([])),
            ledger: Mutex::new(Ledger::new()),
            pass: AsyncMutex::new(carried),
            building: AsyncMutex::new(()),
            writing: AsyncMutex::default(),
            sent: Notify::new(),
            early_wakes_left: AtomicU8::new(0),
            is_blocked: AtomicBool::new(false),
            has_old_tip: AtomicBool::new(false),
            is_behind: AtomicBool::new(false),
            is_hurried: AtomicBool::new(false),
        }
    }
}

#[async_trait]
impl ChainAdapter for EvmAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let _pass = self.pass.lock().await;
        let _building = self.building.lock().await;
        let resolved = watched::resolve(self.params.chain, addresses)?;
        self.restore(&resolved).await?;
        let senders: Vec<Address> = resolved.iter().map(|entry| entry.owner).collect();
        self.ledger.lock().retain_senders(&senders);
        *self.watch.write() = Arc::from(resolved);
        Ok(())
    }

    /// Log windows and indexed reads stop at the deadline, but a pass always reads the
    /// tip, receipts and balances.
    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        let mut carried = self.pass.lock().await;
        self.ensure_readable()?;
        if self.is_hurried.swap(false, Ordering::AcqRel) {
            carried.hurry();
        }
        let watched = self.watch_set();
        let inputs = PassInputs {
            params: self.params,
            config: &self.config,
            tokens: &self.tokens,
            client: &self.client,
            history: self.history.as_deref(),
            cursors: self.cursors.as_ref(),
            clock: self.clock.as_ref(),
            ledger: &self.ledger,
            writing: &self.writing,
            events,
            deadline,
        };
        let progress = sync::run(&inputs, &watched, &mut carried).await;
        self.has_old_tip.store(carried.has_old_tip, Ordering::Release);
        self.is_behind.store(carried.is_behind, Ordering::Release);
        Ok(progress.inspect_err(|error| self.block_if_unreadable(error))?)
    }

    fn hurry(&self) {
        self.is_hurried.store(true, Ordering::Release);
    }

    async fn wait_activity(&self) {
        if self.is_behind.load(Ordering::Acquire) {
            return;
        }
        let new_head = async {
            let Some(pushes) = self.pushes.as_ref() else { return pending().await };
            pushes
                .wait_push("evm watch", self.params.watch_floor, || {
                    vec![WsSubscription::new("eth_subscribe", serde_json::json!(["newHeads"]))]
                })
                .await;
        };
        tokio::select! {
            () = self.wait_payment() => {}
            () = new_head => {}
        }
    }

    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        Ok(self.resolve(&Draft::of(request, self.params.chain, &self.tokens)?).await?.quote()?)
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        Ok(self.prepare(&Draft::of(request, self.params.chain, &self.tokens)?).await?)
    }

    /// Signing is the only step that knows both the txid and the sender, so the nonce
    /// slot learns its txid here.
    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        let key = sole_key(keys)?;
        self.ensure_readable()?;
        let payload = send::payload_of(tx, self.params)?;
        if !self.watch_set().iter().any(|entry| entry.owner == payload.intent().from) {
            return Err(EvmError::UnwatchedSigner.into());
        }
        let envelope = sign::sign(payload, key)?;
        let signed = SignedTx {
            raw: RawTx::from_bytes(envelope.raw.to_vec()),
            txid: TxId::new(self.params.chain, envelope.txid.to_string()),
        };
        let signed_unix_secs = self.clock.now_secs().ok();
        self.ledger.lock().record_signed(Tracked::signed(
            payload.clone(),
            signed_unix_secs,
            envelope,
        ));
        Ok(signed)
    }

    /// One attempt against one endpoint. It saves the sent set before the bytes go out,
    /// so after a crash a pass can still ask about the transaction and resend it.
    async fn broadcast(&self, tx: &SignedTx) -> Result<(), ChainError> {
        if tx.chain() != self.params.chain {
            return Err(EvmError::ForeignChain { chain: tx.chain() }.into());
        }
        let txid = txid_of(&tx.txid)?;
        let _first_attempt = FirstAttempt::begin(&self.ledger, txid);
        if let Err(stopped) = self.reserve(txid).await {
            // An earlier attempt may have reached a node.
            return Err(if self.ledger.lock().was_sent(txid) {
                ChainError::unresolved(stopped)
            } else {
                stopped.into()
            });
        }

        let delivered = send::deliver(&self.client, tx, txid).await;
        let is_absent = match &delivered {
            Ok(()) => false,
            Err(EvmError::Rejected(rejection)) => rejection.retry.proves_absent(),
            Err(error) => error.is_unsent(),
        };
        let has_refused = is_absent || matches!(delivered, Err(EvmError::Rejected(_)));
        if !has_refused && Duration::from_millis(self.params.block_millis) <= EARLY_WAKE {
            self.early_wakes_left.store(EARLY_WAKES, Ordering::Release);
            self.sent.notify_one();
        }
        match delivered {
            Ok(()) => Ok(()),
            Err(error) => {
                let released = {
                    let mut ledger = self.ledger.lock();
                    let entry = ledger.entry(txid).cloned();
                    entry.filter(|_| is_absent && ledger.release_only_attempt(txid))
                };
                let Some(released) = released else {
                    return Err(ChainError::unresolved(error));
                };
                if let Err(error) = self.store_sent_set(released.intent().from).await {
                    // The stored set still holds it, so a pass after a restart would send it.
                    let entries = vec![released];
                    self.ledger.lock().restore(Restored { entries, ..Restored::default() });
                    return Err(ChainError::unresolved(error));
                }
                Err(error.into())
            }
        }
    }

    fn fee_bump(&self) -> Option<&dyn FeeBump> {
        Some(self)
    }

    fn address_search(&self) -> Option<&dyn AddressSearch> {
        Some(self)
    }

    fn tx_cancel(&self) -> Option<&dyn TxCancel> {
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
impl TokenReader for EvmAdapter {
    async fn token_facts(&self, contract: &str) -> Result<Option<TokenFacts>, ChainError> {
        let contract =
            address::parse(self.params.chain, contract).map_err(EvmError::InvalidAddress)?;
        Ok(self.client.token_facts(contract).await?)
    }
}

#[async_trait]
impl PendingTracker for EvmAdapter {
    async fn discard(&self, tx: &UnsignedTx) -> Result<(), ChainError> {
        let payload = send::payload_of(tx, self.params)?;
        self.ledger.lock().release_held(payload.intent().from, payload.tx().nonce);
        Ok(())
    }
}
