use std::path::{Path, PathBuf};
use std::sync::Arc;

use jelly_core::{
    Amount, AssetId, ChainId, CursorScope, DerivationPath, KeySource, PassphrasePolicy, ScanStream,
    TxDirection, TxId, TxRecord, WalletColor, test_util::FakeClock,
};
use jelly_store::{
    AddressRow, NewAddress, NewWallet, Recovered, Store, StoreError, TxGroupFilter, WalletRow,
};
use tempfile::TempDir;

pub(crate) const DB_FILE: &str = "jelly.sqlite";

#[derive(Debug)]
pub(crate) struct Harness {
    pub(crate) store: Store,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) recovered: Recovered,
    pub(crate) directory: PathBuf,
    /// Declared last so the store's connections drop before the directory is removed.
    scratch: TempDir,
}

pub(crate) async fn harness() -> Harness {
    let scratch = tempfile::tempdir().expect("a temp dir");
    let directory = scratch.path().to_path_buf();
    let clock = Arc::new(FakeClock::default());
    let (store, recovered) = open_in(&directory, &clock).await.expect("a fresh store opens");
    Harness { store, clock, recovered, directory, scratch }
}

#[derive(Debug)]
pub(crate) struct Closed {
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) directory: PathBuf,
    scratch: TempDir,
}

impl Harness {
    pub(crate) async fn close(self) -> Closed {
        let Self { store, clock, directory, scratch, .. } = self;
        store.close().await.expect("the store closes");
        Closed { clock, directory, scratch }
    }
}

impl Closed {
    pub(crate) async fn open(self) -> Harness {
        let Self { clock, directory, scratch } = self;
        let (store, recovered) = open_in(&directory, &clock).await.expect("the store reopens");
        Harness { store, clock, recovered, directory, scratch }
    }
}

pub(crate) async fn open_in(
    directory: &Path,
    clock: &Arc<FakeClock>,
) -> Result<(Store, Recovered), StoreError> {
    Store::open(directory, Arc::<FakeClock>::clone(clock)).await
}

pub(crate) fn db_path(directory: &Path) -> PathBuf {
    directory.join(DB_FILE)
}

pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn new_wallet(name: &str) -> NewWallet {
    NewWallet {
        name: name.to_owned(),
        color: WalletColor::default(),
        passphrase_policy: PassphrasePolicy::None,
        is_backed_up: false,
    }
}

pub(crate) fn new_address(wallet_id: i64, chain: ChainId, address: &str) -> NewAddress {
    NewAddress {
        wallet_id,
        chain,
        address: address.to_owned(),
        source: KeySource::Derived { path: DerivationPath::new("m/84'/0'/0'/0/0") },
        script_kind: None,
        derivation_index: Some(0),
        label: None,
    }
}

pub(crate) async fn wallet(store: &Store, name: &str) -> WalletRow {
    store.insert_wallet(new_wallet(name)).await.expect("the wallet is created")
}

pub(crate) async fn address(
    store: &Store,
    wallet_id: i64,
    chain: ChainId,
    address: &str,
) -> AddressRow {
    store
        .insert_address(new_address(wallet_id, chain, address))
        .await
        .expect("the address is added")
}

pub(crate) fn record(address_id: i64, txid: &str, timestamp: Option<i64>) -> TxRecord {
    let builder = TxRecord::builder(
        AssetId::Native(ChainId::Bitcoin),
        address_id,
        TxId::new(ChainId::Bitcoin, txid),
        TxDirection::Incoming,
        Amount::from_base_units(1_000),
    );
    match timestamp {
        Some(stamp) => builder.confirmed_at(800_000, Some(stamp), 800_000).build(),
        None => builder.build(),
    }
}

pub(crate) const fn group_filter(wallet_id: i64) -> TxGroupFilter {
    TxGroupFilter {
        wallet_id,
        chain: None,
        asset: None,
        txid: None,
        direction: None,
        search: None,
        cursor: None,
    }
}

pub(crate) async fn scan(store: &Store, address_id: i64, stream: ScanStream) -> Option<Vec<u8>> {
    let rows = store
        .load_scans(vec![CursorScope::Address(address_id)], vec![stream])
        .await
        .expect("the scans load");
    rows.first().map(|row| row.cursor.with_bytes(<[u8]>::to_vec))
}
