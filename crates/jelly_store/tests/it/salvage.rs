use std::fs;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use jelly_core::{
    AssetId, ChainId, ChainSyncProgress, CursorBytes, CursorScope, CustomToken, DatabasePart,
    DerivationPath, EndpointOverride, KeySource, PassphrasePolicy, ReservationSlot, ScanAdvance,
    ScanStream, ScriptKind, SpkiPin, Token, TokenId, TxId, WalletColor,
};
use jelly_store::{
    AddressRow, ChainStateRow, ContactRow, NewAddress, NewContact, NewWallet, PinRow, Recovered,
    Store, SyncBatch, TokenLabel, TokenRow, TxFilter, TxNoteRow, WalletRow,
};
use rusqlite::Connection;

use crate::common::{self, Closed};

/// Everything that exists nowhere but in the database.
#[derive(Debug, PartialEq, Eq)]
struct Irreplaceable {
    wallets: Vec<(WalletRow, PassphrasePolicy, Vec<ChainStateRow>)>,
    addresses: Vec<AddressRow>,
    contacts: Vec<ContactRow>,
    notes: Vec<TxNoteRow>,
    tokens: Vec<TokenRow>,
    hidden: Vec<Token>,
    endpoints: Vec<(ChainId, EndpointOverride)>,
    pins: Vec<PinRow>,
    reservations: Vec<(CursorScope, ReservationSlot, Vec<u8>)>,
}

impl Irreplaceable {
    async fn of(store: &Store) -> Self {
        let mut found = Self {
            wallets: Vec::new(),
            addresses: Vec::new(),
            contacts: Vec::new(),
            notes: Vec::new(),
            tokens: Vec::new(),
            hidden: Vec::new(),
            endpoints: store.list_endpoints().await.expect("the fixture works"),
            pins: store.list_pins().await.expect("the fixture works"),
            reservations: Vec::new(),
        };
        for wallet in store.list_wallets().await.expect("the fixture works") {
            let id = wallet.id;
            let policy =
                store.get_wallet_settings(id).await.expect("the fixture works").passphrase_policy;
            let mut states = store.list_chain_states(id).await.expect("the fixture works");
            // A rebuilt file has a row for every chain, which says that its history is gone.
            states.retain(|state| !state.enabled);
            for state in &mut states {
                state.tip_height = None;
                state.is_history_complete = false;
            }
            found.wallets.push((wallet, policy, states));
            found
                .addresses
                .extend(store.list_addresses(id, None).await.expect("the fixture works"));
            found.contacts.extend(store.list_contacts(id).await.expect("the fixture works"));
            found.notes.extend(store.list_tx_notes(id).await.expect("the fixture works"));
            found.tokens.extend(store.list_tokens(id).await.expect("the fixture works"));
            found.hidden.extend(store.hidden_tokens(id).await.expect("the fixture works"));
        }
        let scopes = found.addresses.iter().map(|row| CursorScope::Address(row.id)).collect();
        let held = store
            .load_reservations(scopes, ReservationSlot::ALL.to_vec())
            .await
            .expect("the fixture works");
        found.reservations = held
            .into_iter()
            .map(|row| (row.scope, row.slot, row.payload.with_bytes(<[u8]>::to_vec)))
            .collect();
        found
    }
}

/// Holds a row of every kind, with gaps in the ids and enough history to fill many pages.
async fn populated() -> (Closed, Irreplaceable) {
    const ETHEREUM: ChainId = ChainId::Ethereum;
    let harness = common::harness().await;
    let store = &harness.store;
    let deleted = common::wallet(store, "deleted").await;
    for (name, policy) in [("savings", PassphrasePolicy::Prompt), ("daily", PassphrasePolicy::None)]
    {
        let color = WalletColor::parse("#22c55e").expect("the fixture works");
        let new = NewWallet {
            name: name.to_owned(),
            color,
            passphrase_policy: policy,
            is_backed_up: name == "daily",
        };
        let id = store.insert_wallet(new).await.expect("the fixture works").id;
        let chain = ChainId::Monero;
        store.set_chain_enabled(id, chain, false).await.expect("the fixture works");
        store.set_poll_secs(id, chain, Some(45)).await.expect("the fixture works");
        store.set_restore_height(id, chain, Some(3_000_000)).await.expect("the fixture works");
        let progress = ChainSyncProgress::at_tip(chain, 3_100_000, true);
        store.set_chain_progress(id, progress).await.expect("the fixture works");
        let gone = common::address(store, id, ChainId::Bitcoin, "bc1qgone").await;
        store.delete_address(gone.id).await.expect("the fixture works");
        for (chain, address, source) in [
            (
                ChainId::Bitcoin,
                "bc1qderived",
                KeySource::Derived { path: DerivationPath::new("m/84'/0'/0'/0/7") },
            ),
            (ETHEREUM, "0ximported", KeySource::Imported { vault_entry: "ab".repeat(16) }),
            (ChainId::Monero, "4subaddress", KeySource::Subaddress { major: 0, minor: 2 }),
        ] {
            let new = NewAddress {
                wallet_id: id,
                chain,
                address: address.to_owned(),
                source,
                script_kind: (chain == ChainId::Bitcoin).then_some(ScriptKind::P2wpkh),
                derivation_index: (chain != ETHEREUM).then_some(7),
                label: Some(format!("{name} {address}")),
            };
            let row = store.insert_address(new).await.expect("the fixture works");
            store
                .set_unchecked_scripts(row.id, chain == ETHEREUM)
                .await
                .expect("the fixture works");
            let scope = CursorScope::Address(row.id);
            let signed = CursorBytes::new(name.as_bytes().to_vec());
            store
                .reserve(scope, ReservationSlot::EvmNonces, signed)
                .await
                .expect("the fixture works");
            let received = |n: usize| {
                let mut record = common::record(row.id, &format!("{n:064}"), Some(1_700_000_000));
                record.asset = AssetId::Native(chain);
                record
            };
            let batch = SyncBatch {
                txs: (0..400).map(received).collect(),
                scans: vec![ScanAdvance {
                    scope,
                    stream: ScanStream::EvmLogScan,
                    cursor: CursorBytes::copied(b"read up to here"),
                }],
                ..SyncBatch::default()
            };
            store.apply_sync_batch(batch).await.expect("the fixture works");
        }
        let contact = NewContact {
            wallet_id: id,
            chain: ETHEREUM,
            address: "0xfriend".to_owned(),
            reference: "invoice 7".to_owned(),
            name: "Friend".to_owned(),
            note: Some("from work".to_owned()),
        };
        store.insert_contact(contact).await.expect("the fixture works");
        let txid = TxId::new(ETHEREUM, "0xnoted");
        let note = Some(format!("{name} rent"));
        store.set_tx_note(id, txid, note).await.expect("the fixture works");
        let token = CustomToken::new(ETHEREUM, "0x4d224452801ACEd8B2F0aebE155379bb5D594381", 18);
        let label = TokenLabel { name: "Ape".to_owned(), symbol: "APE".to_owned(), logo: None };
        store
            .insert_token(id, TokenRow { token: token.expect("the fixture works"), label })
            .await
            .expect("the fixture works");
        store
            .set_token_hidden(id, TokenId::UsdtErc20.into(), true)
            .await
            .expect("the fixture works");
    }
    store.delete_wallet(deleted.id).await.expect("the fixture works");
    store
        .set_endpoint_enabled(ETHEREUM, "https://a.test".to_owned(), false)
        .await
        .expect("the fixture works");
    store
        .set_endpoint_pinned(ETHEREUM, "https://b.test".to_owned(), true)
        .await
        .expect("the fixture works");
    let pin = SpkiPin { sha256: [5; 32] };
    let host = "node.example".to_owned();
    store
        .put_pin(PinRow { chain: ChainId::Bitcoin, host, port: Some(50_002), pin })
        .await
        .expect("the fixture works");

    let kept = Irreplaceable::of(store).await;
    let counts = (kept.wallets.len(), kept.addresses.len(), kept.reservations.len());
    assert_eq!(counts, (2, 6, 6), "the fixture holds a row of every kind");
    (harness.close().await, kept)
}

fn page_size(connection: &Connection) -> u32 {
    connection.query_row("PRAGMA page_size", [], |row| row.get(0)).expect("the fixture works")
}

fn root_page(connection: &Connection, name: &str) -> u32 {
    let sql = "SELECT rootpage FROM sqlite_master WHERE name = ?1";
    connection.query_row(sql, [name], |row| row.get(0)).expect("the fixture works")
}

fn overwrite_page(path: &Path, page: u32, page_size: u32) {
    let at = u64::from(page - 1) * u64::from(page_size);
    write_at(path, at, &vec![0xAA; usize::try_from(page_size).expect("the fixture works")]);
}

fn write_at(path: &Path, at: u64, bytes: &[u8]) {
    let mut file = fs::OpenOptions::new().write(true).open(path).expect("the fixture works");
    file.seek(SeekFrom::Start(at)).expect("the fixture works");
    file.write_all(bytes).expect("the fixture works");
    file.sync_all().expect("the fixture works");
}

/// The page a table or an index starts on, as it is now, for a disk that loses a later write of it.
struct SavedPage {
    at: u64,
    bytes: Vec<u8>,
}

impl SavedPage {
    fn of(path: &Path, name: &str) -> Self {
        let connection = Connection::open(path).expect("the fixture works");
        let size = page_size(&connection);
        let at = u64::from(root_page(&connection, name) - 1) * u64::from(size);
        let start = usize::try_from(at).expect("the fixture works");
        let end = start + usize::try_from(size).expect("the fixture works");
        drop(connection);
        Self { at, bytes: fs::read(path).expect("the fixture works")[start..end].to_vec() }
    }

    fn put_back(&self, path: &Path) {
        write_at(path, self.at, &self.bytes);
    }
}

fn damaged_files(directory: &Path) -> Vec<String> {
    let names = fs::read_dir(directory)
        .expect("the fixture works")
        .map(|entry| entry.expect("the fixture works").file_name());
    names
        .map(|name| name.into_string().expect("the fixture works"))
        .filter(|name| name.starts_with("jelly.damaged."))
        .collect()
}

#[tokio::test]
async fn bug_a_stale_index_is_built_again_in_place() {
    let (closed, kept) = populated().await;
    {
        let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
        // Without the index in the schema, SQLite leaves it out when the row comes.
        connection.pragma_update(None, "writable_schema", true).unwrap();
        connection
            .execute_batch(
                "CREATE TEMP TABLE saved AS SELECT * FROM sqlite_master \
                   WHERE name = 'idx_txs_chain_txid'; \
                 DELETE FROM sqlite_master WHERE name = 'idx_txs_chain_txid'; \
                 PRAGMA writable_schema = RESET; \
                 INSERT INTO txs (address_id, asset, txid, direction, outcome, detection, amount, \
                     wallet_id, chain, created_at) \
                   SELECT address_id, asset, 'added', direction, outcome, detection, amount, \
                     wallet_id, chain, created_at FROM txs WHERE id = 1; \
                 PRAGMA writable_schema = ON; \
                 INSERT INTO sqlite_master SELECT * FROM saved;",
            )
            .unwrap();
    }
    {
        let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
        let sql = "PRAGMA quick_check";
        let found: String = connection.query_row(sql, [], |row| row.get(0)).unwrap();
        assert_eq!(found, "wrong # of entries in index idx_txs_chain_txid");
    }

    let reopened = closed.open().await;
    assert_eq!(reopened.recovered, Recovered::No, "nothing in the tables is damaged");
    assert!(damaged_files(&reopened.directory).is_empty());
    assert_eq!(Irreplaceable::of(&reopened.store).await, kept);
    let filter = TxFilter::new(kept.wallets[0].0.id);
    assert!(!reopened.store.list_txs(filter).await.unwrap().rows.is_empty());
}

#[tokio::test]
async fn bug_damage_outside_the_wallet_tables_costs_only_history() {
    type Damage = fn(&Path);
    let damages: [(&str, Damage); 3] = [
        ("a value its check refuses", |path| {
            let connection = Connection::open(path).unwrap();
            connection.pragma_update(None, "ignore_check_constraints", true).unwrap();
            connection.execute("UPDATE txs SET outcome = 'sucess' WHERE id = 1", []).unwrap();
        }),
        ("the root page of txs", |path| {
            let connection = Connection::open(path).unwrap();
            let (page, size) = (root_page(&connection, "txs"), page_size(&connection));
            drop(connection);
            overwrite_page(path, page, size);
        }),
        ("the root page of an index", |path| {
            let connection = Connection::open(path).unwrap();
            let size = page_size(&connection);
            let page = root_page(&connection, "idx_txs_wallet_time");
            drop(connection);
            overwrite_page(path, page, size);
        }),
    ];
    for (name, damage) in damages {
        let (closed, kept) = populated().await;
        damage(&common::db_path(&closed.directory));
        let reopened = closed.open().await;
        let Recovered::Rebuilt { ref moved_to, ref lost } = reopened.recovered else {
            panic!("{name}: the damaged file was opened as if it were healthy");
        };
        assert!(lost.is_empty(), "{name}: {lost:?}");
        assert!(moved_to.is_file(), "{name}");
        assert_eq!(Irreplaceable::of(&reopened.store).await, kept, "{name}");

        let wallet_id = kept.wallets[0].0.id;
        let states = reopened.store.list_chain_states(wallet_id).await.unwrap();
        assert!(states.iter().all(ChainStateRow::has_lost_history), "{name}: {states:?}");
        let scopes = kept.addresses.iter().map(|row| CursorScope::Address(row.id)).collect();
        let scans = reopened.store.load_scans(scopes, vec![ScanStream::EvmLogScan]).await.unwrap();
        assert!(scans.is_empty(), "{name}: a cursor outlived the rows it had read");
        let added = common::address(&reopened.store, wallet_id, ChainId::Tron, "TNew").await;
        assert!(kept.addresses.iter().all(|row| row.id != added.id), "{name}");
    }
}

#[tokio::test]
async fn bug_a_file_cut_at_any_length_is_reported_and_never_silently_empty() {
    let (closed, kept) = populated().await;
    let whole = fs::read(common::db_path(&closed.directory)).unwrap();
    let cuts = [0, 1, 99, 100, 512, 4_095, 4_096, 4_097, whole.len() / 2, whole.len() - 1];
    for length in cuts {
        let scratch = tempfile::tempdir().unwrap();
        fs::write(common::db_path(scratch.path()), &whole[..length]).unwrap();
        let (store, recovered) = common::open_in(scratch.path(), &closed.clock).await.unwrap();
        if recovered == Recovered::No {
            assert_eq!(Irreplaceable::of(&store).await, kept, "cut to {length} bytes");
            continue;
        }
        let damaged = damaged_files(scratch.path());
        assert_eq!(damaged.len(), 1, "cut to {length} bytes: {damaged:?}");
        assert_eq!(fs::read(scratch.path().join(&damaged[0])).unwrap(), whole[..length]);
    }
}

/// Stops a rebuild where a crash can: once the database is moved, once its write-ahead log is, and
/// once the replacement exists without its rows.
#[tokio::test]
async fn bug_a_rebuild_a_crash_cut_short_copies_the_rows_at_the_next_open() {
    const MOVED_AT_UNIX_SECS: u64 = 1_700_000_000;
    for step in ["the database is moved", "the log is moved", "the replacement is empty"] {
        let (closed, kept) = populated().await;
        let path = common::db_path(&closed.directory);
        let log = closed.directory.join("jelly.sqlite-wal");
        // Kept open, so the last write stays in the log.
        let connection = Connection::open(&path).unwrap();
        let page = root_page(&connection, "txs");
        let size = page_size(&connection);
        connection.execute("UPDATE wallets SET name = 'renamed'", []).unwrap();
        let (main, logged) = (fs::read(&path).unwrap(), fs::read(&log).unwrap());
        drop(connection);
        for entry in fs::read_dir(&closed.directory).unwrap() {
            fs::remove_file(entry.unwrap().path()).unwrap();
        }

        fs::write(closed.directory.join("jelly.rebuilding"), b"").unwrap();
        let moved = closed.directory.join(format!("jelly.damaged.{MOVED_AT_UNIX_SECS}.sqlite"));
        fs::write(&moved, &main).unwrap();
        overwrite_page(&moved, page, size);
        let moved_log = common::with_suffix(&moved, "-wal");
        fs::write(if step == "the database is moved" { &log } else { &moved_log }, &logged)
            .unwrap();
        if step == "the database is moved" {
            let written = UNIX_EPOCH + Duration::from_secs(MOVED_AT_UNIX_SECS);
            fs::File::options().write(true).open(&log).unwrap().set_modified(written).unwrap();
        }
        if step == "the replacement is empty" {
            fs::write(&path, b"").unwrap();
        }

        let reopened = closed.open().await;
        let Recovered::Rebuilt { ref moved_to, ref lost } = reopened.recovered else {
            panic!("{step}: the rebuild was never reported");
        };
        assert_eq!(moved_to, &moved, "{step}");
        assert!(lost.is_empty(), "{step}: {lost:?}");
        assert_eq!(fs::read(&moved_log).unwrap(), logged, "{step}: the damaged copy was changed");
        let found = Irreplaceable::of(&reopened.store).await;
        assert_eq!(found.addresses, kept.addresses, "{step}");
        assert!(
            found.wallets.iter().all(|(wallet, ..)| wallet.name == "renamed"),
            "{step}: the last write was only in the log"
        );
        assert_eq!(reopened.close().await.open().await.recovered, Recovered::No, "{step}");
    }
}

#[tokio::test]
async fn the_log_of_a_later_database_is_never_filed_with_an_earlier_one() {
    let closed = common::harness().await.close().await;
    let moved = closed.directory.join("jelly.damaged.1700000000.sqlite");
    fs::rename(common::db_path(&closed.directory), &moved).unwrap();
    fs::write(closed.directory.join("jelly.sqlite-wal"), b"written since").unwrap();
    closed.open().await;
    assert!(!common::with_suffix(&moved, "-wal").exists());
}

#[tokio::test]
async fn a_second_rebuild_never_replaces_the_file_an_earlier_one_moved_aside() {
    let harness = common::harness().await;
    let mut closed = harness.close().await;
    for contents in [b"first".as_slice(), b"second"] {
        fs::write(common::db_path(&closed.directory), contents).unwrap();
        closed = closed.open().await.close().await;
    }
    let mut kept: Vec<Vec<u8>> = damaged_files(&closed.directory)
        .into_iter()
        .map(|name| fs::read(closed.directory.join(name)).unwrap())
        .collect();
    kept.sort();
    assert_eq!(kept, [b"first".to_vec(), b"second".to_vec()], "the clock hasn't moved");
}

#[tokio::test]
async fn a_damaged_address_takes_no_other_row_with_it() {
    let (closed, kept) = populated().await;
    let garbled = kept.addresses[2].id;
    {
        let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
        connection.pragma_update(None, "ignore_check_constraints", true).unwrap();
        let sql = "UPDATE addresses SET chain = 'bitcorn' WHERE id = ?1";
        connection.execute(sql, [garbled]).unwrap();
        connection.execute("UPDATE txs SET outcome = 'sucess' WHERE id = 1", []).unwrap();
    }
    let reopened = closed.open().await;
    let Recovered::Rebuilt { ref lost, .. } = reopened.recovered else {
        panic!("the damaged file was opened as if it were healthy");
    };
    assert_eq!(lost.iter().copied().collect::<Vec<_>>(), [DatabasePart::Addresses]);
    let found = Irreplaceable::of(&reopened.store).await;
    let rest: Vec<AddressRow> =
        kept.addresses.into_iter().filter(|row| row.id != garbled).collect();
    assert_eq!(found.addresses, rest);
    assert_eq!(found.wallets, kept.wallets);
}

#[tokio::test]
async fn a_file_of_the_first_release_is_salvaged_too() {
    let (closed, kept) = populated().await;
    {
        let connection = Connection::open(common::db_path(&closed.directory)).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE contacts_v1 (id INTEGER PRIMARY KEY AUTOINCREMENT, \
                   wallet_id INTEGER, chain TEXT, address TEXT, name TEXT, note TEXT); \
                 INSERT INTO contacts_v1 \
                   SELECT id, wallet_id, chain, address, name, note FROM contacts; \
                 DROP TABLE custom_tokens; DROP TABLE hidden_assets; \
                 ALTER TABLE wallet_chain_state DROP COLUMN is_history_complete; \
                 DROP TABLE tx_notes; ALTER TABLE wallets DROP COLUMN is_backed_up; \
                 ALTER TABLE addresses DROP COLUMN has_unchecked_scripts; \
                 DROP TABLE contacts; \
                 ALTER TABLE contacts_v1 RENAME TO contacts; \
                 DROP TABLE tls_pins; \
                 CREATE TABLE tls_pins (chain TEXT, host TEXT, spki_sha256 BLOB, first_seen INTEGER); \
                 PRAGMA user_version = 1; \
                 PRAGMA ignore_check_constraints = ON; \
                 UPDATE txs SET outcome = 'sucess' WHERE id = 1;",
            )
            .unwrap();
    }
    let reopened = closed.open().await;
    let Recovered::Rebuilt { ref lost, .. } = reopened.recovered else {
        panic!("the damaged file was opened as if it were healthy");
    };
    assert!(lost.is_empty(), "{lost:?}");
    let found = Irreplaceable::of(&reopened.store).await;
    let mut expected = Irreplaceable {
        notes: Vec::new(),
        tokens: Vec::new(),
        hidden: Vec::new(),
        pins: Vec::new(),
        ..kept
    };
    for (wallet, ..) in &mut expected.wallets {
        wallet.is_backed_up = true;
    }
    for row in &mut expected.addresses {
        row.has_unchecked_scripts = false;
    }
    for contact in &mut expected.contacts {
        contact.reference.clear();
    }
    assert_eq!(found, expected);
}

/// The disk loses a write of the table and keeps the one of its index.
#[tokio::test]
async fn bug_a_row_that_only_its_index_still_names_is_reported() {
    for (table, part) in [
        ("addresses", DatabasePart::Addresses),
        ("contacts", DatabasePart::Contacts),
        ("custom_tokens", DatabasePart::Tokens),
    ] {
        let harness = common::harness().await;
        let id = common::wallet(&harness.store, "savings").await.id;
        let add = async |store: &Store, name: &str, contract: &str| {
            common::address(store, id, ChainId::Bitcoin, name).await;
            let contact = NewContact {
                wallet_id: id,
                chain: ChainId::Bitcoin,
                address: name.to_owned(),
                reference: String::new(),
                name: name.to_owned(),
                note: None,
            };
            store.insert_contact(contact).await.unwrap();
            let token = CustomToken::new(ChainId::Ethereum, contract, 18).unwrap();
            let label = TokenLabel { name: name.to_owned(), symbol: name.to_owned(), logo: None };
            store.insert_token(id, TokenRow { token, label }).await.unwrap();
        };
        add(&harness.store, "first", "0x4d224452801ACEd8B2F0aebE155379bb5D594381").await;
        let closed = harness.close().await;
        let path = common::db_path(&closed.directory);
        let before = SavedPage::of(&path, table);
        let harness = closed.open().await;
        add(&harness.store, "second", "0x0D8775F648430679A709E98d2b0Cb6250d2887EF").await;
        let closed = harness.close().await;
        before.put_back(&path);

        let reopened = closed.open().await;
        let Recovered::Rebuilt { ref lost, .. } = reopened.recovered else {
            panic!("a row of {table} is gone and nobody is told");
        };
        assert_eq!(lost.iter().copied().collect::<Vec<_>>(), [part]);
        let kept = Irreplaceable::of(&reopened.store).await;
        let counts = (kept.addresses.len(), kept.contacts.len(), kept.tokens.len());
        let expected = |of: DatabasePart| if of == part { 1 } else { 2 };
        let (addresses, contacts) =
            (expected(DatabasePart::Addresses), expected(DatabasePart::Contacts));
        assert_eq!((counts.0, counts.1), (addresses, contacts), "{table}");
        assert!(counts.2 == 2 || part == DatabasePart::Tokens, "{table}");
    }
}

/// The disk lost a write of the unique index, and a pass then stored the same transaction again.
#[tokio::test]
async fn bug_a_stale_unique_index_never_keeps_the_wallet_shut() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "savings").await;
    let address = common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qfirst").await;
    let seen = |txid: &str| SyncBatch {
        txs: vec![common::record(address.id, txid, Some(1_700_000_000))],
        ..SyncBatch::default()
    };
    harness.store.apply_sync_batch(seen("first")).await.unwrap();
    let closed = harness.close().await;
    let path = common::db_path(&closed.directory);
    let before = SavedPage::of(&path, "sqlite_autoindex_txs_1");
    let harness = closed.open().await;
    harness.store.apply_sync_batch(seen("second")).await.unwrap();
    let closed = harness.close().await;
    before.put_back(&path);
    {
        // What the store runs when its lookup through that index finds nothing.
        let connection = Connection::open(&path).unwrap();
        let columns = "address_id, asset, txid, direction, outcome, detection, amount, height, \
                       timestamp, wallet_id, chain, created_at";
        let sql =
            format!("INSERT INTO txs ({columns}) SELECT {columns} FROM txs WHERE txid = 'second'");
        connection.execute(&sql, []).unwrap();
    }

    let reopened = closed.open().await;
    let Recovered::Rebuilt { ref lost, .. } = reopened.recovered else {
        panic!("a database that holds one payment twice was taken as it is");
    };
    assert!(lost.is_empty(), "{lost:?}");
    let rows = reopened.store.list_addresses(wallet.id, None).await.unwrap();
    assert_eq!(rows, [address]);
    assert_eq!(reopened.close().await.open().await.recovered, Recovered::No);
}

/// Months after a rebuild, the disk cuts the database to nothing.
#[tokio::test]
async fn bug_an_emptied_database_never_passes_for_an_earlier_rebuild() {
    let harness = common::harness().await;
    let wallet = common::wallet(&harness.store, "savings").await;
    common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qold").await;
    let closed = harness.close().await;
    let path = common::db_path(&closed.directory);
    fs::copy(&path, closed.directory.join("jelly.damaged.1700000000.sqlite")).unwrap();
    let harness = closed.open().await;
    common::address(&harness.store, wallet.id, ChainId::Bitcoin, "bc1qnew").await;
    let closed = harness.close().await;
    fs::write(&path, b"").unwrap();

    let reopened = closed.open().await;
    let rows = reopened.store.list_addresses(wallet.id, None).await.unwrap();
    let addresses: Vec<&str> = rows.iter().map(|row| row.address.as_str()).collect();
    assert_eq!(addresses, ["bc1qold"], "the earlier file is better than nothing");
    let Recovered::Rebuilt { ref lost, .. } = reopened.recovered else {
        panic!("an address is gone and nobody is told");
    };
    assert_eq!(lost.iter().copied().collect::<Vec<_>>(), DatabasePart::ALL);
    assert_eq!(reopened.close().await.open().await.recovered, Recovered::No);
}
