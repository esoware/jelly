use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use jelly_core::{
    AssetId, BalanceUpdate, ChainId, Clock, CursorBytes, CursorScope, CustomToken,
    EndpointHealthRecord, EndpointOverride, HeldReservation, ReservationSlot, ScanAdvance,
    ScanStream, Token, WalletColor,
};
use rusqlite::Connection;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::spawn_blocking;

use crate::address::{AddressRow, NewAddress};
use crate::balance::AssetBalance;
use crate::contact::{ContactEdit, ContactRow, NewContact};
use crate::db::{self, ReadPool, Recovered};
use crate::error::StoreError;
use crate::history::{MinedTx, TxFilter, TxGroupFilter, TxGroupPage, TxPage, TxRow};
use crate::pin::PinRow;
use crate::token::{TokenLabel, TokenRow};
use crate::wallet::{ChainStatePatch, ChainStateRow, NewWallet, WalletRow, WalletSettingsRow};

#[derive(Debug)]
pub struct Store {
    /// Released in the blocking task after the commit, so the next holder sees every
    /// dispatched write.
    writer: Arc<Mutex<Connection>>,
    readers: Arc<ReadPool>,
    read_slots: Arc<Semaphore>,
    clock: Arc<dyn Clock>,
}

#[derive(Debug)]
pub(crate) struct Reader<'a> {
    pub(crate) connection: &'a Connection,
}

#[derive(Debug)]
pub struct Writer<'a> {
    pub(crate) connection: &'a Connection,
    pub(crate) now_unix_secs: i64,
}

macro_rules! forward {
    ($via:ident => $(
        fn $name:ident ( $($arg:ident : $ty:ty),* ) -> $out:ty = |$handle:ident| $call:expr;
    )*) => {
        impl Store {
            $(
                pub async fn $name(&self, $($arg: $ty),*) -> Result<$out, StoreError> {
                    self.$via(move |$handle| $call).await
                }
            )*
        }
    };
}

forward! { read =>
    fn get_wallet(wallet_id: i64) -> WalletRow = |reader| reader.get_wallet(wallet_id);
    fn list_wallets() -> Vec<WalletRow> = |reader| reader.list_wallets();
    fn get_wallet_settings(wallet_id: i64) -> WalletSettingsRow =
        |reader| reader.get_wallet_settings(wallet_id);
    fn list_chain_states(wallet_id: i64) -> Vec<ChainStateRow> =
        |reader| reader.list_chain_states(wallet_id);

    fn get_address(address_id: i64) -> AddressRow = |reader| reader.get_address(address_id);
    fn get_addresses(address_ids: Vec<i64>) -> Vec<AddressRow> =
        |reader| address_ids.iter().map(|&address_id| reader.get_address(address_id)).collect();
    fn list_addresses(wallet_id: i64, chain: Option<ChainId>) -> Vec<AddressRow> =
        |reader| reader.list_addresses(wallet_id, chain);
    fn count_standalone_keys(wallet_id: i64) -> u32 =
        |reader| reader.count_standalone_keys(wallet_id);

    fn get_contact(wallet_id: i64, contact_id: i64) -> ContactRow =
        |reader| reader.get_contact(wallet_id, contact_id);
    fn list_contacts(wallet_id: i64) -> Vec<ContactRow> = |reader| reader.list_contacts(wallet_id);

    fn list_tokens(wallet_id: i64) -> Vec<TokenRow> = |reader| reader.list_tokens(wallet_id);
    fn list_bare_tokens(wallet_id: i64) -> Vec<CustomToken> =
        |reader| reader.list_bare_tokens(wallet_id);
    fn hidden_tokens(wallet_id: i64) -> BTreeSet<Token> =
        |reader| reader.hidden_tokens(wallet_id);

    fn list_balances(wallet_id: i64) -> Vec<BalanceUpdate> =
        |reader| reader.list_balances(wallet_id);
    fn balance_totals(wallet_id: i64) -> BTreeMap<AssetId, AssetBalance> =
        |reader| reader.balance_totals(wallet_id);

    fn list_txs(filter: TxFilter) -> TxPage = |reader| reader.list_txs(filter);
    fn pending_sends(wallet_id: i64) -> Vec<TxRow> = |reader| reader.pending_sends(wallet_id);
    fn newest_mined(wallet_id: i64, chain: ChainId) -> Vec<MinedTx> =
        |reader| reader.newest_mined(wallet_id, chain);
    fn list_tx_groups(filter: TxGroupFilter) -> TxGroupPage =
        |reader| reader.list_tx_groups(filter);

    fn load_scans(scopes: Vec<CursorScope>, streams: Vec<ScanStream>) -> Vec<ScanAdvance> =
        |reader| reader.load_scans(&scopes, &streams);

    fn list_endpoints() -> Vec<(ChainId, EndpointOverride)> = |reader| reader.list_endpoints();
    fn list_endpoint_health() -> Vec<EndpointHealthRecord> = |reader| reader.list_endpoint_health();

    fn list_pins() -> Vec<PinRow> = |reader| reader.list_pins();
}

forward! { transact =>
    fn insert_wallet(new: NewWallet) -> WalletRow = |writer| writer.insert_wallet(None, &new);
    fn insert_wallet_at(wallet_id: i64, new: NewWallet) -> WalletRow =
        |writer| writer.insert_wallet(Some(wallet_id), &new);
    fn update_wallet(wallet_id: i64, name: String, color: WalletColor) -> WalletRow =
        |writer| writer.update_wallet(wallet_id, &name, &color);
    fn delete_wallet(wallet_id: i64) -> () = |writer| writer.delete_wallet(wallet_id);
    fn set_chain_state(wallet_id: i64, chain: ChainId, patch: ChainStatePatch) -> () =
        |writer| writer.set_chain_state(wallet_id, chain, patch);

    fn insert_address(new: NewAddress) -> AddressRow = |writer| writer.insert_address(&new);
    fn set_address_label(address_id: i64, label: Option<String>) -> AddressRow =
        |writer| writer.set_address_label(address_id, label.as_deref());
    fn delete_address(address_id: i64) -> () = |writer| writer.delete_address(address_id);

    fn insert_contact(new: NewContact) -> ContactRow = |writer| writer.insert_contact(&new);
    fn update_contact(wallet_id: i64, contact_id: i64, edit: ContactEdit) -> ContactRow =
        |writer| writer.update_contact(wallet_id, contact_id, &edit);
    fn delete_contact(wallet_id: i64, contact_id: i64) -> () =
        |writer| writer.delete_contact(wallet_id, contact_id);

    fn insert_token(wallet_id: i64, row: TokenRow) -> () =
        |writer| writer.insert_token(wallet_id, &row);
    fn update_token(wallet_id: i64, token: CustomToken, label: TokenLabel) -> () =
        |writer| writer.update_token(wallet_id, token, &label);
    fn delete_token(wallet_id: i64, token: CustomToken) -> () =
        |writer| writer.delete_token(wallet_id, token);
    fn set_token_hidden(wallet_id: i64, token: Token, is_hidden: bool) -> () =
        |writer| writer.set_token_hidden(wallet_id, token, is_hidden);

    fn reserve(scope: CursorScope, slot: ReservationSlot, payload: CursorBytes) -> () =
        |writer| writer.reserve(scope, slot, &payload);
    fn reserve_all(reservations: Vec<HeldReservation>) -> () = |writer| {
        reservations.iter().try_for_each(|row| writer.reserve(row.scope, row.slot, &row.payload))
    };

    fn add_endpoint(chain: ChainId, url: String) -> () = |writer| writer.add_endpoint(chain, &url);
    fn set_endpoint_enabled(chain: ChainId, url: String, is_enabled: bool) -> () =
        |writer| writer.set_endpoint_enabled(chain, &url, is_enabled);
    fn set_endpoint_pinned(chain: ChainId, url: String, is_pinned: bool) -> () =
        |writer| writer.set_endpoint_pinned(chain, &url, is_pinned);
    fn delete_endpoint(chain: ChainId, url: String) -> () =
        |writer| writer.delete_endpoint(chain, &url);
    fn delete_endpoint_health(endpoints: Vec<(ChainId, String)>) -> () = |writer| {
        endpoints.iter().try_for_each(|(chain, url)| writer.delete_endpoint_health(*chain, url))
    };

    fn put_pin(row: PinRow) -> () = |writer| writer.put_pin(&row);
}

impl Store {
    pub async fn open(
        directory: &Path,
        clock: Arc<dyn Clock>,
    ) -> Result<(Self, Recovered), StoreError> {
        let directory = directory.to_path_buf();
        blocking(move || {
            let (writer, readers, recovered) = db::open(&directory, &*clock)?;
            let store = Self {
                writer: Arc::new(Mutex::new(writer)),
                readers: Arc::new(readers),
                read_slots: Arc::new(Semaphore::new(db::READERS)),
                clock,
            };
            Ok((store, recovered))
        })
        .await
    }

    pub async fn close(self) -> Result<(), StoreError> {
        let Self { writer, readers, .. } = self;
        let connection = writer.lock_owned().await;
        blocking(move || db::close(&connection, &readers)).await
    }

    pub async fn transact<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Writer<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let now_unix_secs = self.clock.now_secs()?;
        let mut writer = Arc::clone(&self.writer).lock_owned().await;
        // The guard moves into the blocking task, so a canceled caller can't release the
        // writer before the commit.
        blocking(move || {
            db::write(&mut writer, |connection| work(&Writer { connection, now_unix_secs }))
        })
        .await
    }

    /// One transaction for the whole set, because this runs on exit and `synchronous = FULL`
    /// costs an fsync per transaction.
    pub async fn put_endpoint_health(
        &self,
        records: Vec<EndpointHealthRecord>,
    ) -> Result<(), StoreError> {
        if records.is_empty() {
            return Ok(());
        }
        self.transact(move |writer| writer.put_endpoint_health(&records)).await
    }

    /// Waits for the writer, so a replacement adapter sees reservations whose callers were
    /// canceled after dispatching them. Reads there too, since a wait for a read slot would hold up
    /// every write.
    pub async fn load_reservations(
        &self,
        scopes: Vec<CursorScope>,
        slots: Vec<ReservationSlot>,
    ) -> Result<Vec<HeldReservation>, StoreError> {
        let writer = Arc::clone(&self.writer).lock_owned().await;
        blocking(move || Reader { connection: &writer }.load_reservations(&scopes, &slots)).await
    }

    async fn read<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Reader<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let slot = Arc::clone(&self.read_slots)
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        let readers = Arc::clone(&self.readers);
        blocking(move || {
            // Dropping the caller doesn't stop the read.
            let _slot = slot;
            readers.read(|connection| work(&Reader { connection }))
        })
        .await
    }
}

async fn blocking<T, F>(work: F) -> Result<T, StoreError>
where
    F: FnOnce() -> Result<T, StoreError> + Send + 'static,
    T: Send + 'static,
{
    spawn_blocking(work).await?
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use jelly_core::{
        Amount, AssetId, BalanceUpdate, ChainId, Clock as _, CoreError, CursorBytes, CursorScope,
        DerivationPath, ErrorCode, KeySource, PassphrasePolicy, ReservationSlot, ScanAdvance,
        ScanStream, TxDirection, TxId, TxRecord, WalletColor, test_util::FakeClock,
    };
    use rusqlite::ffi;
    use tempfile::TempDir;
    use tokio::task::JoinSet;
    use tokio::time::timeout;

    use super::Store;
    use crate::address::NewAddress;
    use crate::db::READERS;
    use crate::error::StoreError;
    use crate::history::TxFilter;
    use crate::tx::TxWrite;
    use crate::wallet::{ChainStatePatch, NewWallet};

    const fn assert_send_sync<T: Send + Sync>() {}

    const _: () = assert_send_sync::<Store>();

    async fn opened(clock: &Arc<FakeClock>) -> (TempDir, Store) {
        let scratch = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(scratch.path(), Arc::<FakeClock>::clone(clock)).await.unwrap();
        (scratch, store)
    }

    fn new_wallet(name: &str) -> NewWallet {
        NewWallet {
            name: name.to_owned(),
            color: WalletColor::default(),
            passphrase_policy: PassphrasePolicy::None,
        }
    }

    fn new_address(wallet_id: i64) -> NewAddress {
        NewAddress {
            wallet_id,
            chain: ChainId::Bitcoin,
            address: String::from("bc1qunit"),
            source: KeySource::Derived { path: DerivationPath::new("m/84'/0'/0'/0/0") },
            script_kind: None,
            derivation_index: Some(0),
            label: None,
        }
    }

    #[tokio::test]
    async fn one_transaction_creates_a_wallet_and_its_first_address_under_one_timestamp() {
        let clock = Arc::new(FakeClock::default());
        let (_scratch, store) = opened(&clock).await;
        let now = clock.now_secs().unwrap();

        let ticking = Arc::clone(&clock);
        let (wallet, address) = store
            .transact(move |writer| {
                let wallet = writer.insert_wallet(None, &new_wallet("first run"))?;
                ticking.advance(Duration::from_secs(60));
                let address = writer.insert_address(&new_address(wallet.id))?;
                Ok((wallet, address))
            })
            .await
            .unwrap();
        assert_eq!(wallet.created_at_unix_secs, now);
        let address_id = address.id;
        let address_created_at: i64 = store
            .read(move |reader| {
                let sql = "SELECT created_at FROM addresses WHERE id = ?1";
                Ok(reader.connection.query_row(sql, [address_id], |row| row.get(0))?)
            })
            .await
            .unwrap();
        assert_eq!(address_created_at, now);
    }

    #[tokio::test]
    async fn a_failed_transaction_leaves_nothing_behind() {
        let (_scratch, store) = opened(&Arc::new(FakeClock::default())).await;

        let outcome: Result<(), StoreError> = store
            .transact(|writer| {
                let wallet = writer.insert_wallet(None, &new_wallet("half")).unwrap();
                writer
                    .set_chain_state(wallet.id, ChainId::Bsc, ChainStatePatch::default())
                    .unwrap();
                Err(StoreError::Internal { context: "the transaction failed" })
            })
            .await;
        assert!(matches!(outcome, Err(StoreError::Internal { .. })), "{outcome:?}");
        assert!(store.list_wallets().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_burst_of_reads_queues_for_the_readers() {
        let (_scratch, store) = opened(&Arc::new(FakeClock::default())).await;
        let store = Arc::new(store);
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));

        let mut reads = JoinSet::new();
        for _ in 0..10 * READERS {
            let store = Arc::clone(&store);
            let running = Arc::clone(&running);
            let peak = Arc::clone(&peak);
            reads.spawn(async move {
                let read = store.read(move |_| {
                    let running_now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(running_now, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(5));
                    running.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                });
                read.await.unwrap();
            });
        }
        reads.join_all().await;
        let peak = peak.load(Ordering::SeqCst);
        assert!((1..=READERS).contains(&peak), "{peak} reads ran at once");
    }

    #[tokio::test]
    async fn reservations_load_while_every_read_slot_is_taken() {
        let (_scratch, store) = opened(&Arc::new(FakeClock::default())).await;
        let wallet = store.insert_wallet(new_wallet("sending")).await.unwrap();
        let address = store.insert_address(new_address(wallet.id)).await.unwrap();
        let (scope, slot) = (CursorScope::Address(address.id), ReservationSlot::EvmNonces);
        store.reserve(scope, slot, CursorBytes::copied(b"signed")).await.unwrap();

        assert_eq!(store.read_slots.forget_permits(READERS), READERS);
        let load = store.load_reservations(vec![scope], vec![slot]);
        let held = timeout(Duration::from_secs(10), load).await.expect("no read slot is needed");
        assert_eq!(held.unwrap().len(), 1);
    }

    async fn limit_pages(store: &Store, pages: i64) {
        let limited = store.transact(move |writer| {
            let sql = format!("PRAGMA max_page_count = {pages}");
            Ok(writer.connection.query_row(&sql, [], |row| row.get::<_, i64>(0))?)
        });
        limited.await.expect("the limit is set");
    }

    fn assert_is_full(error: StoreError) {
        let StoreError::Sqlite { source, .. } = &error else { panic!("{error:?}") };
        assert_eq!(source.sqlite_extended_error_code(), Some(ffi::SQLITE_FULL));
        assert_eq!(CoreError::from(error).code(), ErrorCode::Storage);
    }

    #[tokio::test]
    async fn a_full_disk_refuses_a_batch_whole_and_a_reservation_until_there_is_room() {
        let (_scratch, store) = opened(&Arc::new(FakeClock::default())).await;
        let wallet = store.insert_wallet(new_wallet("full")).await.unwrap();
        let address = store.insert_address(new_address(wallet.id)).await.unwrap();
        let scope = CursorScope::Address(address.id);
        let native = AssetId::Native(ChainId::Bitcoin);
        let received = |n: usize| {
            let txid = TxId::new(ChainId::Bitcoin, format!("{n:064}"));
            let amount = Amount::from_base_units(1);
            TxRecord::builder(native, address.id, txid, TxDirection::Incoming, amount).build()
        };
        let records: Vec<TxRecord> = (0..500).map(received).collect();
        let balance = BalanceUpdate::new(address.id, native, Amount::from_base_units(500));
        let advance = ScanAdvance {
            scope,
            stream: ScanStream::BitcoinElectrumStatus,
            cursor: CursorBytes::copied(b"past them"),
        };
        let write = || {
            let (records, balance, advance) = (records.clone(), balance.clone(), advance.clone());
            store.transact(move |writer| {
                let written: Vec<TxWrite> =
                    records.iter().map(|record| writer.put_tx(record)).collect::<Result<_, _>>()?;
                writer.put_balance(&balance)?;
                writer.put_scan(&advance)?;
                Ok(written)
            })
        };
        let signed = || CursorBytes::new(vec![7; 1 << 16]);

        // SQLite rounds the limit up to the pages the file has.
        limit_pages(&store, 1).await;
        assert_is_full(write().await.unwrap_err());
        assert_is_full(
            store.reserve(scope, ReservationSlot::EvmNonces, signed()).await.unwrap_err(),
        );
        assert!(store.list_txs(TxFilter::new(wallet.id)).await.unwrap().rows.is_empty());
        assert!(store.list_balances(wallet.id).await.unwrap().is_empty());
        let streams = vec![ScanStream::BitcoinElectrumStatus];
        assert!(store.load_scans(vec![scope], streams).await.unwrap().is_empty());

        limit_pages(&store, 4_294_967_294).await;
        assert_eq!(write().await.unwrap().len(), 500);
        store.reserve(scope, ReservationSlot::EvmNonces, signed()).await.unwrap();
    }
}
