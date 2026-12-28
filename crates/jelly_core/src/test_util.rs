use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io;
use std::mem::take;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::Notify;
use zeroize::Zeroizing;

use crate::adapter::ChainAdapter;
use crate::address::{Address, DerivationPath, KeySource, WatchedAddress};
use crate::amount::Amount;
use crate::asset::AssetId;
use crate::build::BuildRequest;
use crate::chain::ChainId;
use crate::clock::{Clock, ClockError, duration_millis};
use crate::control::AddressControl;
use crate::cursor::{
    CursorBytes, CursorScope, CursorStore, HeldReservation, ReservationSlot, ScanAdvance,
    ScanStream,
};
use crate::endpoint::EndpointLabel;
use crate::error::{ChainError, CoreError, KeyError};
use crate::event::{BalanceUpdate, EventSink, WalletEvent};
use crate::fee::FeeSelection;
use crate::pin::{PinStore, SpkiPin};
use crate::record::{TxRecord, TxSource};
use crate::secret::{KeyKind, KeyMaterial};
use crate::send::{SendAmount, TxRequest};

mod changed;
mod send_rules;

pub use self::changed::{JsonChange, assert_reads_any, changed_bytes, changed_json, json_change};
pub use self::send_rules::{
    ExpiringRig, Offer, SendRig, a_discarded_build_leaves_nothing_behind,
    a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing,
    a_pass_offers_an_unclear_payment_again_as_the_same_bytes,
    a_payment_no_endpoint_was_offered_is_dropped_and_never_sent,
    a_payment_stored_by_a_write_that_reported_a_failure_is_never_sent,
    a_payment_that_could_not_be_stored_is_never_sent,
    a_payment_that_may_have_left_stays_followed_once_no_endpoint_is_up,
    a_payment_that_was_never_recorded_is_listed_after_a_restart,
    a_payment_whose_end_was_lost_is_reported_again,
    a_second_attempt_that_cannot_be_stored_is_unresolved,
    an_unclear_broadcast_survives_a_discard_and_a_restart,
    an_unreadable_stored_send_blocks_everything_and_is_left_as_it_was,
    watching_the_same_address_again_brings_no_settled_send_back,
};

pub const MARKER: &str = "zzzzmarker";
pub const MARKER_PHRASE: &str = "zzzzmarker qqqqsecret abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

#[track_caller]
pub fn assert_redacted(what: &str, input: &str, error: &(impl fmt::Display + fmt::Debug)) {
    let display = error.to_string();
    let debug = format!("{error:?}");
    for token in input.split(|c: char| !c.is_ascii_alphanumeric()) {
        if token.chars().count() < 4 {
            continue;
        }
        assert!(!display.contains(token), "{what}: Display leaked a {}-char token", token.len());
        assert!(!debug.contains(token), "{what}: Debug leaked a {}-char token", token.len());
    }
}

#[track_caller]
pub fn assert_rejected_without_leak<T>(what: &str, input: &str, result: Result<T, KeyError>) {
    let Err(error) = result else { panic!("{what}: expected a rejection") };
    assert_redacted(what, input, &error);
}

#[track_caller]
pub fn assert_refused(error: &ChainError, message: &str) {
    assert!(
        matches!(error, ChainError::InvalidInput { detail: text, .. } if text == message),
        "expected {message:?}, got {error:?}"
    );
}

pub fn endpoint() -> EndpointLabel {
    EndpointLabel::new("https", "node.invalid", None)
}

/// Without what every pass says about a send still on its way, which [`detected`] has too.
pub fn records(events: &[WalletEvent]) -> Vec<TxRecord> {
    let mut records = detected(events);
    records.retain(|record| record.source != TxSource::Broadcast);
    records
}

pub fn detected(events: &[WalletEvent]) -> Vec<TxRecord> {
    events
        .iter()
        .filter_map(|event| {
            if let WalletEvent::TxDetected(record) = event { Some(record.clone()) } else { None }
        })
        .collect()
}

pub fn balance_updates(events: &[WalletEvent]) -> Vec<BalanceUpdate> {
    events
        .iter()
        .filter_map(|event| {
            if let WalletEvent::BalanceChanged(update) = event {
                Some(update.clone())
            } else {
                None
            }
        })
        .collect()
}

pub fn controls(events: &[WalletEvent]) -> Vec<(i64, AddressControl)> {
    events
        .iter()
        .filter_map(|event| {
            if let WalletEvent::ControlChanged(update) = event {
                Some((update.address_id, update.control))
            } else {
                None
            }
        })
        .collect()
}

pub fn balances(events: &[WalletEvent]) -> Vec<(i64, AssetId, Amount)> {
    let updates = balance_updates(events).into_iter();
    updates.map(|update| (update.address_id, update.asset, update.balance)).collect()
}

#[derive(Debug)]
pub struct FakeClock {
    unix_millis: AtomicU64,
    elapsed_millis: AtomicU64,
}

impl FakeClock {
    /// 2026-01-01T00:00:00Z.
    pub const DEFAULT_UNIX_MILLIS: u64 = 1_767_225_600_000;

    pub const fn new(unix_millis: u64) -> Self {
        Self { unix_millis: AtomicU64::new(unix_millis), elapsed_millis: AtomicU64::new(0) }
    }

    pub fn advance(&self, by: Duration) {
        let millis = duration_millis(by);
        self.unix_millis.fetch_add(millis, Ordering::SeqCst);
        self.elapsed_millis.fetch_add(millis, Ordering::SeqCst);
    }

    pub fn set_unix_millis(&self, unix_millis: u64) {
        self.unix_millis.store(unix_millis, Ordering::SeqCst);
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new(Self::DEFAULT_UNIX_MILLIS)
    }
}

impl Clock for FakeClock {
    fn now_millis(&self) -> Result<u64, ClockError> {
        Ok(self.unix_millis.load(Ordering::SeqCst))
    }

    fn elapsed_millis(&self) -> u64 {
        self.elapsed_millis.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FailingClock;

impl Clock for FailingClock {
    fn now_millis(&self) -> Result<u64, ClockError> {
        Err(ClockError::BeforeEpoch)
    }

    fn elapsed_millis(&self) -> u64 {
        0
    }
}

#[derive(Debug, Default)]
pub struct FakeEventSink {
    events: Mutex<Vec<WalletEvent>>,
}

impl FakeEventSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn drain(&self) -> Vec<WalletEvent> {
        take(&mut *self.events.lock())
    }

    pub fn records(&self) -> Vec<TxRecord> {
        records(&self.drain())
    }

    pub fn detected(&self) -> Vec<TxRecord> {
        detected(&self.drain())
    }

    pub fn len(&self) -> usize {
        self.events.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.lock().is_empty()
    }
}

#[async_trait]
impl EventSink for FakeEventSink {
    async fn emit(&self, event: WalletEvent) {
        self.events.lock().push(event);
    }

    fn try_emit(&self, event: WalletEvent) {
        self.events.lock().push(event);
    }
}

/// Advances queue until `commit`. A commit skips any advance whose pair was last read before
/// a `discard`, so progress from a pass that read rolled-back state never lands.
#[derive(Debug, Default)]
pub struct ControlledCursorStore {
    committed: MemoryCursorStore,
    has_scan_error: AtomicBool,
    has_reservation_error: AtomicBool,
    scan_reads: AtomicU64,
    queued: Mutex<Vec<(u64, ScanAdvance)>>,
    discards: AtomicU64,
    discards_at_read: Mutex<HashMap<(CursorScope, ScanStream), u64>>,
}

impl ControlledCursorStore {
    pub const fn committed(&self) -> &MemoryCursorStore {
        &self.committed
    }

    pub const fn scan_failure(&self) -> &AtomicBool {
        &self.has_scan_error
    }

    pub const fn reservation_failure(&self) -> &AtomicBool {
        &self.has_reservation_error
    }

    pub fn scan_read_count(&self) -> u64 {
        self.scan_reads.load(Ordering::SeqCst)
    }

    pub async fn commit(&self) {
        self.commit_prefix(usize::MAX).await;
    }

    pub async fn commit_prefix(&self, count: usize) {
        let queued: Vec<_> = {
            let mut queued = self.queued.lock();
            let count = count.min(queued.len());
            queued.drain(..count).collect()
        };
        for (discards_at_read, row) in queued {
            if discards_at_read == self.discards.load(Ordering::SeqCst) {
                self.committed
                    .advance(row.scope, row.stream, row.cursor)
                    .await
                    .expect("the memory store takes every advance");
            }
        }
    }

    pub fn discard(&self) {
        self.queued.lock().clear();
        self.discards.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl CursorStore for ControlledCursorStore {
    async fn load_scans(
        &self,
        scopes: &[CursorScope],
        streams: &[ScanStream],
    ) -> Result<Vec<ScanAdvance>, CoreError> {
        self.scan_reads.fetch_add(1, Ordering::SeqCst);
        if self.has_scan_error.load(Ordering::SeqCst) {
            return Err(CoreError::internal_without_source("injected scan read failure"));
        }
        let discards = self.discards.load(Ordering::SeqCst);
        let rows = self.committed.load_scans(scopes, streams).await?;
        let mut discards_at_read = self.discards_at_read.lock();
        for &scope in scopes {
            for &stream in streams {
                discards_at_read.insert((scope, stream), discards);
            }
        }
        Ok(rows)
    }

    async fn load_reservations(
        &self,
        scopes: &[CursorScope],
        slots: &[ReservationSlot],
    ) -> Result<Vec<HeldReservation>, CoreError> {
        if self.has_reservation_error.load(Ordering::SeqCst) {
            return Err(CoreError::internal_without_source("injected reservation read failure"));
        }
        self.committed.load_reservations(scopes, slots).await
    }

    async fn advance(
        &self,
        scope: CursorScope,
        stream: ScanStream,
        cursor: CursorBytes,
    ) -> Result<(), CoreError> {
        let discards_at_read =
            self.discards_at_read.lock().get(&(scope, stream)).copied().unwrap_or(0);
        self.queued.lock().push((discards_at_read, ScanAdvance { scope, stream, cursor }));
        Ok(())
    }

    async fn reserve(
        &self,
        scope: CursorScope,
        slot: ReservationSlot,
        payload: CursorBytes,
    ) -> Result<(), CoreError> {
        self.committed.reserve(scope, slot, payload).await
    }

    async fn reserve_all(&self, reservations: Vec<HeldReservation>) -> Result<(), CoreError> {
        self.committed.reserve_all(reservations).await
    }
}

#[derive(Debug, Default)]
pub struct MemoryPinStore {
    pins: Mutex<HashMap<(ChainId, String, u16), SpkiPin>>,
}

impl MemoryPinStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl PinStore for MemoryPinStore {
    fn get(&self, chain: ChainId, host: &str, port: u16) -> Option<SpkiPin> {
        self.pins.lock().get(&(chain, host.to_owned(), port)).copied()
    }

    fn put(&self, chain: ChainId, host: &str, port: u16, pin: SpkiPin) {
        self.pins.lock().insert((chain, host.to_owned(), port), pin);
    }
}

#[derive(Debug, Default)]
pub struct MemoryCursorStore {
    scans: Mutex<HashMap<(CursorScope, ScanStream), CursorBytes>>,
    reservations: Mutex<HashMap<(CursorScope, ReservationSlot), CursorBytes>>,
    advance_count: AtomicU64,
    reserve_count: AtomicU64,
    is_refusing_scans: AtomicBool,
    is_refusing_reservations: AtomicBool,
    is_losing_answer: AtomicBool,
    is_pausing_scans: AtomicBool,
    is_pausing_reservations: AtomicBool,
    entered: Notify,
    resume: Notify,
}

impl MemoryCursorStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.scans.lock().len() + self.reservations.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn advance_count(&self) -> u64 {
        self.advance_count.load(Ordering::SeqCst)
    }

    pub fn reserve_count(&self) -> u64 {
        self.reserve_count.load(Ordering::SeqCst)
    }

    pub const fn scan_refusal(&self) -> &AtomicBool {
        &self.is_refusing_scans
    }

    pub const fn reservation_refusal(&self) -> &AtomicBool {
        &self.is_refusing_reservations
    }

    /// The next reservation lands and is still reported as failed, as when the disk refuses the last
    /// sync.
    pub const fn lost_answer(&self) -> &AtomicBool {
        &self.is_losing_answer
    }

    pub const fn scan_pause(&self) -> &AtomicBool {
        &self.is_pausing_scans
    }

    pub const fn reservation_pause(&self) -> &AtomicBool {
        &self.is_pausing_reservations
    }

    pub const fn entered(&self) -> &Notify {
        &self.entered
    }

    pub const fn resume(&self) -> &Notify {
        &self.resume
    }

    async fn pause_if(&self, flag: &AtomicBool) {
        if flag.swap(false, Ordering::SeqCst) {
            self.entered.notify_one();
            self.resume.notified().await;
        }
    }

    fn refuse_if(flag: &AtomicBool) -> Result<(), CoreError> {
        if flag.load(Ordering::SeqCst) {
            let refused = io::Error::other("the store refused the write");
            return Err(CoreError::storage("the fake store", refused));
        }
        Ok(())
    }
}

#[async_trait]
impl CursorStore for MemoryCursorStore {
    async fn load_scans(
        &self,
        scopes: &[CursorScope],
        streams: &[ScanStream],
    ) -> Result<Vec<ScanAdvance>, CoreError> {
        let scans = {
            let guard = self.scans.lock();
            let mut scans = Vec::new();
            for &scope in scopes {
                for &stream in streams {
                    if let Some(cursor) = guard.get(&(scope, stream)) {
                        scans.push(ScanAdvance { scope, stream, cursor: cursor.clone() });
                    }
                }
            }
            scans
        };
        self.pause_if(&self.is_pausing_scans).await;
        Ok(scans)
    }

    async fn load_reservations(
        &self,
        scopes: &[CursorScope],
        slots: &[ReservationSlot],
    ) -> Result<Vec<HeldReservation>, CoreError> {
        let guard = self.reservations.lock();
        let mut reservations = Vec::new();
        for &scope in scopes {
            for &slot in slots {
                if let Some(payload) = guard.get(&(scope, slot)) {
                    reservations.push(HeldReservation { scope, slot, payload: payload.clone() });
                }
            }
        }
        Ok(reservations)
    }

    async fn advance(
        &self,
        scope: CursorScope,
        stream: ScanStream,
        cursor: CursorBytes,
    ) -> Result<(), CoreError> {
        Self::refuse_if(&self.is_refusing_scans)?;
        self.advance_count.fetch_add(1, Ordering::SeqCst);
        self.scans.lock().insert((scope, stream), cursor);
        Ok(())
    }

    async fn reserve(
        &self,
        scope: CursorScope,
        slot: ReservationSlot,
        payload: CursorBytes,
    ) -> Result<(), CoreError> {
        Self::refuse_if(&self.is_refusing_reservations)?;
        self.pause_if(&self.is_pausing_reservations).await;
        self.reserve_count.fetch_add(1, Ordering::SeqCst);
        self.reservations.lock().insert((scope, slot), payload);
        let is_lost = AtomicBool::new(self.is_losing_answer.swap(false, Ordering::SeqCst));
        Self::refuse_if(&is_lost)
    }

    async fn reserve_all(&self, reservations: Vec<HeldReservation>) -> Result<(), CoreError> {
        Self::refuse_if(&self.is_refusing_reservations)?;
        self.reserve_count.fetch_add(1, Ordering::SeqCst);
        let mut held = self.reservations.lock();
        for HeldReservation { scope, slot, payload } in reservations {
            held.insert((scope, slot), payload);
        }
        let is_lost = AtomicBool::new(self.is_losing_answer.swap(false, Ordering::SeqCst));
        Self::refuse_if(&is_lost)
    }
}

/// The rows of a store as a release wrote them, in `tests/stored/<release>/<name>.txt` of the
/// crate that wrote them.
///
/// Each line is an address or `wallet`, a stream or slot, and a payload, which is in hex unless it
/// is JSON.
pub struct StoredCase {
    pub release: String,
    pub name: String,
    rows: String,
}

impl fmt::Debug for StoredCase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.release, self.name)
    }
}

impl StoredCase {
    pub async fn restore(&self, cursors: &dyn CursorStore) {
        for line in self.rows.lines() {
            let mut fields = line.splitn(3, ' ');
            let mut field = || fields.next().expect("a row has three fields");
            let scope = match field() {
                "wallet" => CursorScope::Wallet,
                address_id => CursorScope::Address(address_id.parse().expect("an address id")),
            };
            let (name, payload) = (field(), field());
            let bytes = if payload.starts_with('{') {
                payload.as_bytes().to_vec()
            } else {
                hex::decode(payload).expect("a payload is json or hex")
            };
            let payload = CursorBytes::new(bytes);
            let written = if let Some(stream) = ScanStream::parse(name) {
                cursors.advance(scope, stream, payload).await
            } else {
                let slot = ReservationSlot::parse(name).expect("a stream or a slot");
                cursors.reserve(scope, slot, payload).await
            };
            written.expect("the store takes it");
        }
    }
}

fn stored_rows(cursors: &MemoryCursorStore) -> String {
    let scans = cursors.scans.lock();
    let reservations = cursors.reservations.lock();
    let scans = scans.iter().map(|((scope, stream), bytes)| (scope, stream.as_str(), bytes));
    let sends = reservations.iter().map(|((scope, slot), bytes)| (scope, slot.as_str(), bytes));
    let mut lines: Vec<String> = scans
        .chain(sends)
        .map(|(scope, name, payload)| {
            let owner =
                scope.address_id().map_or_else(|| String::from("wallet"), |id| id.to_string());
            let payload = payload.with_bytes(|bytes| match str::from_utf8(bytes) {
                Ok(text) if text.starts_with('{') => text.to_owned(),
                _ => hex::encode(bytes),
            });
            format!("{owner} {name} {payload}\n")
        })
        .collect();
    lines.sort();
    lines.concat()
}

/// Leaves a release that is recorded alone, because this version writes other bytes.
pub fn record_stored(directory: &str, release: &str, cases: &[(&str, &MemoryCursorStore)]) {
    let directory = Path::new(directory).join(release);
    if directory.exists() {
        return;
    }
    fs::create_dir_all(&directory).expect("the directory is made");
    for (name, cursors) in cases {
        fs::write(directory.join(format!("{name}.txt")), stored_rows(cursors))
            .expect("the rows are written");
    }
}

/// What each release up to and including `latest` stored.
pub fn stored_cases(directory: &str, latest: &str) -> Vec<StoredCase> {
    let is_recorded = Path::new(directory).join(latest).exists();
    assert!(is_recorded, "record what {latest} stores with `just stored`");
    let sorted = |directory: &Path| {
        let entries = fs::read_dir(directory).expect("the directory is there");
        let mut paths: Vec<PathBuf> =
            entries.map(|entry| entry.expect("its entries read").path()).collect();
        paths.sort();
        paths
    };
    let stem = |path: &Path| path.file_stem().expect("a name").to_string_lossy().into_owned();
    sorted(Path::new(directory))
        .iter()
        .flat_map(|release| sorted(release).into_iter().map(move |file| (release.clone(), file)))
        .map(|(release, file)| StoredCase {
            release: release.file_name().expect("a name").to_string_lossy().into_owned(),
            name: stem(&file),
            rows: fs::read_to_string(&file).expect("the rows read"),
        })
        .collect()
}

/// Those of `addresses` that `adapter` finds in use, as it hands them out, and how it ends.
pub async fn search_for(
    adapter: &dyn ChainAdapter,
    chain: ChainId,
    addresses: &[&str],
) -> (Vec<String>, Result<(), ChainError>) {
    let addresses: Vec<Address> = addresses
        .iter()
        .map(|address| Address::assume_canonical(chain, (*address).to_owned()))
        .collect();
    let found = Mutex::new(Vec::new());
    let hand_over = |address: Address| found.lock().push(address.into_value());
    let search = adapter.address_search().expect("the chain can be searched");
    let outcome = search.search(&addresses, &hand_over).await;
    (found.into_inner(), outcome)
}

pub fn key_material(kind: KeyKind, fill: u8) -> KeyMaterial {
    key_material_of(kind, vec![fill; 32])
}

pub fn key_material_of(kind: KeyKind, bytes: Vec<u8>) -> KeyMaterial {
    KeyMaterial::new(kind, Zeroizing::new(bytes))
}

pub fn build_request(chains: &[ChainId]) -> BuildRequest {
    BuildRequest {
        chains: chains.to_vec(),
        cursors: Arc::new(MemoryCursorStore::new()),
        proxy: None,
        api_keys: BTreeMap::new(),
        restore_heights: BTreeMap::new(),
        account_keys: BTreeMap::new(),
        imported_accounts: BTreeSet::new(),
        tokens: Vec::new(),
    }
}

#[derive(Debug, Clone)]
#[must_use]
pub struct WatchedAddressBuilder {
    watched: WatchedAddress,
}

impl WatchedAddressBuilder {
    pub fn new(id: i64, chain: ChainId, address: &str) -> Self {
        Self {
            watched: WatchedAddress {
                id,
                address: Address::assume_canonical(chain, address),
                source: KeySource::Derived { path: DerivationPath::new("m/0") },
                pubkey: None,
            },
        }
    }

    pub fn subaddress(mut self, major: u32, minor: u32) -> Self {
        self.watched.source = KeySource::Subaddress { major, minor };
        self
    }

    pub fn build(self) -> WatchedAddress {
        self.watched
    }
}

#[derive(Debug, Clone)]
#[must_use]
pub struct TxRequestBuilder {
    request: TxRequest,
}

impl TxRequestBuilder {
    pub fn new(source_id: i64, to: &str, asset: AssetId, amount: Amount) -> Self {
        Self {
            request: TxRequest {
                from_address_ids: vec![source_id],
                to: to.to_owned(),
                destination_tag: None,
                comment: None,
                expires_at_unix_secs: None,
                should_delete_account: false,
                asset,
                amount: SendAmount::Exact { value: amount },
                fee: FeeSelection::NORMAL,
                nonce: None,
                data: None,
            },
        }
    }

    pub const fn send_max(mut self) -> Self {
        self.request.amount = SendAmount::Max;
        self
    }

    pub fn sources(mut self, source_ids: &[i64]) -> Self {
        self.request.from_address_ids = source_ids.to_vec();
        self
    }

    pub fn fee(mut self, fee: FeeSelection) -> Self {
        self.request.fee = fee;
        self
    }

    pub const fn nonce(mut self, nonce: u64) -> Self {
        self.request.nonce = Some(nonce);
        self
    }

    pub fn data(mut self, data: &str) -> Self {
        self.request.data = Some(data.to_owned());
        self
    }

    pub fn build(self) -> TxRequest {
        self.request
    }
}
