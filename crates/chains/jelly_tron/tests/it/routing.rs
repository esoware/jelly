use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    AddressControl, Amount, AssetId, ChainAdapter as _, ChainError, ChainId, Clock as _,
    EndpointHealth, EndpointOverride, FailureKind, SecretText, SystemClock, TokenReader as _,
    Transport, TxHeight, TxOutcome, WalletEvent,
    test_util::{FakeClock, FakeEventSink, MemoryCursorStore, balances, controls, records},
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
use parking_lot::Mutex;
use serde_json::Value;
use tokio::time::timeout;

use crate::common::{
    HEAD_MILLIS, HISTORY_SWEEP, TRX, USDT_ASSET, body_of, clock_at_head, fixture, head_json,
    key_material, ready, request, sender, transfer_row, watched, word,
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

/// Stands in a served body for the address or the ID that was asked for.
const ASKED: &str = "<asked>";

fn asked(request: &ServedRequest) -> String {
    let body: Value = serde_json::from_str(&request.body).unwrap_or_default();
    let asked = body["address"].as_str().or_else(|| body["value"].as_str());
    asked.unwrap_or_default().to_owned()
}

#[derive(Debug)]
struct Host {
    url: String,
    served: Served,
    can_serve_history: bool,
    is_down: bool,
}

impl Host {
    fn reply(&self, request: &ServedRequest) -> (&'static str, String) {
        let (status, body) = self.answer(request.path());
        (status, body.replace(ASKED, &asked(request)))
    }

    fn answer(&self, path: &str) -> (&'static str, String) {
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
                format!(r#"{{"address":"{ASKED}","balance":7000000,"create_time":1542274980000}}"#),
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
        let served = endpoint.clone().served_by(local);
        Ok(Arc::new(HttpEndpoint::new(self.client.clone(), served)))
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
    is_paced: bool,
}

impl Hosts {
    async fn start(down: &[String]) -> Self {
        Self::serving(down, |_, _| None).await
    }

    async fn serving(down: &[String], served: Served) -> Self {
        let clock = Arc::new(clock_at_head());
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
            let server = LoopbackHttp::start(move |request| host.reply(request))
                .await
                .expect("a loopback server");
            local.insert(
                entry.url.clone(),
                Endpoint::parse(ChainId::Tron, Transport::TronHttp, server.url())
                    .expect("a loopback url"),
            );
            servers.insert(entry.url.clone(), server);
        }
        Self { clock, runtime, registry, local, servers, is_paced: false }
    }

    /// On a fake clock, the pacer's cooldown after a refusal would never end.
    fn pace_by_the_system_clock(&mut self) {
        self.runtime = NetRuntime::with_pacing(Arc::new(SystemClock), PacerPolicy::UNTHROTTLED);
    }

    fn pace_as_shipped(&mut self) {
        self.runtime = NetRuntime::new(Arc::new(SystemClock));
        self.is_paced = true;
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
        if !self.is_paced {
            pool.lift_min_intervals();
        }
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

async fn heights_reported(served: Served) -> Vec<TxHeight> {
    let mut hosts = Hosts::serving(&[], served).await;
    hosts.pace_by_the_system_clock();
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;
    let mut heights = Vec::new();
    for _ in 0..3u8 {
        let reported = records(&hosts.pass_events(&adapter).await);
        heights.extend(reported.iter().map(|record| record.height));
        hosts.clock.advance(HISTORY_SWEEP);
    }
    heights
}

/// A minute old, since a block is looked up only for a young one.
fn token_page() -> String {
    let millis = HEAD_MILLIS - 60_000;
    format!(
        r#"{{"data":[{{"transaction_id":"ab","token_info":{{"address":"{USDT}"}},
            "block_timestamp":{millis},"from":"{RECIPIENT}","to":"{OWNER}",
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
        [TxHeight::Block(80_000_000)],
        "a payout to many addresses at once is received"
    );
}

#[tokio::test]
async fn bug_a_token_transfer_whose_receipt_is_too_large_to_read_is_recorded_in_its_block() {
    let heights = heights_reported(|_, path| {
        let sent = format!(
            r#"{{"txID":"ab","blockNumber":80000000,"block_timestamp":{},
                "ret":[{{"contractRet":"SUCCESS"}}],
                "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{"value":{{
                  "owner_address":"{RECIPIENT}","contract_address":"{USDT}"}}}}}}]}}}}"#,
            HEAD_MILLIS - 60_000
        );
        match path {
            "/wallet/gettransactioninfobyid" => Some(format!(
                r#"{{"id":"ab","blockNumber":80000000,"log":[{{"data":"{}"}}]}}"#,
                "00".repeat(5_000_000)
            )),
            "/wallet/gettransactionbyid" => Some(sent),
            history if history.ends_with("/transactions/trc20") => Some(token_page()),
            history if history == format!("/v1/accounts/{RECIPIENT}/transactions") => {
                Some(format!(r#"{{"data":[{sent}]}}"#))
            }
            _ => None,
        }
    })
    .await;
    assert_eq!(
        heights,
        [TxHeight::Block(80_000_000)],
        "logs past any limit neither hide a payment nor stop the walk at it"
    );
}

#[tokio::test]
async fn bug_an_internal_transfer_older_than_the_full_nodes_keep_is_recorded_in_its_block() {
    let heights = heights_reported(|url, path| {
        let paid = format!(
            r#""data":{{"note":"call","call_value":{{"_":5000000}}}},
                "from_address":"{USDT}","to_address":"{OWNER}""#
        );
        let parent = format!(
            r#"{{"txID":"ab","blockNumber":80000000,"block_timestamp":1770671000000,
                "ret":[{{"contractRet":"SUCCESS"}}],"internal_transactions":[{{{paid}}}],
                "raw_data":{{"contract":[{{"type":"TriggerSmartContract","parameter":{{"value":{{
                  "owner_address":"{RECIPIENT}","contract_address":"{USDT}"}}}}}}]}}}}"#
        );
        pruned(url, path).or_else(|| match path {
            "/wallet/gettransactionbyid" => Some(parent),
            history if history.ends_with("/internal-transactions") => Some(format!(
                r#"{{"data":[{{"tx_id":"ab","block_timestamp":1770671000000,{paid}}}]}}"#
            )),
            history if history == format!("/v1/accounts/{RECIPIENT}/transactions") => {
                Some(format!(r#"{{"data":[{parent}]}}"#))
            }
            _ => None,
        })
    })
    .await;
    assert!(
        heights.contains(&TxHeight::Block(80_000_000)),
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

/// What a full node some time behind the clock answers. One that syncs from block zero has no account.
async fn full_node(behind_secs: i64, balance_sun: Option<u64>, usdt: u128) -> LoopbackHttp {
    LoopbackHttp::start(move |request| {
        let body = match request.path() {
            "/wallet/getblock" => head_json(-behind_secs),
            "/wallet/getaccount" => balance_sun.map_or_else(
                || String::from("{}"),
                |sun| {
                    let address = asked(request);
                    format!(r#"{{"address":"{address}","balance":{sun},"create_time":1}}"#)
                },
            ),
            "/wallet/triggerconstantcontract" => {
                format!(r#"{{"result":{{"result":true}},"constant_result":["{}"]}}"#, word(usdt))
            }
            "/wallet/getchainparameters" => fixture!("chain_parameters").to_owned(),
            "/wallet/getaccountresource" => account_resource(0, 0, 0),
            _ => String::from("{}"),
        };
        ("200 OK", body)
    })
    .await
    .expect("a loopback server")
}

async fn over(servers: &[&LoopbackHttp], clock: &Arc<FakeClock>) -> TronAdapter {
    let urls: Vec<&str> = servers.iter().map(|server| server.url()).collect();
    let clock = Arc::<FakeClock>::clone(clock);
    let pool =
        http_pool(ChainId::Tron, Transport::TronHttp, Arc::<FakeClock>::clone(&clock), &urls);
    let node = PooledNode::new(pool, None);
    let adapter = TronAdapter::new(Arc::new(node), Arc::new(MemoryCursorStore::new()), clock, &[]);
    adapter.set_watch_set(&[watched(1, OWNER)]).await.expect("the watch set is admitted");
    adapter
}

#[tokio::test]
async fn bug_a_node_that_has_stopped_is_passed_over_for_one_that_goes_on() {
    const HOURS: i64 = 3_600;
    let clock = Arc::new(clock_at_head());
    for stopped in [
        full_node(6 * HOURS, Some(9_000_000), 9).await,
        full_node(6 * HOURS, None, 0).await,
        full_node(-23 * HOURS, Some(9_000_000), 9).await,
    ] {
        let current = full_node(60, Some(7_000_000), 7).await;
        let adapter = over(&[&stopped, &current], &clock).await;
        let sink = FakeEventSink::new();
        for _ in 0..2 {
            adapter.sync(clock.deadline_in(Duration::from_secs(30)), &sink).await.unwrap();
            let balances = balances(&sink.drain());
            assert!(has_reported_trx(&balances), "{balances:?}");
            assert!(balances.contains(&(1, USDT_ASSET, Amount::from_base_units(7))));
        }

        let too_much = adapter.build_tx(&request(TRX, RECIPIENT, 8_000_000)).await;
        assert!(matches!(too_much, Err(ChainError::InsufficientFunds { .. })), "{too_much:?}");
    }
}

/// java-tron ships with `vm.supportConstant` off.
#[tokio::test]
async fn bug_a_node_without_contract_calls_is_passed_over_for_one_that_runs_them() {
    const OFF: &str = r#"{"result":{"code":"CONTRACT_VALIDATE_ERROR","message":"7468697320"}}"#;
    let own = LoopbackHttp::start(|request| {
        let body = match request.path() {
            "/wallet/getblock" => head_json(0),
            "/wallet/getaccount" => format!(r#"{{"address":"{OWNER}","balance":7000000}}"#),
            "/wallet/triggerconstantcontract" => OFF.to_owned(),
            _ => String::from("{}"),
        };
        ("200 OK", body)
    })
    .await
    .expect("a loopback server");
    let other = full_node(0, Some(7_000_000), 7).await;
    let clock = Arc::new(clock_at_head());
    let adapter = over(&[&own, &other], &clock).await;
    let sink = FakeEventSink::new();
    adapter.sync(clock.deadline_in(Duration::from_secs(30)), &sink).await.unwrap();
    assert!(balances(&sink.drain()).contains(&(1, USDT_ASSET, Amount::from_base_units(7))));

    let alone = over(&[&own], &clock).await;
    let facts = alone.token_facts(USDT).await;
    assert_eq!(facts.unwrap(), None, "the refusal of every endpoint is all there is to go by");
}

#[tokio::test]
async fn the_newest_of_several_old_heads_still_has_balances_to_show() {
    let clock = Arc::new(clock_at_head());
    let older = full_node(9_000, Some(1), 0).await;
    let newer = full_node(6_000, Some(7_000_000), 0).await;
    let made_up = full_node(-80_000, Some(2), 0).await;
    let adapter = over(&[&made_up, &older, &newer], &clock).await;
    let sink = FakeEventSink::new();
    adapter.sync(clock.deadline_in(Duration::from_secs(30)), &sink).await.unwrap();
    assert!(has_reported_trx(&balances(&sink.drain())));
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
            r#"{"id":"<asked>","blockNumber":85304915,"blockTimeStamp":1786585812000}"#,
        )),
        "/wallet/gettransactionbyid" if url == TOKENPOCKET => {
            Some(String::from(r#"{"txID":"<asked>"}"#))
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

fn receipt(result: &str) -> String {
    format!(
        r#"{{"id":"{ASKED}","blockNumber":85304915,"blockTimeStamp":1786585812000,
            "result":"{result}","receipt":{{}}}}"#
    )
}

/// The first shipped full node has the block of the payment. The others dropped it, as a lite node
/// does after about two days, and the archive is off or out.
#[tokio::test]
async fn bug_a_failed_payment_settles_when_only_one_endpoint_still_has_its_block() {
    const DAYS: i64 = 4 * 24 * 60 * 60;
    fn head_after_days(path: &str) -> Option<String> {
        (path == "/wallet/getblock").then(|| head_json(DAYS))
    }
    let failed: Served = |url, path| {
        let has_it = url == PUBLICNODE && path == "/wallet/gettransactioninfobyid";
        let own = has_it.then(|| receipt("FAILED"));
        own.or_else(|| head_after_days(path)).or_else(|| pruned(url, path))
    };
    let landed: Served = |url, path| {
        let has_it = url == PUBLICNODE && path == "/wallet/gettransactioninfobyid";
        let own = has_it.then(|| receipt("SUCESS"));
        own.or_else(|| head_after_days(path)).or_else(|| pruned(url, path))
    };
    for (served, outcome) in [(failed, TxOutcome::Failed), (landed, TxOutcome::Success)] {
        for is_archive_off in [false, true] {
            let signer = ready(&sender()).await;
            let payment = request(TRX, RECIPIENT, 1_000_000);
            let unsigned = signer.adapter.build_tx(&payment).await.unwrap();
            let signed = signer.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).unwrap();
            signer.adapter.broadcast(&signed).await.unwrap();

            let down = if is_archive_off { Vec::new() } else { vec![TRONGRID.to_owned()] };
            let mut later = Hosts::serving(&down, served).await;
            later.clock.advance(Duration::from_secs(DAYS.unsigned_abs()));
            later.pace_by_the_system_clock();
            let off =
                EndpointOverride { is_enabled: !is_archive_off, ..EndpointOverride::new(TRONGRID) };
            let endpoints = later.configured(vec![off]);
            let adapter = later.adapter_over(signer.cursors, endpoints, None).await;
            assert_eq!(adapter.in_flight(), 1, "the payment was read back in");
            let reported = records(&later.pass_events(&adapter).await);
            let outcomes: Vec<TxOutcome> = reported.iter().map(|record| record.outcome).collect();
            assert_eq!(outcomes, [outcome], "archive off: {is_archive_off}");
            assert_eq!(adapter.in_flight(), 0);
        }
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

#[tokio::test]
async fn bug_a_refused_fingerprint_is_not_held_against_the_indexer() {
    let owner = hex::encode(body_of(OWNER));
    let stranger = hex::encode(body_of(RECIPIENT));
    let row = transfer_row(&"ab".repeat(32), 1_786_500_000_000, &stranger, &owner, 1);
    let trongrid = LoopbackHttp::start(move |request| match request.path() {
        IDENTITY_PATH => ("200 OK", MAINNET_BLOCK_ZERO.to_owned()),
        path if path.ends_with("/transactions") => match request.param("fingerprint") {
            Some(_) => ("400 Bad Request", String::from(r#"{"success":false}"#)),
            None => ("200 OK", format!(r#"{{"data":[{row}],"meta":{{"fingerprint":"Fp1"}}}}"#)),
        },
        _ => ("200 OK", fixture!("page_empty").to_owned()),
    })
    .await
    .expect("a loopback server");
    let mut hosts = Hosts::start(&[]).await;
    let stand_in = Endpoint::parse(ChainId::Tron, Transport::TronHttp, trongrid.url())
        .expect("a loopback url");
    hosts.local.insert(TRONGRID.to_owned(), stand_in);
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;
    hosts.pass_events(&adapter).await;

    let asked = |suffix: &str| {
        trongrid.requests().iter().filter(|request| request.path().ends_with(suffix)).count()
    };
    assert!(asked("/transactions") > 1, "the walk went on to a fingerprint");
    assert_eq!(asked("/transactions/trc20"), 1, "the next stream is read in the same pass");
    assert_eq!(asked("/internal-transactions"), 1);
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

const OWN_KEY: &str = "";
const TAKEN_OVER: &str = r#","owner_permission":{"threshold":1,"keys":[
    {"address":"TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t","weight":1}]}"#;

/// A full node whose accounts have what `permissions` holds.
async fn node_with(permissions: &Arc<Mutex<&'static str>>) -> LoopbackHttp {
    let permissions = Arc::clone(permissions);
    LoopbackHttp::start(move |request| {
        let body = match request.path() {
            "/wallet/getblock" => head_json(0),
            "/wallet/getaccount" => format!(
                r#"{{"address":"{}","balance":7,"create_time":1{}}}"#,
                asked(request),
                *permissions.lock()
            ),
            "/wallet/triggerconstantcontract" => {
                format!(r#"{{"result":{{"result":true}},"constant_result":["{}"]}}"#, word(7))
            }
            _ => String::from("{}"),
        };
        ("200 OK", body)
    })
    .await
    .expect("a loopback server")
}

/// An endpoint that lies, or is behind, is one of two here.
#[tokio::test]
async fn an_account_that_was_taken_over_is_told_once_two_endpoints_say_so_and_so_is_its_end() {
    use AddressControl::{Lost, Sole};
    let clock = Arc::new(clock_at_head());
    let permissions = [OWN_KEY, OWN_KEY].map(|own| Arc::new(Mutex::new(own)));
    let first = node_with(&permissions[0]).await;
    let second = node_with(&permissions[1]).await;
    let adapter = over(&[&first, &second], &clock).await;
    for (held, expected) in [
        ([OWN_KEY, OWN_KEY], &[(1, Sole)][..]),
        ([TAKEN_OVER, OWN_KEY], &[]),
        ([OWN_KEY, TAKEN_OVER], &[]),
        ([TAKEN_OVER, TAKEN_OVER], &[(1, Lost)]),
        ([TAKEN_OVER, TAKEN_OVER], &[]),
        ([TAKEN_OVER, OWN_KEY], &[]),
        ([OWN_KEY, TAKEN_OVER], &[]),
        ([OWN_KEY, OWN_KEY], &[(1, Sole)]),
    ] {
        for (slot, held) in permissions.iter().zip(held) {
            *slot.lock() = held;
        }
        clock.advance(Duration::from_mins(10));
        let sink = FakeEventSink::new();
        let deadline = clock.deadline_in(Duration::from_secs(30));
        adapter.sync(deadline, &sink).await.expect("the pass completes");
        assert_eq!(controls(&sink.drain()), expected, "{held:?}");
    }
}

#[tokio::test]
async fn an_account_that_one_endpoint_alone_calls_taken_over_raises_nothing() {
    let clock = Arc::new(clock_at_head());
    let only = node_with(&Arc::new(Mutex::new(TAKEN_OVER))).await;
    let adapter = over(&[&only], &clock).await;
    for _ in 0..3u8 {
        let sink = FakeEventSink::new();
        let deadline = clock.deadline_in(Duration::from_secs(30));
        adapter.sync(deadline, &sink).await.expect("the pass completes");
        assert_eq!(controls(&sink.drain()), []);
        clock.advance(Duration::from_mins(10));
    }
}

/// `TronGrid` gives a caller without a key 300 credits a second, and a page of token transfers costs
/// 200.
async fn metered_trongrid() -> LoopbackHttp {
    const CREDITS_PER_SEC: usize = 300;
    const PAGE_CREDITS: usize = 200;
    let served_millis: Mutex<Vec<u64>> = Mutex::default();
    LoopbackHttp::start(move |request| {
        if request.path() == IDENTITY_PATH {
            return ("200 OK", MAINNET_BLOCK_ZERO.to_owned());
        }
        let mut served_millis = served_millis.lock();
        let now_millis = SystemClock.elapsed_millis();
        served_millis.retain(|millis| now_millis - millis < 1_000);
        let has_key = request.header(KEY_HEADER).is_some();
        if !has_key && (served_millis.len() + 1) * PAGE_CREDITS > CREDITS_PER_SEC {
            return ("429 Too Many Requests", String::from("{}"));
        }
        served_millis.push(now_millis);
        ("200 OK", fixture!("page_empty").to_owned())
    })
    .await
    .expect("a loopback server")
}

#[tokio::test]
async fn bug_one_pass_reads_every_history_list_within_the_indexers_budget() {
    let trongrid = metered_trongrid().await;
    let mut hosts = Hosts::start(&[]).await;
    hosts.pace_as_shipped();
    let stand_in = Endpoint::parse(ChainId::Tron, Transport::TronHttp, trongrid.url())
        .expect("a loopback url");
    hosts.local.insert(TRONGRID.to_owned(), stand_in);
    let adapter = hosts.adapter(hosts.configured(Vec::new()), None).await;

    let sink = FakeEventSink::new();
    let deadline = hosts.clock.deadline_in(Duration::from_secs(120));
    let progress = adapter.sync(deadline, &sink).await.expect("the pass completes");
    let asked: Vec<String> =
        trongrid.requests().iter().map(|request| request.path().to_owned()).collect();
    assert_eq!(history_reads(&asked).len(), 3, "each list once: {asked:?}");
    assert!(progress.is_history_complete, "no list was refused: {asked:?}");
}

#[tokio::test]
async fn a_key_lifts_the_interval_between_requests_to_the_indexer() {
    let trongrid = metered_trongrid().await;
    let mut hosts = Hosts::start(&[]).await;
    hosts.pace_as_shipped();
    let stand_in = Endpoint::parse(ChainId::Tron, Transport::TronHttp, trongrid.url())
        .expect("a loopback url");
    hosts.local.insert(TRONGRID.to_owned(), stand_in);
    let adapter = hosts.adapter(hosts.configured(Vec::new()), Some(KEY)).await;
    let started_millis = SystemClock.elapsed_millis();
    hosts.pass_events(&adapter).await;
    let elapsed_millis = SystemClock.elapsed_millis() - started_millis;
    assert!(elapsed_millis < 2_200, "{elapsed_millis}");
    let asked: Vec<String> =
        trongrid.requests().iter().map(|request| request.path().to_owned()).collect();
    assert_eq!(history_reads(&asked).len(), 3, "{asked:?}");
}
