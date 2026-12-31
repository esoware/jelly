use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

use jelly_core::{ChainId, PhraseLength, Transport, WalletColor, test_util::FakeClock};
use jelly_engine::{PassphraseInput, test_util};
use jelly_lib::{Services, ShellDeps};
use jelly_net::{Endpoint, EndpointOrigin, HealthClass, NetError};
use rusqlite::Connection;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::common::{PASSWORD, config, deps, secret};

const CHAIN: ChainId = ChainId::Bitcoin;
const TRANSPORT: Transport = Transport::ElectrumSsl;
/// Canonical, as the endpoint commands store it.
const MY_NODE_URL: &str = "ssl://node.example:50002";
const START_UNIX_MILLIS: u64 = 1_767_225_600_000;

fn deps_on(data_dir: &Path, clock: &Arc<FakeClock>) -> ShellDeps {
    ShellDeps { clock: Arc::<FakeClock>::clone(clock), ..deps(data_dir) }
}

fn manual_clock() -> Arc<FakeClock> {
    Arc::new(FakeClock::new(START_UNIX_MILLIS))
}

fn rotation(services: &Services, chain: ChainId, transport: Transport) -> Vec<String> {
    services
        .network()
        .registry()
        .enabled(chain, transport)
        .expect("the registry reads")
        .iter()
        .map(|endpoint| endpoint.url().to_owned())
        .collect()
}

#[tokio::test]
async fn a_reload_replaces_the_whole_rotation() {
    let directory = tempfile::tempdir().unwrap();
    let services = Services::start(config(), deps(directory.path())).await.unwrap();
    let engine = services.engine().unwrap();
    let shipped_urls = rotation(&services, CHAIN, TRANSPORT);
    let curated = shipped_urls.first().cloned().unwrap();

    engine.add_endpoint(CHAIN, MY_NODE_URL.to_owned()).await.unwrap();
    engine.set_endpoint_enabled(CHAIN, curated.clone(), false).await.unwrap();
    services.endpoints_changed(CHAIN).await.unwrap();

    let edited_urls = rotation(&services, CHAIN, TRANSPORT);
    assert!(edited_urls.iter().any(|url| url == MY_NODE_URL), "{edited_urls:?}");
    assert!(!edited_urls.contains(&curated), "{edited_urls:?}");

    engine.delete_endpoint(CHAIN, MY_NODE_URL.to_owned()).await.unwrap();
    engine.delete_endpoint(CHAIN, curated).await.unwrap();
    services.endpoints_changed(CHAIN).await.unwrap();
    assert_eq!(rotation(&services, CHAIN, TRANSPORT), shipped_urls);

    drop(engine);
    services.shutdown().await;
}

#[tokio::test]
async fn an_override_carries_its_whole_row_into_the_rotation() {
    let directory = tempfile::tempdir().unwrap();
    let services = Services::start(config(), deps(directory.path())).await.unwrap();
    let engine = services.engine().unwrap();
    engine.add_endpoint(CHAIN, MY_NODE_URL.to_owned()).await.unwrap();
    engine.set_endpoint_pinned(CHAIN, MY_NODE_URL.to_owned(), true).await.unwrap();
    services.endpoints_changed(CHAIN).await.unwrap();

    let configured = services.network().registry().configured(CHAIN).unwrap();
    let mine = configured
        .iter()
        .find(|status| status.endpoint.url() == MY_NODE_URL)
        .expect("the stored row did not reach the registry");
    assert_eq!(mine.endpoint.origin(), EndpointOrigin::Pinned);
    assert!(mine.is_enabled);
    assert_eq!(
        rotation(&services, CHAIN, TRANSPORT).first().map(String::as_str),
        Some(MY_NODE_URL)
    );

    drop(engine);
    services.shutdown().await;
}

#[tokio::test]
async fn a_stored_plaintext_override_joins_the_rotation() {
    let directory = tempfile::tempdir().unwrap();
    let services = Services::start(config(), deps(directory.path())).await.unwrap();
    let plaintext = "http://198.51.100.7:8545";
    services.engine().unwrap().add_endpoint(ChainId::Solana, plaintext.to_owned()).await.unwrap();
    services.endpoints_changed(ChainId::Solana).await.unwrap();

    let urls = rotation(&services, ChainId::Solana, Transport::HttpJsonrpc);
    assert!(urls.iter().any(|url| url == plaintext), "{urls:?}");

    services.shutdown().await;
}

/// Wakes the test once the reload has read the table.
struct ReadFinished(Notify);

impl Wake for ReadFinished {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
}

/// The first reload reads the table before the second command's write, and resumes only after
/// the second command finishes, as a busy runtime may resume it.
#[tokio::test(start_paused = true)]
async fn a_reload_that_read_before_a_concurrent_edit_does_not_revert_it() {
    let directory = tempfile::tempdir().unwrap();
    let services = Services::start(config(), deps(directory.path())).await.unwrap();
    let engine = services.engine().unwrap();
    let registry = services.network().registry();
    let shipped = registry.configured(ChainId::Ethereum).unwrap()[0].endpoint.url().to_owned();
    let added = String::from("https://rpc.example.test");

    engine.add_endpoint(ChainId::Ethereum, added).await.unwrap();
    {
        let read_finished = Arc::new(ReadFinished(Notify::new()));
        let waker = Waker::from(Arc::clone(&read_finished));
        // On a busy machine the read can finish before the first poll and the reload completes
        // without pausing, so the loop retries until one pauses.
        let mut paused_reload = None;
        for _ in 0..100 {
            let mut reload = Box::pin(services.endpoints_changed(ChainId::Ethereum));
            match reload.as_mut().poll(&mut Context::from_waker(&waker)) {
                Poll::Pending => {
                    paused_reload = Some(reload);
                    break;
                }
                Poll::Ready(result) => result.unwrap(),
            }
        }
        let mut first_reload = paused_reload.expect("no reload paused to read the table");
        read_finished.0.notified().await;

        let mut second_command = pin!(async {
            engine.set_endpoint_enabled(ChainId::Ethereum, shipped.clone(), false).await.unwrap();
            services.endpoints_changed(ChainId::Ethereum).await.unwrap();
        });
        // The paused clock jumps only when nothing but timers can run, and a blocking-pool
        // database call holds it still, so the timeout fires only once the second is stuck.
        if timeout(Duration::from_secs(10), second_command.as_mut()).await.is_err() {
            let (first, ()) = tokio::join!(first_reload.as_mut(), second_command.as_mut());
            first.unwrap();
        } else {
            first_reload.await.unwrap();
        }
    }

    let stored = engine.list_endpoints().await.unwrap();
    let is_disabled_on_disk = stored.iter().any(|(_, row)| row.url == shipped && !row.is_enabled);
    let live = registry.configured(ChainId::Ethereum).unwrap();
    let is_enabled_live =
        live.iter().any(|status| status.endpoint.url() == shipped && status.is_enabled);
    drop(engine);
    services.shutdown().await;

    assert!(is_disabled_on_disk, "the database records that the user disabled {shipped}");
    assert!(
        !is_enabled_live,
        "the user disabled {shipped} and the database says so, yet the registry that the pools \
         and the endpoint list read still has it enabled"
    );
}

/// The wallet's traffic goes to a local proxy that never answers.
#[tokio::test]
async fn a_chain_whose_reload_failed_is_rebuilt_with_the_next_edited_chain() {
    let directory = tempfile::tempdir().unwrap();
    let silent_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let settings = format!(
        r#"{{"isPriceFeedEnabled":false,"proxy":{{"kind":"socks5h","url":"socks5h://{}"}}}}"#,
        silent_proxy.local_addr().unwrap()
    );
    fs::write(directory.path().join("settings.json"), settings).unwrap();
    let services = Services::start(config(), deps(directory.path())).await.unwrap();
    let engine = services.engine().unwrap();
    engine
        .create_seed_wallet(
            "first",
            WalletColor::default(),
            secret(PASSWORD),
            PhraseLength::Twelve,
            PassphraseInput::None,
        )
        .await
        .unwrap();
    let before = test_util::adapter(&engine, ChainId::Ethereum).unwrap();

    let database = Connection::open(directory.path().join("jelly.sqlite")).unwrap();
    database.execute_batch("ALTER TABLE endpoint_overrides RENAME TO unreadable").unwrap();
    services.endpoints_changed(ChainId::Ethereum).await.unwrap_err();
    database.execute_batch("ALTER TABLE unreadable RENAME TO endpoint_overrides").unwrap();
    drop(database);
    services.endpoints_changed(ChainId::Bitcoin).await.unwrap();

    let rebuilt = async {
        while Arc::ptr_eq(&before, &test_util::adapter(&engine, ChainId::Ethereum).unwrap()) {
            sleep(Duration::from_millis(20)).await;
        }
    };
    let outcome = timeout(Duration::from_secs(10), rebuilt).await;
    assert!(outcome.is_ok(), "Ethereum still runs on the endpoints from before its edit");
    drop(engine);
    services.shutdown().await;
}

#[tokio::test]
async fn an_unusable_stored_endpoint_is_deleted_and_its_chain_keeps_the_curated_list() {
    let directory = tempfile::tempdir().unwrap();
    let services = Services::start(config(), deps(directory.path())).await.unwrap();
    let engine = services.engine().unwrap();
    engine.add_endpoint(ChainId::Solana, "not an address".to_owned()).await.unwrap();
    services.endpoints_changed(ChainId::Solana).await.unwrap();

    assert!(engine.list_endpoints().await.unwrap().is_empty());
    assert!(!services.network().registry().configured(ChainId::Solana).unwrap().is_empty());

    drop(engine);
    services.shutdown().await;
}

#[tokio::test]
async fn a_stored_endpoint_on_a_transport_its_chain_never_uses_is_deleted_at_startup() {
    let directory = tempfile::tempdir().unwrap();
    let services = Services::start(config(), deps(directory.path())).await.unwrap();
    let url = String::from("wss://socket.example.test");
    services.engine().unwrap().add_endpoint(ChainId::Bitcoin, url.clone()).await.unwrap();
    services.shutdown().await;

    for _ in 0..2 {
        let restarted = Services::start(config(), deps(directory.path())).await.unwrap();
        let stored = restarted.engine().unwrap().list_endpoints().await.unwrap();
        assert!(stored.iter().all(|(_, row)| row.url != url), "the row was deleted");
        let rows = restarted.network().registry().configured(ChainId::Bitcoin).unwrap();
        assert!(rows.iter().all(|status| status.endpoint.url() != url), "and is not listed");
        assert!(!rows.is_empty(), "the shipped endpoints are still there");
        restarted.shutdown().await;
    }
}

async fn add_my_node(services: &Services) {
    let engine = services.engine().expect("the engine runs");
    engine.add_endpoint(CHAIN, MY_NODE_URL.to_owned()).await.expect("the endpoint is stored");
    services.endpoints_changed(CHAIN).await.expect("the registry reloads");
}

#[tokio::test]
async fn health_crosses_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let clock = manual_clock();
    let endpoint = Endpoint::parse(CHAIN, TRANSPORT, MY_NODE_URL).unwrap();
    let failure = NetError::timed_out(endpoint.label(), Duration::from_secs(1));

    let first = Services::start(config(), deps_on(directory.path(), &clock)).await.unwrap();
    add_my_node(&first).await;
    let health = first.network().health();
    health.record_success(&endpoint, Duration::from_millis(120));
    for _ in 0..3 {
        health.record_failure(&endpoint, &failure);
    }
    assert_eq!(health.entry(CHAIN, MY_NODE_URL).class, HealthClass::Degraded);
    first.shutdown().await;

    let second = Services::start(config(), deps_on(directory.path(), &clock)).await.unwrap();
    let written_records = second.engine().unwrap().list_endpoint_health().await.unwrap();
    let stored = written_records.first().expect("nothing was written");
    assert_eq!(stored.chain, CHAIN);
    assert_eq!(stored.url, MY_NODE_URL);
    assert_eq!(stored.health.score_permille, 284, "one answer and three failures");
    assert_eq!(stored.health.latency_ms, Some(120));

    let entry = second.network().health().entry(CHAIN, MY_NODE_URL);
    assert_eq!((entry.score_permille, entry.latency_ms), (284, stored.health.latency_ms));
    assert_eq!(entry.class, HealthClass::Degraded);
    second.shutdown().await;

    let third = Services::start(config(), deps_on(directory.path(), &clock)).await.unwrap();
    assert_eq!(third.engine().unwrap().list_endpoint_health().await.unwrap(), written_records);
    third.shutdown().await;
}

#[tokio::test]
async fn a_session_that_touched_no_endpoint_writes_no_row() {
    let directory = tempfile::tempdir().unwrap();
    let first = Services::start(config(), deps(directory.path())).await.unwrap();
    first.shutdown().await;

    let second = Services::start(config(), deps(directory.path())).await.unwrap();
    assert!(second.engine().unwrap().list_endpoint_health().await.unwrap().is_empty());
    second.shutdown().await;
}

#[tokio::test]
async fn a_restart_that_touches_no_endpoint_does_not_age_its_health_again() {
    let directory = tempfile::tempdir().unwrap();
    let clock = manual_clock();
    let endpoint = Endpoint::parse(CHAIN, TRANSPORT, MY_NODE_URL).unwrap();
    let failure = NetError::timed_out(endpoint.label(), Duration::from_secs(1));

    let first_run = Services::start(config(), deps_on(directory.path(), &clock)).await.unwrap();
    add_my_node(&first_run).await;
    first_run.network().health().record_failure(&endpoint, &failure);
    first_run.network().health().record_failure(&endpoint, &failure);
    first_run.shutdown().await;

    clock.advance(Duration::from_secs(3600));
    let second_run = Services::start(config(), deps_on(directory.path(), &clock)).await.unwrap();
    let restored = second_run.network().health().entry(CHAIN, MY_NODE_URL);
    second_run.shutdown().await;

    let third_run = Services::start(config(), deps_on(directory.path(), &clock)).await.unwrap();
    let again = third_run.network().health().entry(CHAIN, MY_NODE_URL);
    third_run.shutdown().await;
    assert_eq!(
        (again.score_permille, again.class),
        (restored.score_permille, restored.class),
        "a run that sent the endpoint nothing should hand on a score of {} ({:?}), but the \
         next run, at the same moment, restored {} ({:?})",
        restored.score_permille,
        restored.class,
        again.score_permille,
        again.class
    );
}
