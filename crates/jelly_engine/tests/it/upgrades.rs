use std::fs;
use std::path::Path;
use std::sync::Arc;

use jelly_core::{AssetId, ChainId, Token, TokenId};
use jelly_engine::{TxQuery, test_util};
use jelly_vault::test_util::MemoryKeyStore;

use crate::common::{PASSWORD, harness_in, secret};

/// The data directory that 0.5.0 left, with the master key from its keychain beside it.
#[tokio::test]
async fn a_wallet_of_the_last_release_opens_with_all_it_held() {
    let stored = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stored/0.5.0");
    let scratch = tempfile::tempdir().unwrap();
    fs::create_dir(scratch.path().join("vaults")).unwrap();
    for file in ["jelly.sqlite", "settings.json", "vaults/wallet-1.vault"] {
        fs::copy(stored.join(file), scratch.path().join(file)).unwrap();
    }
    let key = hex::decode(fs::read_to_string(stored.join("master-key")).unwrap()).unwrap();
    let keystore = Arc::new(MemoryKeyStore::with_key("1", key.try_into().unwrap()));
    let harness = harness_in(test_util::config(), scratch, keystore).await;
    let engine = &harness.engine;
    engine.unlock_wallet(1, secret(PASSWORD), None).await.unwrap();

    let phrase = engine.export_seed_phrase(secret(PASSWORD)).await.unwrap();
    assert_eq!(*phrase, format!("{}about", "abandon ".repeat(11)));
    assert_eq!(engine.list_wallets().await.unwrap()[0].name, "Savings");
    let addresses = engine.list_addresses(None).await.unwrap();
    assert_eq!(addresses.len(), 18, "one per chain and an imported one");
    assert_eq!(addresses[0].label.as_deref(), Some("My bitcoin"));
    assert_eq!(engine.list_contacts().await.unwrap()[0].name, "Alice");

    // Its user added WBTC by hand, which this version lists.
    let wbtc = Token::from(TokenId::WbtcArbitrum);
    assert!(engine.list_tokens().await.unwrap().custom.is_empty());
    assert!(engine.app_settings().await.shown_tokens.contains(&wbtc));
    let assets = [
        AssetId::Native(ChainId::Ethereum),
        AssetId::Token(TokenId::UsdtErc20.into()),
        AssetId::Token(wbtc),
    ];
    let balances = engine.list_balances().await.unwrap();
    let rows = engine.list_txs(TxQuery::default()).await.unwrap().rows;
    assert_eq!((balances.len(), rows.len()), (3, 3));
    for asset in assets {
        assert!(balances.iter().any(|row| row.asset == asset), "{asset:?}");
        assert!(rows.iter().any(|row| row.asset == asset), "{asset:?}");
    }
}
