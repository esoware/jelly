use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jelly_chains::AdapterFactory;
use jelly_core::{
    AdapterBuilder, Amount, AssetId, BalanceUpdate, ChainId, CoreError, EndpointOverride,
    FiatCurrency, KeySource, SecretText, SystemClock, Token, TokenId, TxDirection, TxId, TxRecord,
    WalletColor, WalletEvent, test_util::MemoryPinStore,
};
use jelly_engine::{
    EngineDeps, PassphraseInput, TxQuery, WalletEngine,
    test_util::{self, NullAdapterBuilder, config, event_sink},
};
use jelly_net::Network;
use jelly_vault::test_util::MemoryKeyStore;
use tempfile::TempDir;

use crate::common::{PASSWORD, secret};

/// The data directory each release left, and the master key of its wallet, which was in the
/// keychain.
const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");
const MASTER_KEY: &str = "master-key";
const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon \
                      abandon abandon about";
const IMPORTED_KEY: &str = "4646464646464646464646464646464646464646464646464646464646464646";
const CONTACT: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
const HELD: u128 = 1_250_000;

async fn start(
    directory: &Path,
    keystore: &Arc<MemoryKeyStore>,
    builder: Arc<dyn AdapterBuilder>,
) -> WalletEngine {
    let deps = EngineDeps {
        data_dir: directory.to_path_buf(),
        clock: Arc::new(SystemClock),
        keystore: Arc::<MemoryKeyStore>::clone(keystore),
        builder,
        table: jelly_chains::chains(),
    };
    WalletEngine::start(config(), deps)
        .await
        .map_err(|failure| failure.error)
        .expect("it starts")
        .engine
}

async fn receive(engine: &WalletEngine, address_id: i64, asset: AssetId, txid: &str) {
    let amount = Amount::from_base_units(HELD);
    let update = BalanceUpdate { address_id, asset, balance: amount };
    let direction = TxDirection::Incoming;
    let txid = TxId::new(asset.chain(), txid);
    let record = TxRecord::builder(asset, address_id, txid, direction, amount)
        .confirmed_at(20_000_000, Some(1_700_000_000), 20_000_100)
        .build();
    let events = event_sink(engine);
    events.emit(WalletEvent::BalanceChanged(update)).await;
    events.emit(WalletEvent::TxDetected(record)).await;
}

/// One wallet with an address on every chain, an imported key, and something in every list.
async fn populate(engine: &WalletEngine) -> Result<(), CoreError> {
    let phrase = SecretText::new(PHRASE.to_owned());
    let (color, passphrase) = (WalletColor::default(), PassphraseInput::None);
    engine.import_seed_wallet("Savings", color, secret(PASSWORD), phrase, passphrase, None).await?;
    for chain in ChainId::ALL {
        let label = Some(format!("My {chain}"));
        engine.add_address(chain, None, label).await?;
    }
    let key = SecretText::new(IMPORTED_KEY.to_owned());
    let label = Some(String::from("Imported"));
    engine.import_private_key(ChainId::Ethereum, key, None, None, label).await?;
    engine.add_contact(ChainId::Bitcoin, CONTACT, "Alice", Some("invoices")).await?;
    engine.set_auto_lock_minutes(45).await?;
    engine.set_fiat_currency(FiatCurrency::Chf).await?;
    engine.set_shown_asset(AssetId::Token(TokenId::UsdtErc20.into())).await?;
    let addresses = engine.list_addresses(Some(ChainId::Ethereum)).await?;
    let token = AssetId::Token(TokenId::UsdtErc20.into());
    receive(engine, addresses[0].id, AssetId::Native(ChainId::Ethereum), "0x01").await;
    receive(engine, addresses[0].id, token, "0x02").await;
    Ok(())
}

fn copy_files(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("the directory is made");
    for entry in fs::read_dir(from).expect("the directory reads") {
        let path = entry.expect("its entries read").path();
        let target = to.join(path.file_name().expect("a name"));
        if path.is_dir() {
            copy_files(&path, &target);
        } else {
            fs::copy(&path, &target).expect("the file is copied");
        }
    }
}

#[tokio::test]
#[ignore = "records what this version stores, once its number is raised"]
async fn regenerate_stored() {
    let directory = Path::new(STORED).join(env!("CARGO_PKG_VERSION"));
    if directory.exists() {
        return;
    }
    let (scratch, keystore) = (TempDir::new().unwrap(), Arc::default());
    let engine = start(scratch.path(), &keystore, Arc::new(NullAdapterBuilder)).await;
    populate(&engine).await.unwrap();
    engine.shutdown().await.unwrap();
    copy_files(scratch.path(), &directory);
    let key = keystore.key_bytes("1").expect("the wallet has a master key");
    fs::write(directory.join(MASTER_KEY), hex::encode(key)).unwrap();
}

/// Everything a wallet lists, in an order of its own.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    wallets: Vec<String>,
    addresses: Vec<(ChainId, String, Option<String>)>,
    contacts: Vec<(ChainId, String, String, Option<String>)>,
    balances: Vec<(i64, AssetId, Amount)>,
    txs: Vec<(String, AssetId, Amount, Option<u64>)>,
    shown_tokens: Vec<Token>,
    auto_lock_minutes: u32,
    fiat_currency: FiatCurrency,
    phrase: String,
    keys: Vec<String>,
}

async fn contents(engine: &WalletEngine) -> Result<Contents, CoreError> {
    let wallets = engine.list_wallets().await?;
    let rows = engine.list_addresses(None).await?;
    let mut keys = Vec::new();
    for row in &rows {
        if matches!(row.source, KeySource::Imported { .. }) {
            let key = engine.export_private_key(row.id, secret(PASSWORD)).await?;
            keys.push(key.to_string());
        }
    }
    let contacts = engine.list_contacts().await?.into_iter();
    let balances = engine.list_balances().await?.into_iter();
    let txs = engine.list_txs(TxQuery::default()).await?.rows.into_iter();
    let settings = engine.app_settings().await;
    let mut contents = Contents {
        wallets: wallets.into_iter().map(|wallet| wallet.name).collect(),
        addresses: rows.into_iter().map(|row| (row.chain, row.address, row.label)).collect(),
        contacts: contacts.map(|row| (row.chain, row.address, row.name, row.note)).collect(),
        balances: balances.map(|row| (row.address_id, row.asset, row.amount)).collect(),
        txs: txs.map(|row| (row.txid, row.asset, row.amount, row.height)).collect(),
        shown_tokens: settings.shown_tokens,
        auto_lock_minutes: settings.auto_lock_minutes,
        fiat_currency: settings.fiat_currency,
        phrase: engine.export_seed_phrase(secret(PASSWORD)).await?.to_string(),
        keys,
    };
    contents.addresses.sort_unstable();
    contents.balances.sort_unstable();
    contents.txs.sort_unstable();
    Ok(contents)
}

/// The directory `release` left, opened by this version.
async fn upgraded(release: &Path, builder: Arc<dyn AdapterBuilder>) -> (TempDir, WalletEngine) {
    let scratch = TempDir::new().expect("a scratch directory");
    copy_files(release, scratch.path());
    let key = fs::read_to_string(scratch.path().join(MASTER_KEY)).expect("a master key");
    let key = hex::decode(key).expect("it is hex").try_into().expect("a master key");
    let keystore = Arc::new(MemoryKeyStore::with_key("1", key));
    let engine = start(scratch.path(), &keystore, builder).await;
    engine.list_addresses(None).await.expect_err("the wallet is still locked");
    engine.unlock_wallet(1, secret(PASSWORD), None).await.expect("it opens");
    (scratch, engine)
}

fn releases() -> Vec<PathBuf> {
    let recorded = Path::new(STORED).join(env!("CARGO_PKG_VERSION"));
    assert!(recorded.exists(), "record what this version stores with `just stored`");
    let entries = fs::read_dir(STORED).expect("the directory reads");
    entries.map(|entry| entry.expect("its entries read").path()).collect()
}

#[tokio::test]
async fn every_release_is_upgraded_with_all_it_held() {
    let (scratch, keystore) = (TempDir::new().unwrap(), Arc::default());
    let engine = start(scratch.path(), &keystore, Arc::new(NullAdapterBuilder)).await;
    populate(&engine).await.unwrap();
    test_util::settled(&engine).await;
    let expected = contents(&engine).await.unwrap();
    let arbitrum = engine.list_addresses(Some(ChainId::Arbitrum)).await.unwrap()[0].id;
    engine.shutdown().await.unwrap();
    assert_eq!((expected.phrase.as_str(), expected.addresses.len()), (PHRASE, 18));

    for release in releases() {
        let (_scratch, engine) = upgraded(&release, Arc::new(NullAdapterBuilder)).await;
        let mut found = contents(&engine).await.unwrap();
        if release.ends_with("0.5.0") {
            // Its user added WBTC by hand, which this version lists.
            let wbtc = AssetId::Token(TokenId::WbtcArbitrum.into());
            let held = Amount::from_base_units(HELD);
            let balances = found.balances.extract_if(.., |(_, asset, _)| *asset == wbtc);
            assert_eq!(balances.collect::<Vec<_>>(), [(arbitrum, wbtc, held)]);
            let txs = found.txs.extract_if(.., |(_, asset, ..)| *asset == wbtc);
            assert_eq!(txs.map(|(txid, ..)| txid).collect::<Vec<_>>(), ["0x03"]);
            let shown = found.shown_tokens.extract_if(.., |token| AssetId::Token(*token) == wbtc);
            assert_eq!(shown.count(), 1);
        }
        assert_eq!(engine.list_tokens().await.unwrap().custom, [], "{}", release.display());
        assert_eq!(found, expected, "{}", release.display());
        engine.shutdown().await.unwrap();
    }
}

/// The app's own, whose only server for each chain is a port nothing listens on.
fn offline_factory() -> Arc<dyn AdapterBuilder> {
    let pins = Arc::new(MemoryPinStore::new());
    let table = jelly_chains::chains();
    let network = Network::start(Arc::new(SystemClock), pins, None, table.entries())
        .expect("the network starts");
    for chain in ChainId::ALL {
        let shipped = &network.registry().defaults(chain).expect("shipped servers").endpoints;
        let has_tls = shipped[0].url.starts_with("ssl://");
        let nobody = if has_tls { "ssl://127.0.0.1:9" } else { "http://127.0.0.1:9" };
        let disabled = shipped.iter().map(|entry| EndpointOverride {
            is_enabled: false,
            ..EndpointOverride::new(entry.url.clone())
        });
        let own = [EndpointOverride::new(nobody.to_owned())];
        let rows: Vec<_> = disabled.chain(own).map(|row| (chain, row)).collect();
        assert!(network.registry().load_overrides(rows).is_empty(), "{chain}");
    }
    let factory = AdapterFactory::new();
    factory.attach(network);
    Arc::new(factory)
}

#[tokio::test]
async fn every_chain_of_an_upgraded_wallet_has_its_adapter() {
    for release in releases() {
        let (_scratch, engine) = upgraded(&release, offline_factory()).await;
        for chain in ChainId::ALL {
            let adapter = test_util::adapter(&engine, chain);
            assert!(adapter.is_ok(), "{} {chain}: {adapter:?}", release.display());
        }
        engine.shutdown().await.unwrap();
    }
}
