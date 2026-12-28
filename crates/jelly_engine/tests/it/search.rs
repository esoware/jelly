use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::ScriptKind::{P2pkh, P2shP2wpkh, P2wpkh};
use jelly_core::{ChainId, CoreError, DerivationPath, KeySource, ScriptKind, WalletColor};
use jelly_engine::{PassphraseInput, SearchEnding, SearchOutcome, SearchProgress};
use jelly_keypair::test_util::TEST_PHRASE;
use parking_lot::Mutex;
use tokio::time::timeout;

use crate::common::{Harness, PASSWORD, harness, secret};

/// Every format in Electrum's `bip39_wallet_formats.json`, at a receive and a change address, as its
/// `pubkey_to_address` names them for the test phrase.
const ELECTRUM: [(ScriptKind, &str, &str); 36] = [
    (P2pkh, "m/44'/0'/0'/0/0", "1LqBGSKuX5yYUonjxT5qGfpUsXKYYWeabA"),
    (P2pkh, "m/44'/0'/0'/1/3", "1DzVLMA4HzjXPAr6aZoaacDPHXXntsZ2zL"),
    (P2shP2wpkh, "m/49'/0'/0'/0/0", "37VucYSaXLCAsxYyAPfbSi9eh4iEcbShgf"),
    (P2shP2wpkh, "m/49'/0'/0'/1/3", "3NUH31YRjTtc7LVJwiouhqpYt26Nn6sM9z"),
    (P2wpkh, "m/84'/0'/0'/0/0", "bc1qcr8te4kr609gcawutmrza0j4xv80jy8z306fyu"),
    (P2wpkh, "m/84'/0'/0'/1/3", "bc1qv6vaedpeke2lxr3q0wek8dd7nzhut9w0eqkz9z"),
    (P2pkh, "m/0'/0/0", "17871ErDqdevLTLWBH6WzjUc1EKGDQzCMA"),
    (P2pkh, "m/0'/1/3", "1CRxC9g7YUKUmCJncgXhhMUqYZ632THWsh"),
    (P2shP2wpkh, "m/0'/0/0", "3QEXuKi2xSXkzqXfc3owiQ17sKBk6ZYzTK"),
    (P2shP2wpkh, "m/0'/1/3", "3PiXjer4u9UtZhVDgZbfiBAfdorzeMB1yy"),
    (P2wpkh, "m/0'/0/0", "bc1qgv52mt89gpev6p56huggl970sppqkgftxakv7f"),
    (P2wpkh, "m/0'/1/3", "bc1q04shqkfjep5sypw4wt66z9spvv35j48c0cc0zr"),
    (P2pkh, "m/84'/0'/0'/0/0", "1JaUQDVNRdhfNsVncGkXedaPSM5Gc54Hso"),
    (P2pkh, "m/84'/0'/0'/1/3", "1AMWF6V88ck5qo3NxNpzrLTkYaizX6qEec"),
    (P2shP2wpkh, "m/84'/0'/0'/0/0", "3GtVZYzsKF6Feikdjd4bDyPdAiyeHANY9b"),
    (P2shP2wpkh, "m/84'/0'/0'/1/3", "3BRiSGm88CapLGdQD2j4zqgt3SuhAUbz6W"),
    (P2pkh, "m/49'/0'/0'/0/0", "1PkaFBUcyAccDp2Xo2K8MqduVMgMB792r2"),
    (P2pkh, "m/49'/0'/0'/1/3", "1Gg1aTjJpH9LruDSg4GWMub6xCj1E9sfir"),
    (P2wpkh, "m/49'/0'/0'/0/0", "bc1qlxgx0xk2lcjuyas4xua5p0ezg3kjfl6yd3h8y6"),
    (P2wpkh, "m/49'/0'/0'/1/3", "bc1q404fwswtscp9u343tse2h5vru22k5s07fyujlz"),
    (P2wpkh, "m/44'/0'/0'/0/0", "bc1qmxrw6qdh5g3ztfcwm0et5l8mvws4eva24kmp8m"),
    (P2wpkh, "m/44'/0'/0'/1/3", "bc1q36qdau7ygj97e2t5xrk2dws5zqzhcs55l59rj5"),
    (P2shP2wpkh, "m/44'/0'/0'/0/0", "3HkzTaFbEMWeJPLyNCNhPyGfZsVLDwdD3G"),
    (P2shP2wpkh, "m/44'/0'/0'/1/3", "38gZUfNYgrLcVqGd3MtnzgWFNFg8N1u1wN"),
    (P2wpkh, "m/84'/0'/2147483644'/0/0", "bc1qa8kjzeavzgekavp75apf53dfels3r6x2xrxp46"),
    (P2wpkh, "m/84'/0'/2147483644'/1/3", "bc1q4r9hntffam4ug0dpqq9vcnwsm58t3pdty72m9t"),
    (P2wpkh, "m/84'/0'/2147483645'/0/0", "bc1qtjm7yhv39hd6h8nvgjjmc2k96pumvvpqd05d4c"),
    (P2wpkh, "m/84'/0'/2147483645'/1/3", "bc1q22yc4pjtucsa2sxu9559slax669rhz58t3vvv6"),
    (P2wpkh, "m/84'/0'/2147483646'/0/0", "bc1qdvltdykkpjvu0cehnn3xeejgk2t4e9t6272q0y"),
    (P2wpkh, "m/84'/0'/2147483646'/1/3", "bc1qcwths84z9ghakxnkn9pwzelv9cwhke4sp2hsdj"),
    (P2pkh, "m/44'/0'/2147483647'/0/0", "1JHkjTAJbmhDojCJzGKBf95ANmyq7bo1oA"),
    (P2pkh, "m/44'/0'/2147483647'/1/3", "12BdAKmEv8bKMWebkz6uzTcskmmWd1cpw9"),
    (P2shP2wpkh, "m/49'/0'/2147483647'/0/0", "3EKded854G9artmRJwvfrLeaQLbjgu9f1k"),
    (P2shP2wpkh, "m/49'/0'/2147483647'/1/3", "34S3v5D2Lapsns3pA9saU4SrZbdoLrxVqv"),
    (P2wpkh, "m/84'/0'/2147483647'/0/0", "bc1qhpwnmdc4uvkckx47q73suqw7mye6nsv8gp35qs"),
    (P2wpkh, "m/84'/0'/2147483647'/1/3", "bc1qqen2vn0pwxfwqjfgpwrqn968920sg3pt5x6w7v"),
];

async fn restored() -> Harness {
    let harness = harness().await;
    harness.builder.install(&ChainId::ALL);
    let (password, phrase) = (secret(PASSWORD), secret(TEST_PHRASE));
    let color = WalletColor::default();
    let passphrase = PassphraseInput::None;
    harness
        .engine
        .import_seed_wallet("restored", color, password, phrase, passphrase, None)
        .await
        .expect("the wallet imports");
    harness
}

const fn search_ended(added: u32, ending: SearchEnding) -> SearchOutcome {
    SearchOutcome { added, ending }
}

async fn search(harness: &Harness, chain: ChainId) -> Result<SearchOutcome, CoreError> {
    harness.engine.find_used_addresses(chain, |_| {}).await
}

/// The path, type, and address of each row, by path.
async fn listed(harness: &Harness, chain: ChainId) -> Vec<(String, Option<ScriptKind>, String)> {
    let rows = harness.engine.list_addresses(Some(chain)).await.expect("the wallet is open");
    let mut listed: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let KeySource::Derived { path } = row.source else { panic!("a derived address") };
            (path.as_str().to_owned(), row.script_kind, row.address)
        })
        .collect();
    listed.sort();
    listed
}

impl Harness {
    fn used(&self, chain: ChainId, addresses: &[&str]) {
        let addresses = addresses.iter().map(|address| (*address).to_owned()).collect();
        *self.builder.state(chain).used_addresses.lock() = addresses;
    }

    /// What the wallet would list at `path`, which it doesn't afterwards.
    async fn address_at(&self, chain: ChainId, path: &str, script: Option<ScriptKind>) -> String {
        let path = DerivationPath::new(path);
        let added = self.engine.add_address_at(chain, &path, script, None).await;
        let added = added.expect("the path derives");
        self.engine.delete_address(added.id).await.expect("a derived address can go");
        added.address
    }
}

#[tokio::test]
async fn every_wallet_format_electrum_knows_is_reachable() {
    let harness = restored().await;
    for (script, path, address) in ELECTRUM {
        let derived = harness.address_at(ChainId::Bitcoin, path, Some(script)).await;
        assert_eq!(derived, address, "{script:?} at {path}");
    }
}

#[tokio::test]
async fn a_search_finds_a_used_change_address() {
    let harness = restored().await;
    let (script, path, address) = ELECTRUM[5];
    assert_eq!((script, path), (P2wpkh, "m/84'/0'/0'/1/3"));
    harness.used(ChainId::Bitcoin, &[address]);
    let outcome = search(&harness, ChainId::Bitcoin).await.unwrap();
    assert_eq!(outcome, search_ended(1, SearchEnding::Finished));
    let expected = (path.to_owned(), Some(script), address.to_owned());
    assert_eq!(listed(&harness, ChainId::Bitcoin).await, [expected]);
}

#[tokio::test]
async fn a_search_finds_what_each_format_electrum_knows_holds() {
    let harness = restored().await;
    let used: Vec<&str> = ELECTRUM.iter().map(|(_, _, address)| *address).collect();
    harness.used(ChainId::Bitcoin, &used);
    let outcome = search(&harness, ChainId::Bitcoin).await.unwrap();
    assert_eq!(outcome, search_ended(36, SearchEnding::Finished));
    let found = listed(&harness, ChainId::Bitcoin).await;
    let mut expected: Vec<_> = ELECTRUM
        .iter()
        .map(|&(script, path, address)| (path.to_owned(), Some(script), address.to_owned()))
        .collect();
    expected.sort();
    assert_eq!(found, expected);
}

/// Trust Wallet's path. The first address is the one the wallet itself would add.
#[tokio::test]
async fn a_search_finds_another_wallets_path_beside_the_default_one() {
    let harness = restored().await;
    let own = harness.engine.add_address(ChainId::Solana, None, None).await.unwrap();
    assert_eq!(own.address, "HAgk14JpMQLgt6rVgv7cBQFJWFto5Dqxi472uT3DKpqk");
    let theirs = "GjJyeC1r2RgkuoCWMyPYkCWSGSGLcz266EaAkLA27AhL";
    harness.used(ChainId::Solana, &[theirs]);
    let outcome = search(&harness, ChainId::Solana).await.unwrap();
    assert_eq!(outcome, search_ended(1, SearchEnding::Finished));
    let expected = [("m/44'/501'/0'", theirs), ("m/44'/501'/0'/0'", own.address.as_str())];
    let expected = expected.map(|(path, address)| (path.to_owned(), None, address.to_owned()));
    assert_eq!(listed(&harness, ChainId::Solana).await, expected);
}

#[tokio::test]
async fn a_search_goes_on_for_twenty_unused_addresses_and_the_next_account() {
    let harness = restored().await;
    let paths = [
        ("m/44'/3'/0'/0/19", true),
        ("m/44'/3'/0'/0/39", true),
        ("m/44'/3'/0'/1/20", false),
        ("m/44'/3'/1'/1/0", true),
        ("m/44'/3'/3'/0/0", false),
    ];
    let mut used = Vec::new();
    for (path, _) in paths {
        used.push(harness.address_at(ChainId::Dogecoin, path, None).await);
    }
    harness.used(ChainId::Dogecoin, &used.iter().map(String::as_str).collect::<Vec<_>>());
    search(&harness, ChainId::Dogecoin).await.unwrap();
    let found = listed(&harness, ChainId::Dogecoin).await;
    let found: Vec<&str> = found.iter().map(|(path, ..)| path.as_str()).collect();
    let expected = paths.iter().filter(|(_, is_found)| *is_found).map(|(path, _)| *path);
    assert_eq!(found, expected.collect::<Vec<_>>());

    let searched = harness.builder.state(ChainId::Dogecoin).searched.lock().clone();
    assert!(searched.iter().all(|lookup| lookup.len() <= 20), "{searched:?}");
    assert_eq!(searched.concat().len(), 60 + 20 + 20 + 21 + 20 + 20, "no address twice");
}

#[tokio::test]
async fn an_address_the_wallet_lists_already_stays_as_it_is() {
    let harness = restored().await;
    let label = Some(String::from("savings"));
    let own = harness.engine.add_address(ChainId::Ethereum, None, label).await.unwrap();
    harness.used(ChainId::Ethereum, &[&own.address]);
    let outcome = search(&harness, ChainId::Ethereum).await.unwrap();
    assert_eq!(outcome, search_ended(0, SearchEnding::Finished));
    let rows = harness.engine.list_addresses(Some(ChainId::Ethereum)).await.unwrap();
    assert_eq!(rows, [own]);
}

#[tokio::test(start_paused = true)]
async fn a_search_goes_on_after_a_server_fails() {
    let harness = restored().await;
    let state = harness.builder.state(ChainId::Solana);
    harness.used(ChainId::Solana, &["GjJyeC1r2RgkuoCWMyPYkCWSGSGLcz266EaAkLA27AhL"]);
    state.unanswered_searches.store(2, Ordering::SeqCst);
    let outcome = search(&harness, ChainId::Solana).await.unwrap();
    assert_eq!(outcome, search_ended(1, SearchEnding::Finished));
}

#[tokio::test(start_paused = true)]
async fn a_search_no_server_answers_keeps_what_it_found() {
    let harness = restored().await;
    let state = harness.builder.state(ChainId::Solana);
    state.unanswered_searches.store(u64::MAX, Ordering::SeqCst);
    let refused = search(&harness, ChainId::Solana).await;
    assert!(matches!(refused, Err(CoreError::Chain(_))), "nothing was checked: {refused:?}");
    assert_eq!(state.searched.lock().len(), 3);

    state.unanswered_searches.store(0, Ordering::SeqCst);
    let own = "HAgk14JpMQLgt6rVgv7cBQFJWFto5Dqxi472uT3DKpqk";
    harness.used(ChainId::Solana, &[own]);
    let losing = |progress: SearchProgress| {
        if progress.checked == 20 {
            state.unanswered_searches.store(u64::MAX, Ordering::SeqCst);
        }
    };
    let outcome = harness.engine.find_used_addresses(ChainId::Solana, losing).await.unwrap();
    assert_eq!(outcome, search_ended(1, SearchEnding::Incomplete));
    assert_eq!(listed(&harness, ChainId::Solana).await[0].2, own);
}

#[tokio::test]
async fn a_search_can_be_stopped_and_keeps_what_it_found() {
    let harness = restored().await;
    let state = harness.builder.state(ChainId::Bitcoin);
    harness.used(ChainId::Bitcoin, &[ELECTRUM[4].2]);
    state.should_hang_search.store(true, Ordering::SeqCst);
    let stopping = async {
        state.read_started.notified().await;
        while listed(&harness, ChainId::Bitcoin).await.is_empty() {
            tokio::task::yield_now().await;
        }
        harness.engine.stop_address_search(ChainId::Solana).await.unwrap();
        harness.engine.stop_address_search(ChainId::Bitcoin).await.unwrap();
    };
    let (outcome, ()) = tokio::join!(search(&harness, ChainId::Bitcoin), stopping);
    assert_eq!(outcome.unwrap(), search_ended(1, SearchEnding::Stopped));
    assert_eq!(listed(&harness, ChainId::Bitcoin).await.len(), 1);
}

#[tokio::test]
async fn a_second_search_of_a_chain_ends_the_first() {
    let harness = restored().await;
    let state = harness.builder.state(ChainId::Bitcoin);
    state.should_hang_search.store(true, Ordering::SeqCst);
    let second = async {
        state.read_started.notified().await;
        state.should_hang_search.store(false, Ordering::SeqCst);
        search(&harness, ChainId::Bitcoin).await
    };
    let (first, second) = tokio::join!(search(&harness, ChainId::Bitcoin), second);
    assert_eq!(first.unwrap(), search_ended(0, SearchEnding::Stopped));
    assert_eq!(second.unwrap(), search_ended(0, SearchEnding::Finished));
}

#[tokio::test]
async fn a_lock_ends_a_search() {
    let harness = restored().await;
    let state = harness.builder.state(ChainId::Bitcoin);
    state.should_hang_search.store(true, Ordering::SeqCst);
    let locking = async {
        state.read_started.notified().await;
        harness.engine.lock_wallet().await;
    };
    let both = async { tokio::join!(search(&harness, ChainId::Bitcoin), locking) };
    let (outcome, ()) = timeout(Duration::from_secs(20), both).await.expect("the search ends");
    assert!(matches!(outcome, Err(CoreError::Locked)), "{outcome:?}");
}

#[tokio::test]
async fn a_search_a_server_calls_every_address_used_in_ends() {
    let harness = restored().await;
    harness.builder.state(ChainId::Ethereum).are_all_used.store(true, Ordering::SeqCst);
    let outcome = search(&harness, ChainId::Ethereum).await.unwrap();
    assert_eq!(outcome, search_ended(1_000, SearchEnding::Incomplete));
}

#[tokio::test]
async fn a_search_says_how_far_it_is() {
    let harness = restored().await;
    harness
        .used(ChainId::Xrp, &[&harness.address_at(ChainId::Xrp, "m/44'/144'/0'/0/1", None).await]);
    let reports = Mutex::new(Vec::new());
    let note = |progress: SearchProgress| reports.lock().push(progress);
    harness.engine.find_used_addresses(ChainId::Xrp, note).await.unwrap();
    let reports = reports.into_inner();
    assert_eq!(reports.first(), Some(&SearchProgress { checked: 1, added: 1 }));
    assert_eq!(reports.last(), Some(&SearchProgress { checked: 22, added: 1 }));
}

#[tokio::test]
async fn monero_has_no_addresses_to_search_for() {
    let harness = restored().await;
    let refused = search(&harness, ChainId::Monero).await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
    assert!(harness.builder.state(ChainId::Monero).searched.lock().is_empty());
}
