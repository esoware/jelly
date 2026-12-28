use std::collections::BTreeMap;
use std::fmt;
use std::future::pending;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    AdapterBuilder, AdapterSet, Address, AddressSearch, Amount, AssetId, BalanceUpdate,
    BuildRequest, ChainAdapter, ChainError, ChainId, ChainOutcome, ChainSyncProgress, CursorBytes,
    CursorScope, CursorStore, Deadline, EventSink, FeeBump, FeeQuote, FeeSelection, KeyMaterial,
    PendingTracker, PhraseLength, RawTx, Rejection, RejectionKind, ReplacedTx, Resender,
    ReservationSlot, RetryPolicy, ScanStream, ScriptProbe, SecretText, SendAmount, SignedTx,
    SkipReason, Subaddresses, TokenFacts, TokenReader, TxCancel, TxDirection, TxId, TxPayload,
    TxPreview, TxRecord, TxRequest, UnseenTx, UnsignedTx, WalletColor, WalletEvent, WatchedAddress,
};
use jelly_engine::{
    AddressRecord, CreatedWallet, EngineConfig, EngineDeps, PassphraseInput, WalletEngine,
    test_util::{self, BreakableClock},
};
use jelly_vault::{MasterKeyStore, test_util::MemoryKeyStore};
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::{
    Mutex as AsyncMutex, Notify,
    broadcast::{self, error::TryRecvError},
    watch,
};
use tokio::time::sleep;
use zeroize::Zeroizing;

pub(crate) const PASSWORD: &str = "correct horse battery staple";
pub(crate) const OTHER_PASSWORD: &str = "trombone marmalade ninety";

pub(crate) fn secret(value: &str) -> SecretText {
    SecretText::new(value.to_owned())
}

pub(crate) struct Harness<K = MemoryKeyStore> {
    pub(crate) engine: WalletEngine,
    pub(crate) clock: Arc<BreakableClock>,
    pub(crate) builder: Arc<FakeBuilder>,
    pub(crate) keystore: Arc<K>,
    /// Declared last so the engine drops before the directory is removed.
    pub(crate) scratch: TempDir,
}

pub(crate) async fn harness() -> Harness {
    harness_with(test_util::config()).await
}

pub(crate) async fn harness_with(config: EngineConfig) -> Harness {
    harness_in(config, tempfile::tempdir().expect("a scratch directory"), Arc::default()).await
}

pub(crate) async fn harness_with_keystore<K: MasterKeyStore + 'static>(
    keystore: Arc<K>,
) -> Harness<K> {
    let scratch = tempfile::tempdir().expect("a scratch directory");
    harness_in(test_util::config(), scratch, keystore).await
}

pub(crate) async fn harness_in<K: MasterKeyStore + 'static>(
    config: EngineConfig,
    scratch: TempDir,
    keystore: Arc<K>,
) -> Harness<K> {
    let clock = Arc::new(BreakableClock::default());
    let builder = Arc::new(FakeBuilder::default());
    let deps = EngineDeps {
        data_dir: scratch.path().to_path_buf(),
        clock: Arc::<BreakableClock>::clone(&clock),
        keystore: Arc::<K>::clone(&keystore),
        builder: Arc::<FakeBuilder>::clone(&builder),
        table: jelly_chains::chains(),
    };
    let started = WalletEngine::start(config, deps).await.expect("the engine starts");
    Harness { engine: started.engine, clock, builder, keystore, scratch }
}

impl<K: MasterKeyStore> Harness<K> {
    pub(crate) async fn seed_wallet(&self, name: &str) -> CreatedWallet {
        self.seed_wallet_with(name, PassphraseInput::None).await
    }

    pub(crate) async fn seed_wallet_with(
        &self,
        name: &str,
        passphrase: PassphraseInput,
    ) -> CreatedWallet {
        self.engine
            .create_seed_wallet(
                name,
                WalletColor::default(),
                secret(PASSWORD),
                PhraseLength::Twelve,
                passphrase,
                None,
            )
            .await
            .expect("the wallet is created")
    }

    pub(crate) async fn shut_down(self) -> TempDir {
        let Self { engine, scratch, .. } = self;
        engine.shutdown().await.expect("the engine shuts down");
        scratch
    }
}

pub(crate) fn prompt(value: &str) -> PassphraseInput {
    PassphraseInput::Prompt { value: SecretText::new(value.to_owned()) }
}

pub(crate) fn stored(value: &str) -> PassphraseInput {
    PassphraseInput::Stored { value: SecretText::new(value.to_owned()) }
}

/// Lives in the builder, not the adapter, so it survives a rebuild and a test can watch
/// the adapter itself die with its session.
#[derive(Debug, Default)]
pub(crate) struct FakeState {
    watch_sets: watch::Sender<u64>,
    sync_starts: watch::Sender<u64>,
    /// Like the adapters that let one task at a time read their state, a pass holds it to the end
    /// and a send waits for it.
    gate: AsyncMutex<()>,
    broadcasts: AtomicU64,
    pub(crate) signs: AtomicU64,
    pub(crate) signed_key_counts: Mutex<Vec<usize>>,
    pub(crate) windows: Mutex<Vec<(u32, u32)>>,
    pub(crate) unlisted: Mutex<Vec<(u32, RangeInclusive<u32>)>>,
    pass_number: AtomicU64,
    pub(crate) last_watch_set: Mutex<Vec<WatchedAddress>>,
    last_from: Mutex<Vec<String>>,
    /// Like a real signer that rebuilds the preview from the payload, `sign_tx` refuses
    /// any preview not built here.
    built_previews: Mutex<Vec<TxPreview>>,
    discards: AtomicUsize,
    pub(crate) should_fail_watch_set: AtomicBool,
    pub(crate) should_hang_watch_set: AtomicBool,
    pub(crate) should_fail_sync: AtomicBool,
    pub(crate) hurries: AtomicU64,
    /// Holds a pass until `unpark`.
    pub(crate) should_park_sync: AtomicBool,
    pub(crate) unpark: Notify,
    pub(crate) should_hang_sync: AtomicBool,
    pub(crate) should_panic_next_sync: AtomicBool,
    pub(crate) should_hang_reads: AtomicBool,
    pub(crate) should_hang_broadcast: AtomicBool,
    /// Where the adapter finds that the payment expired.
    pub(crate) expires_at: Mutex<Option<Step>>,
    /// Like the chains that follow a send, stores the bytes before they go out.
    pub(crate) should_reserve: AtomicBool,
    pub(crate) read_started: Notify,
    pub(crate) has_unread_history: AtomicBool,
    pub(crate) is_behind: AtomicBool,
    emits_for: Mutex<Option<i64>>,
    counts_for: Mutex<Option<i64>>,
    counts_read: Mutex<Vec<usize>>,
    pub(crate) tip: AtomicU64,
    fee: Mutex<Option<Amount>>,
    rent: Mutex<Option<Amount>>,
    refusal: Mutex<Option<Rejection>>,
    is_unresolved: AtomicBool,
    is_unreachable: AtomicBool,
    previewed_chain: Mutex<Option<ChainId>>,
    /// `broadcast` takes the handle out, because the engine owns this state through its
    /// builder and a handle left here would keep the engine alive.
    delete_on_broadcast: Mutex<Option<(WalletEngine, i64)>>,
    record_on_broadcast: Mutex<Option<(WalletEngine, TxRecord)>>,
    sign_delay: Mutex<Option<(Arc<BreakableClock>, Duration)>>,
    clock_broken_on_broadcast: Mutex<Option<Arc<BreakableClock>>>,
    pub(crate) used_addresses: Mutex<Vec<String>>,
    pub(crate) probes: Mutex<Vec<Vec<String>>>,
    pub(crate) should_fail_probe: AtomicBool,
    pub(crate) should_probe_imports_only: AtomicBool,
    /// How a probe ends once it has handed out what it found.
    pub(crate) probe_ending: Mutex<ProbeEnding>,
    pub(crate) token_facts: Mutex<Option<TokenFacts>>,
    pub(crate) tx_key: Mutex<Option<(TxId, &'static str)>>,
    pub(crate) unseen: Mutex<Vec<UnseenTx>>,
    pub(crate) resent: Mutex<Vec<TxId>>,
    /// Every address a search asked about, by lookup.
    pub(crate) searched: Mutex<Vec<Vec<String>>>,
    /// The next lookups of a search that no server answers.
    pub(crate) unanswered_searches: AtomicU64,
    /// Once it has handed out what it found.
    pub(crate) should_hang_search: AtomicBool,
    pub(crate) are_all_used: AtomicBool,
}

impl FakeState {
    pub(crate) fn emit_for(&self, address_id: i64) {
        *self.emits_for.lock() = Some(address_id);
    }

    pub(crate) fn stop_emitting(&self) {
        *self.emits_for.lock() = None;
    }

    /// Each pass reads a count as the length of the address's scan cursor and saves it one
    /// longer.
    pub(crate) fn count_passes_in_cursor(&self, address_id: i64) {
        *self.counts_for.lock() = Some(address_id);
    }

    pub(crate) fn counts_read(&self) -> Vec<usize> {
        self.counts_read.lock().clone()
    }

    pub(crate) fn break_record_after_broadcast(&self, engine: WalletEngine, address_id: i64) {
        *self.delete_on_broadcast.lock() = Some((engine, address_id));
    }

    pub(crate) fn record_during_broadcast(&self, engine: WalletEngine, record: TxRecord) {
        *self.record_on_broadcast.lock() = Some((engine, record));
    }

    async fn read_from_node(&self) {
        if self.should_hang_reads.load(Ordering::SeqCst) {
            self.read_started.notify_one();
            sleep(Duration::from_secs(3600)).await;
        }
    }

    pub(crate) fn sign_slowly(&self, clock: Arc<BreakableClock>, by: Duration) {
        *self.sign_delay.lock() = Some((clock, by));
    }

    pub(crate) fn break_clock_on_broadcast(&self, clock: Arc<BreakableClock>) {
        *self.clock_broken_on_broadcast.lock() = Some(clock);
    }

    pub(crate) fn refuse(&self, kind: RejectionKind, retry: RetryPolicy) {
        *self.refusal.lock() = Some(Rejection::new(kind, retry, "the fake network refused"));
    }

    pub(crate) fn leave_unresolved(&self) {
        self.is_unresolved.store(true, Ordering::SeqCst);
    }

    pub(crate) fn lose_every_endpoint(&self) {
        self.is_unreachable.store(true, Ordering::SeqCst);
    }

    pub(crate) fn preview_chain(&self, chain: ChainId) {
        *self.previewed_chain.lock() = Some(chain);
    }

    pub(crate) fn charge(&self, fee: Amount) {
        *self.fee.lock() = Some(fee);
    }

    pub(crate) fn charge_rent(&self, rent: Amount) {
        *self.rent.lock() = Some(rent);
    }

    pub(crate) fn sync_count(&self) -> u64 {
        self.pass_number.load(Ordering::SeqCst)
    }

    pub(crate) fn watch_set_count(&self) -> u64 {
        *self.watch_sets.borrow()
    }

    pub(crate) async fn watch_sets_reach(&self, count: u64) {
        let mut handed = self.watch_sets.subscribe();
        handed.wait_for(|&so_far| so_far >= count).await.expect("the state owns the sender");
    }

    pub(crate) fn sync_starts(&self) -> u64 {
        *self.sync_starts.borrow()
    }

    pub(crate) async fn sync_starts_reach(&self, count: u64) {
        let mut started = self.sync_starts.subscribe();
        started.wait_for(|&so_far| so_far >= count).await.expect("the state owns the sender");
    }

    pub(crate) fn broadcast_count(&self) -> u64 {
        self.broadcasts.load(Ordering::SeqCst)
    }

    pub(crate) fn discards(&self) -> usize {
        self.discards.load(Ordering::SeqCst)
    }
}

const COUNTED_STREAM: ScanStream = ScanStream::BitcoinElectrumStatus;

pub(crate) struct FakeAdapter {
    chain: ChainId,
    state: Arc<FakeState>,
    cursors: Arc<dyn CursorStore>,
}

impl fmt::Debug for FakeAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeAdapter").field("chain", &self.chain).finish_non_exhaustive()
    }
}

impl FakeAdapter {
    const fn new(chain: ChainId, state: Arc<FakeState>, cursors: Arc<dyn CursorStore>) -> Self {
        Self { chain, state, cursors }
    }

    const fn asset(&self) -> AssetId {
        AssetId::Native(self.chain)
    }

    fn preview(&self, to: &str, from: Vec<String>, amount: Amount) -> TxPreview {
        let preview = TxPreview {
            chain: self.state.previewed_chain.lock().unwrap_or(self.chain),
            asset: self.asset(),
            from,
            to: to.to_owned(),
            destination_tag: None,
            comment: None,
            amount,
            fee: self.state.fee.lock().unwrap_or(Amount::from_base_units(1_000)),
            rent: *self.state.rent.lock(),
            details: Vec::new(),
            warnings: Vec::new(),
        };
        self.state.built_previews.lock().push(preview.clone());
        preview
    }

    fn watched_address(&self, address_id: i64) -> String {
        self.state
            .last_watch_set
            .lock()
            .iter()
            .find(|watched| watched.id == address_id)
            .expect("the address was handed to the adapter")
            .address
            .value()
            .to_owned()
    }
}

#[async_trait]
impl ChainAdapter for FakeAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        self.state.watch_sets.send_modify(|handed| *handed += 1);
        if self.state.should_hang_watch_set.load(Ordering::SeqCst) {
            pending::<()>().await;
        }
        if self.state.should_fail_watch_set.load(Ordering::SeqCst) {
            return Err(ChainError::rpc("the fake watch set was refused"));
        }
        *self.state.last_watch_set.lock() = addresses.to_vec();
        Ok(())
    }

    async fn sync(
        &self,
        _deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        self.state.sync_starts.send_modify(|started| *started += 1);
        let _gate = self.state.gate.lock().await;
        self.state.has_unread_history.store(false, Ordering::SeqCst);
        assert!(
            !self.state.should_panic_next_sync.swap(false, Ordering::SeqCst),
            "the fake pass panicked"
        );
        if self.state.should_park_sync.load(Ordering::SeqCst) {
            self.state.unpark.notified().await;
        }
        if self.state.should_hang_sync.load(Ordering::SeqCst) {
            sleep(Duration::from_secs(3600)).await;
        }
        if self.state.should_fail_sync.load(Ordering::SeqCst) {
            return Err(ChainError::rpc("the fake endpoint refused"));
        }
        let pass_number = self.state.pass_number.fetch_add(1, Ordering::SeqCst);

        let counts_for = *self.state.counts_for.lock();
        if let Some(address_id) = counts_for {
            let scope = CursorScope::Address(address_id);
            let stored = self
                .cursors
                .load_scan(scope, COUNTED_STREAM)
                .await
                .map_err(|_| ChainError::rpc("the fake count was not read"))?;
            let count = stored.map_or(0, |cursor| cursor.with_bytes(<[u8]>::len));
            self.state.counts_read.lock().push(count);
            self.cursors
                .advance(scope, COUNTED_STREAM, CursorBytes::new(vec![0; count + 1]))
                .await
                .map_err(|_| ChainError::rpc("the fake count was not saved"))?;
        }

        let emits_for = *self.state.emits_for.lock();
        let tip = self.state.tip.load(Ordering::SeqCst);
        if let Some(address_id) = emits_for {
            events
                .emit(WalletEvent::BalanceChanged(BalanceUpdate::new(
                    address_id,
                    self.asset(),
                    Amount::from_base_units(u128::from(pass_number) + 1),
                )))
                .await;
            let record = TxRecord::builder(
                self.asset(),
                address_id,
                TxId::new(self.chain, format!("txid-{pass_number}")),
                TxDirection::Incoming,
                Amount::from_base_units(500),
            )
            .confirmed_at(tip, Some(1_700_000_000), tip)
            .build();
            events.emit(WalletEvent::TxDetected(record)).await;
        }
        let is_history_complete = !self.state.is_behind.load(Ordering::SeqCst);
        Ok(ChainSyncProgress::at_tip(self.chain, tip, is_history_complete))
    }

    async fn wait_activity(&self) {
        if !self.state.has_unread_history.load(Ordering::SeqCst) {
            pending::<()>().await;
        }
    }

    fn hurry(&self) {
        self.state.hurries.fetch_add(1, Ordering::SeqCst);
    }

    async fn quote_fee(&self, _request: &TxRequest) -> Result<FeeQuote, ChainError> {
        self.state.read_from_node().await;
        Ok(FeeQuote {
            fee: Amount::from_base_units(1_000),
            custom: None,
            max_amount: None,
            levels: Vec::new(),
        })
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let _gate = self.state.gate.lock().await;
        let amount = match request.amount {
            SendAmount::Exact { value } => value,
            SendAmount::Max => Amount::from_base_units(10_000),
        };
        let from: Vec<String> =
            request.from_address_ids.iter().map(|id| self.watched_address(*id)).collect();
        self.state.last_from.lock().clone_from(&from);
        let preview = TxPreview {
            destination_tag: request.destination_tag,
            comment: request.comment.clone(),
            ..self.preview(&request.to, from, amount)
        };
        self.state.built_previews.lock().push(preview.clone());
        Ok(UnsignedTx { preview, payload: TxPayload::new("a fake plan"), replaces: None })
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        if keys.len() != tx.preview.from.len() || keys.iter().any(KeyMaterial::is_empty) {
            return Err(ChainError::signing("the signer was not handed a key per source"));
        }
        if !self.state.built_previews.lock().contains(&tx.preview) {
            return Err(ChainError::signing("the preview is not one this adapter built"));
        }
        if *self.state.expires_at.lock() == Some(Step::Sign) {
            return Err(ChainError::Expired);
        }
        self.state.signed_key_counts.lock().push(keys.len());
        if let Some((clock, by)) = self.state.sign_delay.lock().as_ref() {
            clock.advance(*by);
        }
        let count = self.state.signs.fetch_add(1, Ordering::SeqCst);
        Ok(SignedTx {
            raw: RawTx::from_bytes(vec![9, 9, 9]),
            txid: TxId::new(tx.chain(), format!("signed-{count}")),
        })
    }

    async fn broadcast(&self, _tx: &SignedTx) -> Result<(), ChainError> {
        let _gate = self.state.gate.lock().await;
        if self.state.should_reserve.load(Ordering::SeqCst) {
            let from = self.state.last_watch_set.lock().first().expect("a watched address").id;
            let signed = CursorBytes::new(vec![7; 1 << 16]);
            let slot = ReservationSlot::EvmNonces;
            self.cursors.reserve(CursorScope::Address(from), slot, signed).await?;
        }
        if *self.state.expires_at.lock() == Some(Step::Broadcast) {
            return Err(ChainError::Expired);
        }
        self.state.broadcasts.fetch_add(1, Ordering::SeqCst);
        if self.state.should_hang_broadcast.load(Ordering::SeqCst) {
            self.state.read_started.notify_one();
            sleep(Duration::from_secs(3600)).await;
        }
        if self.state.is_unreachable.load(Ordering::SeqCst) {
            return Err(ChainError::endpoints_down(self.chain, "broadcast", Vec::new()));
        }
        let recording = self.state.record_on_broadcast.lock().take();
        if let Some((engine, record)) = recording {
            test_util::event_sink(&engine).emit(WalletEvent::TxDetected(record)).await;
            test_util::settled(&engine).await;
        }
        let refusal = self.state.refusal.lock().clone();
        if let Some(refusal) = refusal {
            return Err(ChainError::Rejected(refusal));
        }
        if self.state.is_unresolved.load(Ordering::SeqCst) {
            return Err(ChainError::unresolved(ChainError::rpc("the fake node never answered")));
        }
        let deleting = self.state.delete_on_broadcast.lock().take();
        if let Some((engine, address_id)) = deleting {
            engine
                .delete_address(address_id)
                .await
                .map_err(|_| ChainError::rpc("the fixture could not remove the row"))?;
        }
        if let Some(clock) = self.state.clock_broken_on_broadcast.lock().as_ref() {
            clock.set_broken(true);
        }
        Ok(())
    }

    fn tx_key(&self, txid: &TxId) -> Option<Zeroizing<String>> {
        let held = self.state.tx_key.lock();
        let (sent, key) = held.as_ref()?;
        (sent == txid).then(|| Zeroizing::new((*key).to_owned()))
    }

    fn fee_bump(&self) -> Option<&dyn FeeBump> {
        Some(self)
    }

    fn tx_cancel(&self) -> Option<&dyn TxCancel> {
        Some(self)
    }

    fn pending_tracker(&self) -> Option<&dyn PendingTracker> {
        Some(self)
    }

    fn subaddresses(&self) -> Option<&dyn Subaddresses> {
        Some(self)
    }

    fn script_probe(&self) -> Option<&dyn ScriptProbe> {
        Some(self)
    }

    /// The other chains send a pending payment again by themselves.
    fn resender(&self) -> Option<&dyn Resender> {
        self.chain.is_utxo().then_some::<&dyn Resender>(self)
    }

    fn address_search(&self) -> Option<&dyn AddressSearch> {
        (self.chain != ChainId::Monero).then_some::<&dyn AddressSearch>(self)
    }

    fn token_reader(&self) -> Option<&dyn TokenReader> {
        Some(self)
    }
}

#[async_trait]
impl TokenReader for FakeAdapter {
    async fn token_facts(&self, _contract: &str) -> Result<Option<TokenFacts>, ChainError> {
        self.state.read_from_node().await;
        Ok(self.state.token_facts.lock().clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Sign,
    Broadcast,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum ProbeEnding {
    #[default]
    Finished,
    Failed,
    Hung,
}

#[async_trait]
impl Resender for FakeAdapter {
    fn unseen(&self) -> Vec<UnseenTx> {
        self.state.unseen.lock().clone()
    }

    async fn resend(&self, txid: &TxId) -> Result<(), ChainError> {
        self.state.resent.lock().push(txid.clone());
        self.state.read_from_node().await;
        let refusal = self.state.refusal.lock().clone();
        refusal.map_or(Ok(()), |refusal| Err(ChainError::unresolved(ChainError::Rejected(refusal))))
    }
}

#[async_trait]
impl AddressSearch for FakeAdapter {
    async fn search(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        let asked = addresses.iter().map(|address| address.value().to_owned()).collect();
        self.state.searched.lock().push(asked);
        let is_unanswered = |left: u64| left.checked_sub(1);
        let unanswered = &self.state.unanswered_searches;
        if unanswered.try_update(Ordering::SeqCst, Ordering::SeqCst, is_unanswered).is_ok() {
            return Err(ChainError::endpoints_down(self.chain, "address search", Vec::new()));
        }
        let used = self.state.used_addresses.lock().clone();
        let are_all_used = self.state.are_all_used.load(Ordering::SeqCst);
        for address in addresses {
            if are_all_used || used.iter().any(|known| known == address.value()) {
                found(address.clone());
            }
        }
        if self.state.should_hang_search.load(Ordering::SeqCst) {
            self.state.read_started.notify_one();
            return pending().await;
        }
        Ok(())
    }
}

#[async_trait]
impl ScriptProbe for FakeAdapter {
    async fn used(&self, addresses: &[Address]) -> Result<Vec<Address>, ChainError> {
        let found = Mutex::new(Vec::new());
        self.find_used(addresses, &|address| found.lock().push(address)).await?;
        Ok(found.into_inner())
    }

    async fn find_used(
        &self,
        addresses: &[Address],
        found: &(dyn Fn(Address) + Send + Sync),
    ) -> Result<(), ChainError> {
        self.state
            .probes
            .lock()
            .push(addresses.iter().map(|address| address.value().to_owned()).collect());
        if self.state.should_fail_probe.load(Ordering::SeqCst) {
            return Err(ChainError::rpc("the fake probe was refused"));
        }
        let used = self.state.used_addresses.lock().clone();
        addresses
            .iter()
            .filter(|address| used.iter().any(|known| known == address.value()))
            .cloned()
            .for_each(found);
        let ending = *self.state.probe_ending.lock();
        match ending {
            ProbeEnding::Finished => Ok(()),
            ProbeEnding::Failed => Err(ChainError::rpc("a later lookup was refused")),
            ProbeEnding::Hung => pending().await,
        }
    }

    fn should_check_derived_keys(&self) -> bool {
        !self.state.should_probe_imports_only.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TxCancel for FakeAdapter {
    async fn quote_cancel(
        &self,
        _txid: &TxId,
        _fee: &FeeSelection,
    ) -> Result<FeeQuote, ChainError> {
        Ok(FeeQuote {
            fee: Amount::from_base_units(1_000),
            custom: None,
            max_amount: None,
            levels: Vec::new(),
        })
    }

    async fn build_cancel(
        &self,
        txid: &TxId,
        _fee: &FeeSelection,
    ) -> Result<UnsignedTx, ChainError> {
        let from = self.state.last_from.lock().clone();
        let to = from.first().expect("a build came before the cancel").clone();
        Ok(UnsignedTx {
            preview: self.preview(&to, from, Amount::ZERO),
            payload: TxPayload::new("a fake plan"),
            replaces: Some(ReplacedTx { txid: txid.clone(), is_canceled: true }),
        })
    }
}

#[async_trait]
impl FeeBump for FakeAdapter {
    async fn quote_bump(&self, _txid: &TxId, _fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        Ok(FeeQuote {
            fee: Amount::from_base_units(2_000),
            custom: None,
            max_amount: None,
            levels: Vec::new(),
        })
    }

    async fn build_bump(&self, txid: &TxId, _fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        let from = self.state.last_from.lock().clone();
        Ok(UnsignedTx {
            preview: self.preview(
                &format!("replacement-of-{}", txid.value()),
                from,
                Amount::from_base_units(10_000),
            ),
            payload: TxPayload::new("a fake plan"),
            replaces: Some(ReplacedTx { txid: txid.clone(), is_canceled: false }),
        })
    }
}

#[async_trait]
impl PendingTracker for FakeAdapter {
    async fn discard(&self, _tx: &UnsignedTx) -> Result<(), ChainError> {
        let _gate = self.state.gate.lock().await;
        self.state.discards.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl Subaddresses for FakeAdapter {
    async fn register_window(&self, major: u32, minor: u32) -> Result<(), ChainError> {
        self.state.windows.lock().push((major, minor));
        Ok(())
    }

    fn unlisted(&self) -> Vec<(u32, RangeInclusive<u32>)> {
        self.state.unlisted.lock().clone()
    }
}

#[derive(Debug, Default)]
pub(crate) struct FakeBuilder {
    chains: Mutex<Vec<ChainId>>,
    skips: Mutex<Vec<(ChainId, SkipReason)>>,
    states: Mutex<BTreeMap<ChainId, Arc<FakeState>>>,
    built: Mutex<BTreeMap<ChainId, Weak<FakeAdapter>>>,
    requests: watch::Sender<Vec<BuildRequest>>,
    is_holding: AtomicBool,
    started: Notify,
    release: Notify,
}

impl FakeBuilder {
    pub(crate) fn install(&self, chains: &[ChainId]) {
        *self.chains.lock() = chains.to_vec();
        self.skips.lock().clear();
    }

    pub(crate) fn hold_next_build(&self) {
        self.is_holding.store(true, Ordering::SeqCst);
    }

    pub(crate) async fn build_started(&self) {
        self.started.notified().await;
    }

    pub(crate) fn release(&self) {
        self.release.notify_one();
    }

    pub(crate) fn skip(&self, chain: ChainId, reason: SkipReason) {
        self.skips.lock().push((chain, reason));
    }

    pub(crate) fn state(&self, chain: ChainId) -> Arc<FakeState> {
        Arc::clone(self.states.lock().entry(chain).or_default())
    }

    pub(crate) fn weak(&self, chain: ChainId) -> Weak<FakeAdapter> {
        self.built.lock().get(&chain).cloned().expect("the chain was built")
    }

    pub(crate) fn builds(&self) -> usize {
        self.requests.borrow().len()
    }

    pub(crate) async fn builds_reach(&self, count: usize) {
        let mut finished = self.requests.subscribe();
        finished
            .wait_for(|requests| requests.len() >= count)
            .await
            .expect("the builder owns the sender");
    }

    pub(crate) fn last_request(&self) -> BuildRequest {
        self.requests.borrow().last().cloned().expect("a build was recorded")
    }

    pub(crate) fn cursors(&self) -> Arc<dyn CursorStore> {
        Arc::clone(&self.requests.borrow().last().expect("a build was recorded").cursors)
    }
}

#[async_trait]
impl AdapterBuilder for FakeBuilder {
    async fn build(&self, request: &BuildRequest) -> AdapterSet {
        if self.is_holding.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.release.notified().await;
        }
        let installed = self.chains.lock().clone();
        let skips = self.skips.lock().clone();
        let mut outcomes: Vec<(ChainId, ChainOutcome)> = Vec::new();
        for (chain, reason) in skips {
            if request.chains.contains(&chain) {
                outcomes.push((chain, ChainOutcome::Skipped(reason)));
            }
        }
        for chain in installed {
            if !request.chains.contains(&chain) || outcomes.iter().any(|(found, _)| *found == chain)
            {
                continue;
            }
            let adapter =
                Arc::new(FakeAdapter::new(chain, self.state(chain), Arc::clone(&request.cursors)));
            self.built.lock().insert(chain, Arc::downgrade(&adapter));
            outcomes.push((chain, ChainOutcome::Built(adapter)));
        }
        self.requests.send_modify(|requests| requests.push(request.clone()));
        outcomes.into_iter().collect()
    }
}

/// The pump rebroadcasts only after the batch is written, so this also waits for the write.
pub(crate) async fn next_detected(events: &mut broadcast::Receiver<WalletEvent>) -> String {
    loop {
        if let WalletEvent::TxDetected(record) = events.recv().await.expect("an event") {
            return record.txid.value().to_owned();
        }
    }
}

pub(crate) async fn next_announced(events: &mut broadcast::Receiver<WalletEvent>) -> String {
    loop {
        if let WalletEvent::TxDetected(record) | WalletEvent::TxUpdated(record) =
            events.recv().await.expect("an event")
        {
            return record.txid.value().to_owned();
        }
    }
}

/// Callers wait for what they expect first.
pub(crate) fn drain(events: &mut broadcast::Receiver<WalletEvent>) -> Vec<WalletEvent> {
    let mut drained = Vec::new();
    loop {
        match events.try_recv() {
            Ok(event) => drained.push(event),
            Err(TryRecvError::Empty) => return drained,
            Err(error) => panic!("the event stream broke: {error}"),
        }
    }
}

pub(crate) fn detected_so_far(events: &mut broadcast::Receiver<WalletEvent>) -> Vec<String> {
    drain(events)
        .into_iter()
        .filter_map(|event| {
            if let WalletEvent::TxDetected(record) = event {
                Some(record.txid.value().to_owned())
            } else {
                None
            }
        })
        .collect()
}

pub(crate) async fn run_pass(harness: &Harness, chain: ChainId) {
    let passes = test_util::sync_passes(&harness.engine, chain);
    harness.engine.sync_now(Some(chain)).await.expect("the chain syncs");
    test_util::wait_for_pass(&harness.engine, chain, passes).await;
}

/// Waits out the pass that a new address starts.
pub(crate) async fn add_synced_address(harness: &Harness, chain: ChainId) -> AddressRecord {
    let passes = test_util::sync_passes(&harness.engine, chain);
    let added = harness.engine.add_address(chain, None, None).await.expect("the address is added");
    test_util::wait_for_pass(&harness.engine, chain, passes).await;
    added
}

pub(crate) fn record(address_id: i64, txid: &str) -> TxRecord {
    TxRecord::builder(
        AssetId::Native(ChainId::Bitcoin),
        address_id,
        TxId::new(ChainId::Bitcoin, txid),
        TxDirection::Incoming,
        Amount::from_base_units(1),
    )
    .seen_at(1_700_000_000)
    .build()
}
