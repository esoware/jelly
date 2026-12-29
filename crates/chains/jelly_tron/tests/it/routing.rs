use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _, EndpointHealth,
    EndpointOverride, FailureKind, SecretText, SystemClock, Transport, TxOutcome, WalletEvent,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, balances, records},
};
use jelly_net::{
    Connect, Endpoint, EndpointRegistry, HttpClient, HttpEndpoint, Identity, IdentityCheck as _,
    NetError, NetRuntime, PacerPolicy,
    test_util::{LoopbackHttp, ServedRequest, http_pool},
};
use jelly_tron::{
    PooledNode, TronAdapter, TronIdentity,
    test_util::{OWNER, OWNER_KEY, RECIPIENT, USDT, account_resource},
};
use tokio::time::timeout;

use crate::common::{
    HISTORY_SWEEP, TRX, body_of, fixture, head_json, key_material, ready, request, sender,
    transfer_row, watched,
};

const TRONGRID: &str = "https://api.trongrid.io";
const TOKENPOCKET: &str = "https://trx.mytokenpocket.vip";
const PUBLICNODE: &str = "https://tron-rpc.publicnode.com";
const KEY: &str = "trongrid-secret";
const KEY_HEADER: &str = "TRON-PRO-API-KEY";
const IDENTITY_PATH: &str = "/wallet/getblockbynum";
const MAINNET_BLOCK_ZERO: &str =
    r#"{"blockID":"00000000000000001ebf88508a03865c71d452e25f4d51194196a1d22b6653dc"}"#;

type Served = fn(url: &str, path: &str) -> Option<String>;

#[derive(Debug)]
struct Host {
    url: String,
    served: Served,
    can_serve_history: bool,
    is_down: bool,
}

impl Host {
    fn reply(&self, path: &str) -> (&'static str, String) {
        if self.is_down {
            return ("500 Internal Server Error", String::from("{}"));
        }
        if let Some(body) = (self.served)(&self.url, path) {
            return ("200 OK", body);
        }
        match path {
            IDENTITY_PATH => ("200 OK", MAINNET_BLOCK_ZERO.to_owned()),
            "/wallet/getblock" => ("200 OK", fixture!("now_block").to_owned()),
            "/wallet/getaccount" => (
                "200 OK",
                format!(r#"{{"address":"{OWNER}","balance":7000000,"create_time":1542274980000}}"#),
            ),
            "/wallet/triggerconstantcontract" => {
                ("200 OK", fixture!("constant_balance_of").to_owned())
            }
            history if history.starts_with("/v1/") && self.can_serve_history => {
                ("200 OK", fixture!("page_empty").to_owned())
            }
            _ => ("404 Not Found", String::from("{}")),
        }
    }
}

/// Refuses an endpoint with no stand-in, so nothing a test does leaves the machine.
#[derive(Debug)]
struct Redirect {
    client: HttpClient,
    local: HashMap<String, Endpoint>,
}

#[async_trait]
impl Connect<HttpEndpoint> for Redirect {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<HttpEndpoint>, NetError> {
        let local = self.local.get(endpoint.url()).ok_or_else(|| {
            NetError::endpoint(
                endpoint.label(),
                FailureKind::Connect,
                io::Error::other("no stand-in"),
            )
        })?;
        Ok(Arc::new(HttpEndpoint::new(self.client.clone(), local.clone())))
    }

    async fn identify(
        &self,
        endpoint: &Endpoint,
        connection: &HttpEndpoint,
    ) -> Result<Identity, NetError> {
        TronIdentity.identify(endpoint, connection).await
    }
}

fn shipped_full_nodes() -> Vec<String> {
    let registry = EndpointRegistry::new(&[jelly_tron::ENTRY]);
    registry
        .defaults(ChainId::Tron)
        .expect("the shipped endpoints")
        .endpoints
        .iter()
        .map(|entry| entry.url.clone())
        .filter(|url| url != TRONGRID)
        .collect()
}

struct Hosts {
    clock: Arc<FakeClock>,
    runtime: Arc<NetRuntime>,
    registry: EndpointRegistry,
    local: HashMap<String, Endpoint>,
    servers: BTreeMap<String, LoopbackHttp>,
}

impl Hosts {
    async fn start(down: &[String]) -> Self {
        Self::serving(down, |_, _| None).await
    }

    async fn serving(down: &[String], served: Served) -> Self {
        let clock = Arc::new(FakeClock::default());
        let runtime =
            NetRuntime::with_pacing(Arc::<FakeClock>::clone(&clock), PacerPolicy::UNTHROTTLED);
        let registry = EndpointRegistry::new(&[jelly_tron::ENTRY]);
        let mut local = HashMap::new();
        let mut servers = BTreeMap::new();
        for entry in &registry.defaults(ChainId::Tron).expect("the shipped endpoints").endpoints {
            let host = Host {
                url: entry.url.clone(),
                served,
                can_serve_history: entry.url == TRONGRID,
                is_down: down.contains(&entry.url),
            };
            let server = LoopbackHttp::start(move |request| host.reply(request.path()))
                .await
                .expect("a loopback server");
            local.insert(
                entry.url.clone(),
                Endpoint::parse(ChainId::Tron, Transport::TronHttp, server.url())
                    .expect("a loopback url"),
            );
            servers.insert(entry.url.clone(), server);
        }
        Self { clock, runtime, registry, local, servers }
    }

    /// On a fake clock, the pacer's cooldown after a refusal would never end.
    fn pace_by_the_system_clock(&mut self) {
        self.runtime = NetRuntime::with_pacing(Arc::new(SystemClock), PacerPolicy::UNTHROTTLED);
    }

    fn configured(&self, rows: Vec<EndpointOverride>) -> Vec<Endpoint> {
        self.registry.load_overrides(rows.into_iter().map(|row| (ChainId::Tron, row)));
        self.registry.enabled(ChainId::Tron, Transport::TronHttp).expect("the enabled endpoints")
    }

    fn equally_healthy(&self) {
        for url in self.servers.keys() {
            self.runtime.health().restore(ChainId::Tron, url, proven());
        }
    }

    async fn adapter(&self, endpoints: Vec<Endpoint>, key: Option<&str>) -> TronAdapter {
        self.adapter_over(Arc::new(MemoryCursorStore::new()), endpoints, key).await
    }

    async fn adapter_over(
        &self,
        cursors: Arc<MemoryCursorStore>,
        endpoints: Vec<Endpoint>,
        key: Option<&str>,
    ) -> TronAdapter {
        let client = HttpClient::new(None).expect("an http client");
        let connector = Redirect { client, local: self.local.clone() };
        let pool =
            self.runtime.pool(ChainId::Tron, Transport::TronHttp, Arc::new(connector), endpoints);
        // On a fake clock an interval would never end.
        pool.lift_min_intervals();
        let node = PooledNode::new(Arc::new(pool), key.map(|key| SecretText::new(key.to_owned())));
        let adapter =
            TronAdapter::new(Arc::new(node), cursors, Arc::<FakeClock>::clone(&self.clock), &[]);
        adapter.set_watch_set(&[watched(1, OWNER)]).await.expect("the watch set is admitted");
        adapter
    }

    async fn pass(&self, adapter: &TronAdapter) -> Vec<(i64, AssetId, Amount)> {
        balances(&self.pass_events(adapter).await)
    }

    async fn pass_events(&self, adapter: &TronAdapter) -> Vec<WalletEvent> {
        let sink = FakeEventSink::new();
        let deadline = self.clock.deadline_in(Duration::from_secs(30));
        timeout(Duration::from_secs(60), adapter.sync(deadline, &sink))
            .await
            .expect("the pass ends inside a minute")
            .expect("the pass completes");
        sink.drain()
    }

    fn requests(&self, url: &str) -> Vec<ServedRequest> {
        self.servers[url].requests()
    }

    fn paths(&self, url: &str) -> Vec<String> {
        self.requests(url).iter().map(|request| request.path().to_owned()).collect()
    }

    fn full_node_paths(&self) -> Vec<String> {
        shipped_full_nodes().iter().flat_map(|url| self.paths(url)).collect()
    }
}

const fn proven() -> EndpointHealth {
    EndpointHealth { score_permille: 1000, latency_ms: Some(40), last_seen_unix_secs: i64::MAX }
}

fn wallet_reads(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| path.starts_with("/wallet/") && path.as_str() != IDENTITY_PATH)
        .cloned()
        .collect()
}

fn history_reads(paths: &[String]) -> Vec<String> {
    paths.iter().filter(|path| path.starts_with("/v1/")).cloned().collect()
}

fn has_reported_trx(balances: &[(i64, AssetId, Amount)]) -> bool {
    balances.contains(&(1, TRX, Amount::from_base_units(7_000_000)))
}

/// `TronGrid` goes first, so only its standing can put it behind the full nodes.
#[tokio::test]
async fn wallet_reads_go_to_a_full_node_ahead_of_an_equally_healthy_trongrid() {
    let hosts = Hosts::start(&[]).await;
    hosts.equally_healthy();
    let mut endpoints = hosts.configured(Vec::new());
    endpoints.sort_by_key(|endpoint| endpoint.url() != TRONGRID);
    assert_eq!(endpoints.first().map(Endpoint::url), Some(TRONGRID));
    let adapter = hosts.adapter(endpoints, None).await;

    assert!(has_reported_trx(&hosts.pass(&adapter).await));
    assert_eq!(wallet_reads(&hosts.paths(TRONGRID)), Vec::<String>::new());
    let served = wallet_reads(&hosts.full_node_paths());
    for route in ["/wallet/getblock", "/wallet/getaccount", "/wallet/triggerconstantcontract"] {
        assert!(served.iter().any(|path| path == route), "{route}: {served:?}");
    }
}

#[tokio::test]
async fn history_goes_to_trongrid_and_wallet_reads_to_full_nodes_nobody_has_tried() {
    let hosts = Hosts::start(&[]).await;
    hosts.runtime.health().restore(ChainId::Tron, TRONGRID, proven());
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;

    assert!(has_reported_trx(&hosts.pass(&adapter).await));
    let trongrid = hosts.paths(TRONGRID);
    assert_eq!(wallet_reads(&trongrid), Vec::<String>::new());
    assert_eq!(
        history_reads(&trongrid),
        [
            format!("/v1/accounts/{OWNER}/transactions"),
            format!("/v1/accounts/{OWNER}/transactions/trc20"),
            format!("/v1/accounts/{OWNER}/internal-transactions"),
        ]
    );
    let full_nodes = hosts.full_node_paths();
    assert_eq!(history_reads(&full_nodes), Vec::<String>::new());
    assert!(!wallet_reads(&full_nodes).is_empty());
}

#[tokio::test]
async fn wallet_reads_fall_back_to_trongrid_when_every_full_node_fails() {
    let hosts = Hosts::start(&shipped_full_nodes()).await;
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;

    assert!(has_reported_trx(&hosts.pass(&adapter).await));
    for url in shipped_full_nodes() {
        let asked = hosts.paths(&url);
        assert!(!asked.is_empty(), "{url} was never tried");
        assert!(asked.iter().all(|path| path == IDENTITY_PATH), "{url}: {asked:?}");
    }
    let served = wallet_reads(&hosts.paths(TRONGRID));
    for route in ["/wallet/getblock", "/wallet/getaccount", "/wallet/triggerconstantcontract"] {
        assert!(served.iter().any(|path| path == route), "{route}: {served:?}");
    }
}

#[tokio::test]
async fn the_trongrid_key_never_reaches_a_full_node() {
    let hosts = Hosts::start(&[]).await;
    let adapter = hosts.adapter(hosts.configured(Vec::new()), Some(KEY)).await;

    assert!(has_reported_trx(&hosts.pass(&adapter).await));
    assert!(!wallet_reads(&hosts.full_node_paths()).is_empty());
    for url in shipped_full_nodes() {
        for request in hosts.requests(&url) {
            assert_eq!(
                request.header(KEY_HEADER),
                None,
                "{url} was sent the key with {}",
                request.path()
            );
        }
    }
}

#[tokio::test]
async fn a_pinned_trongrid_keeps_the_wallet_reads() {
    let hosts = Hosts::start(&[]).await;
    let pin = EndpointOverride { is_pinned: true, ..EndpointOverride::new(TRONGRID) };
    let adapter = hosts.adapter(hosts.configured(vec![pin]), None).await;

    assert!(has_reported_trx(&hosts.pass(&adapter).await));
    assert!(!wallet_reads(&hosts.paths(TRONGRID)).is_empty());
    assert_eq!(hosts.full_node_paths(), Vec::<String>::new());
}

#[tokio::test]
async fn a_pinned_full_node_takes_the_wallet_reads_and_never_history() {
    let hosts = Hosts::start(&[]).await;
    let pin = EndpointOverride { is_pinned: true, ..EndpointOverride::new(TOKENPOCKET) };
    let adapter = hosts.adapter(hosts.configured(vec![pin]), None).await;

    assert!(has_reported_trx(&hosts.pass(&adapter).await));
    let pinned = hosts.paths(TOKENPOCKET);
    assert!(!wallet_reads(&pinned).is_empty());
    assert_eq!(history_reads(&pinned), Vec::<String>::new());
    assert_eq!(history_reads(&hosts.paths(TRONGRID)).len(), 3);
}

#[tokio::test]
async fn with_trongrid_turned_off_no_host_is_asked_for_history() {
    let hosts = Hosts::start(&[]).await;
    let off = EndpointOverride { is_enabled: false, ..EndpointOverride::new(TRONGRID) };
    let adapter = hosts.adapter(hosts.configured(vec![off]), None).await;

    assert!(has_reported_trx(&hosts.pass(&adapter).await));
    assert_eq!(hosts.paths(TRONGRID), Vec::<String>::new());
    let full_nodes = hosts.full_node_paths();
    assert!(!wallet_reads(&full_nodes).is_empty());
    assert_eq!(history_reads(&full_nodes), Vec::<String>::new());
}

/// On 2026-12-24 the first shipped full node answered `{}` for a transaction or receipt older than
/// about 25 days, the second for one older than about 100, and `TronGrid` had them all.
fn pruned(url: &str, path: &str) -> Option<String> {
    let is_lookup = matches!(path, "/wallet/gettransactionbyid" | "/wallet/gettransactioninfobyid");
    (is_lookup && url != TRONGRID).then(|| String::from("{}"))
}

async fn heights_reported(served: Served) -> Vec<(Option<u64>, bool)> {
    let mut hosts = Hosts::serving(&[], served).await;
    hosts.pace_by_the_system_clock();
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;
    let mut heights = Vec::new();
    for _ in 0..3u8 {
        let reported = records(&hosts.pass_events(&adapter).await);
        heights.extend(reported.iter().map(|record| (record.height, record.has_stand_in_height)));
        hosts.clock.advance(HISTORY_SWEEP);
    }
    heights
}

/// A minute old, since a block is looked up only for a young one.
fn token_page() -> String {
    format!(
        r#"{{"data":[{{"transaction_id":"ab","token_info":{{"address":"{USDT}"}},
            "block_timestamp":1786585746000,"from":"{RECIPIENT}","to":"{OWNER}",
            "type":"Transfer","value":"5000000"}}]}}"#
    )
}

#[tokio::test]
async fn bug_a_token_transfer_in_a_batch_of_a_thousand_is_recorded_in_its_block() {
    let heights = heights_reported(|_, path| match path {
        "/wallet/gettransactioninfobyid" => {
            let topic = "0".repeat(64);
            let log = format!(
                r#"{{"address":"a614f803b6fd780986a42c78ec9c7f77e6ded13c",
                    "topics":["{topic}","{topic}","{topic}"],"data":"{topic}"}}"#
            );
            let logs = vec![log; 1_000].join(",");
            Some(format!(r#"{{"id":"ab","blockNumber":80000000,"log":[{logs}]}}"#))
        }
        history if history.ends_with("/transactions/trc20") => Some(token_page()),
        _ => None,
    })
    .await;
    assert_eq!(
        heights,
        [(Some(80_000_000), false)],
        "a payout to many addresses at once is received"
    );
}

#[tokio::test]
async fn bug_a_token_transfer_whose_receipt_is_too_large_to_read_is_placed_by_its_time() {
    let heights = heights_reported(|_, path| match path {
        "/wallet/gettransactioninfobyid" => Some(format!(
            r#"{{"id":"ab","blockNumber":80000000,"log":[{{"data":"{}"}}]}}"#,
            "00".repeat(5_000_000)
        )),
        history if history.ends_with("/transactions/trc20") => Some(token_page()),
        _ => None,
    })
    .await;
    assert_eq!(
        heights,
        [(Some(85_304_893), true)],
        "logs past any limit neither hide a payment nor stop the walk at it"
    );
}

#[tokio::test]
async fn bug_an_internal_transfer_older_than_the_full_nodes_keep_is_recorded() {
    let heights = heights_reported(|url, path| {
        pruned(url, path).or_else(|| match path {
            "/wallet/gettransactionbyid" => Some(format!(
                r#"{{"txID":"ab","ret":[{{"contractRet":"SUCCESS"}}],
                    "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{
                      "value":{{"owner_address":"{RECIPIENT}","contract_address":"{USDT}"}}}}}}]}}}}"#
            )),
            history if history.ends_with("/internal-transactions") => Some(format!(
                r#"{{"data":[{{"tx_id":"ab","block_timestamp":1770671000000,
                    "data":{{"note":"call","call_value":{{"_":5000000}}}},
                    "from_address":"{USDT}","to_address":"{OWNER}"}}]}}"#
            )),
            _ => None,
        })
    })
    .await;
    assert!(
        matches!(heights[..], [(Some(_), true), ..]),
        "a payout from months ago is reported, not looked up forever on a node that dropped it: \
         {heights:?}"
    );
}

#[tokio::test]
async fn bug_a_send_a_busy_node_turned_away_is_offered_to_another_endpoint() {
    let hosts = Hosts::serving(&[], |url, path| match path {
        "/wallet/getchainparameters" => Some(fixture!("chain_parameters").to_owned()),
        "/wallet/getaccountresource" => Some(account_resource(0, 0, 0)),
        "/wallet/gettransactioninfobyid" | "/wallet/gettransactionbyid" => Some(String::from("{}")),
        "/wallet/broadcasthex" if url == PUBLICNODE => {
            Some(String::from(r#"{"result":false,"code":"SERVER_BUSY"}"#))
        }
        "/wallet/broadcasthex" => Some(String::from(r#"{"result":true}"#)),
        _ => None,
    })
    .await;
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;
    let unsigned = adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    let _ = adapter.broadcast(&signed).await;
    for _ in 0..5u8 {
        hosts.clock.advance(Duration::from_secs(12));
        hosts.pass(&adapter).await;
    }

    let offered = |url: &str| {
        hosts.paths(url).iter().filter(|path| path.as_str() == "/wallet/broadcasthex").count()
    };
    assert!(
        offered(TOKENPOCKET) + offered(TRONGRID) > 0,
        "a send one node is too busy to take reaches another within a minute, but all {} attempts \
         went to the busy one",
        offered(PUBLICNODE)
    );
}

#[tokio::test]
async fn a_send_refused_after_another_node_turned_it_away_is_still_followed() {
    let hosts = Hosts::serving(&[], |url, path| match path {
        "/wallet/getchainparameters" => Some(fixture!("chain_parameters").to_owned()),
        "/wallet/getaccountresource" => Some(account_resource(0, 0, 0)),
        "/wallet/broadcasthex" if url == PUBLICNODE => {
            Some(String::from(r#"{"result":false,"code":"NOT_ENOUGH_EFFECTIVE_CONNECTION"}"#))
        }
        "/wallet/broadcasthex" => {
            Some(String::from(r#"{"result":false,"code":"CONTRACT_VALIDATE_ERROR"}"#))
        }
        _ => None,
    })
    .await;
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;
    let unsigned = adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    let sent = adapter.broadcast(&signed).await;
    assert!(
        matches!(sent, Err(ChainError::Unresolved(_))),
        "the first node can still have it mined: {sent:?}"
    );
    assert_eq!(adapter.in_flight(), 1);
}

/// A full node some time behind the clock. java-tron ships with contract calls off.
async fn full_node(
    behind_secs: i64,
    balance_sun: u64,
    can_call: bool,
    receipt: &'static str,
) -> LoopbackHttp {
    LoopbackHttp::start(move |request| {
        let body = match request.path() {
            "/wallet/getblock" => head_json(-behind_secs),
            "/wallet/getaccount" => format!(r#"{{"address":"41","balance":{balance_sun}}}"#),
            "/wallet/triggerconstantcontract" if can_call => {
                fixture!("constant_balance_of").to_owned()
            }
            "/wallet/triggerconstantcontract" => {
                String::from(r#"{"result":{"code":"CONTRACT_VALIDATE_ERROR","message":"off"}}"#)
            }
            _ => receipt.to_owned(),
        };
        ("200 OK", body)
    })
    .await
    .expect("a loopback server")
}

#[tokio::test]
async fn bug_a_node_that_has_stopped_or_runs_no_calls_is_passed_over_for_one_that_can_answer() {
    const HOURS: i64 = 3_600;
    for (first, second) in [
        (
            full_node(6 * HOURS, 9_000_000, true, "{}").await,
            full_node(60, 7_000_000, true, "{}").await,
        ),
        (
            full_node(6 * HOURS, 9_000_000, true, "{}").await,
            full_node(HOURS, 7_000_000, true, "{}").await,
        ),
        (full_node(0, 7_000_000, false, "{}").await, full_node(0, 7_000_000, true, "{}").await),
    ] {
        let clock = Arc::new(FakeClock::new(1_786_585_806_000));
        let urls = [first.url(), second.url()];
        let pool =
            http_pool(ChainId::Tron, Transport::TronHttp, Arc::<FakeClock>::clone(&clock), &urls);
        let adapter = TronAdapter::new(
            Arc::new(PooledNode::new(pool, None)),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&clock),
            &[],
        );
        adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
        let sink = FakeEventSink::new();
        adapter.sync(clock.deadline_in(Duration::from_secs(30)), &sink).await.unwrap();
        let balances = balances(&sink.drain());
        assert!(has_reported_trx(&balances), "{balances:?}");
        assert_eq!(balances.len(), 3, "and that of each token: {balances:?}");
    }
}

#[tokio::test]
async fn bug_a_full_node_out_of_resources_is_passed_over_for_the_next() {
    let hosts = Hosts::serving(&[], |url, path| {
        (url == PUBLICNODE && path == "/wallet/getblock")
            .then(|| String::from(r#"{"Error":"lack of computing resources"}"#))
    })
    .await;
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;
    let sink = FakeEventSink::new();
    let mut passes = Vec::new();
    for _ in 0..3u8 {
        passes.push(adapter.sync(hosts.clock.deadline_in(Duration::from_secs(30)), &sink).await);
    }
    assert!(
        has_reported_trx(&balances(&sink.drain())),
        "one busy full node does not keep the wallet from the endpoints that would answer: \
         {passes:?}"
    );
}

#[tokio::test]
async fn bug_a_send_older_than_a_full_node_keeps_is_not_reported_dead_on_its_silence() {
    let signer = ready(&sender()).await;
    let unsigned = signer.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = signer.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    signer.adapter.broadcast(&signed).await.unwrap();

    let a_month_later = Hosts::serving(&[], |url, path| match path {
        "/wallet/getblock" => Some(head_json(30 * 24 * 60 * 60)),
        "/wallet/gettransactioninfobyid" if url == TOKENPOCKET => Some(String::from(
            r#"{"id":"aa","blockNumber":85304915,"blockTimeStamp":1786585812000}"#,
        )),
        "/wallet/gettransactionbyid" if url == TOKENPOCKET => {
            Some(String::from(r#"{"txID":"aa"}"#))
        }
        _ => pruned(url, path),
    })
    .await;
    let off = EndpointOverride { is_enabled: false, ..EndpointOverride::new(TRONGRID) };
    let endpoints = a_month_later.configured(vec![off]);
    let adapter = a_month_later.adapter_over(signer.cursors, endpoints, None).await;
    let reported = records(&a_month_later.pass_events(&adapter).await);
    let outcomes: Vec<TxOutcome> = reported.iter().map(|record| record.outcome).collect();
    assert_eq!(
        outcomes,
        [TxOutcome::Success],
        "the send landed, and a user told it failed because one node has dropped its block pays \
         again"
    );
}

#[tokio::test]
async fn bug_a_send_has_failed_only_once_a_second_endpoint_says_so() {
    const REVERTED: &str = r#"{"id":"aa","blockNumber":85304890,"receipt":{"result":"REVERT"}}"#;
    // What each says of the send, and how long after the build.
    const FAILED: Option<(&str, i64)> = Some((REVERTED, 0));
    const PENDING: Option<(&str, i64)> = Some(("{}", 0));
    const EXPIRED: Option<(&str, i64)> = Some(("{}", 700));
    const LONG_EXPIRED: Option<(&str, i64)> = Some(("{}", 700 + 3_600));
    const DOWN: Option<(&str, i64)> = None;
    for (endpoints, has_failed) in [
        (&[FAILED, PENDING][..], false),
        (&[FAILED, DOWN], false),
        (&[FAILED, FAILED], true),
        (&[FAILED], true),
        (&[EXPIRED, PENDING], false),
        (&[EXPIRED, DOWN], false),
        (&[EXPIRED, EXPIRED], true),
        (&[EXPIRED], true),
        (&[LONG_EXPIRED, DOWN], true),
        (&[LONG_EXPIRED, PENDING], false),
    ] {
        let signer = ready(&sender()).await;
        let unsigned = signer.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
        let signed = signer.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
        signer.adapter.broadcast(&signed).await.unwrap();

        let mut servers = Vec::new();
        for &endpoint in endpoints {
            servers.push(match endpoint {
                Some((receipt, secs)) => full_node(-secs, 7_000_000, true, receipt).await,
                None => LoopbackHttp::start(|_| ("502 Bad Gateway", String::new())).await.unwrap(),
            });
        }
        let urls: Vec<&str> = servers.iter().map(LoopbackHttp::url).collect();
        // On a fake clock, the cooldown of the one that is down would never end.
        let pool = http_pool(ChainId::Tron, Transport::TronHttp, Arc::new(SystemClock), &urls);
        let clock = Arc::new(FakeClock::default());
        let node = Arc::new(PooledNode::new(pool, None));
        let adapter = TronAdapter::new(node, signer.cursors, Arc::<FakeClock>::clone(&clock), &[]);
        adapter.set_watch_set(&[watched(1, OWNER)]).await.unwrap();
        let sink = FakeEventSink::new();
        adapter.sync(clock.deadline_in(Duration::from_secs(30)), &sink).await.unwrap();
        let reported = records(&sink.drain());
        let outcomes: Vec<TxOutcome> = reported.iter().map(|record| record.outcome).collect();
        assert_eq!(outcomes == [TxOutcome::Failed], has_failed, "{endpoints:?}: {outcomes:?}");
        assert_eq!(adapter.in_flight(), usize::from(!has_failed), "{endpoints:?}");
    }
}

#[tokio::test]
async fn an_old_send_no_full_node_has_is_followed_while_the_archive_is_off() {
    let signer = ready(&sender()).await;
    let unsigned = signer.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.unwrap();
    let signed = signer.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
    signer.adapter.broadcast(&signed).await.unwrap();

    let a_month_later = Hosts::serving(&[], |url, path| match path {
        "/wallet/getblock" => Some(head_json(30 * 24 * 60 * 60)),
        _ => pruned(url, path),
    })
    .await;
    let off = EndpointOverride { is_enabled: false, ..EndpointOverride::new(TRONGRID) };
    let endpoints = a_month_later.configured(vec![off]);
    let adapter = a_month_later.adapter_over(signer.cursors, endpoints, None).await;
    assert_eq!(records(&a_month_later.pass_events(&adapter).await), []);
    assert_eq!(adapter.in_flight(), 1, "each full node can have dropped the block it landed in");
}

/// java-tron accepts a transaction of 512,000 bytes, and `TronGrid` writes a memo twice in hex.
#[tokio::test]
async fn bug_a_page_of_the_largest_transactions_the_network_allows_is_read() {
    const PAYMENTS: usize = 3;
    let memo = "61".repeat(511_000);
    let [stranger, owner] = [RECIPIENT, OWNER].map(|address| hex::encode(body_of(address)));
    let rows: Vec<String> = (0..PAYMENTS)
        .map(|index| {
            let txid = format!("{index:064x}");
            transfer_row(&txid, 1_786_500_000_000, &stranger, &owner, 1).replace(
                r#""raw_data":{"#,
                &format!(r#""raw_data_hex":"{memo}","raw_data":{{"data":"{memo}","#),
            )
        })
        .collect();
    let trongrid = LoopbackHttp::start(move |request| {
        let body = match request.path() {
            IDENTITY_PATH => MAINNET_BLOCK_ZERO.to_owned(),
            path if path.ends_with("/transactions") => {
                let asked = |name: &str| -> Option<usize> { request.param(name)?.parse().ok() };
                let start = asked("fingerprint").unwrap_or_default();
                let end = PAYMENTS.min(start + asked("limit").expect("a page names its limit"));
                let page = rows[start..end].join(",");
                let next = (end < PAYMENTS).then(|| format!(r#""fingerprint":"{end}""#));
                format!(r#"{{"data":[{page}],"meta":{{{}}}}}"#, next.unwrap_or_default())
            }
            _ => fixture!("page_empty").to_owned(),
        };
        ("200 OK", body)
    })
    .await
    .expect("a loopback server");

    let mut hosts = Hosts::start(&[]).await;
    let stand_in = Endpoint::parse(ChainId::Tron, Transport::TronHttp, trongrid.url())
        .expect("a loopback url");
    hosts.local.insert(TRONGRID.to_owned(), stand_in);
    hosts.pace_by_the_system_clock();
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;

    let mut read = BTreeSet::new();
    for _ in 0..5u8 {
        let reported = records(&hosts.pass_events(&adapter).await);
        read.extend(reported.into_iter().map(|record| record.txid.value().to_owned()));
    }
    assert_eq!(
        read.len(),
        PAYMENTS,
        "three payments with the longest memo the network takes do not block the history for good"
    );
}
