use std::collections::HashMap;
use std::future::pending;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{ChainId, FailureKind, Transport, test_util::FakeClock};
use jelly_net::{
    Connect, Endpoint, HealthTracker, Identity, NetError, NetRuntime, NoIdentity, Outcome,
    PacerPolicy, Pool, WsConnector,
    test_util::{direct_network, read_head},
};
use parking_lot::Mutex;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::sleep;

pub(crate) const ENDPOINT_A: &str = "https://a.example";
pub(crate) const ENDPOINT_B: &str = "https://b.example";
pub(crate) const ENDPOINT_C: &str = "https://c.example";

pub(crate) const fn rotate(_: &NetError) -> Outcome {
    Outcome::Rotate
}

pub(crate) async fn loopback_server<F, Fut>(serve: F) -> io::Result<(SocketAddr, JoinHandle<()>)>
where
    F: Fn(TcpStream) -> Fut + Send + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((stream, _)) = listener.accept().await {
            connections.spawn(serve(stream));
        }
    });
    Ok((address, server))
}

pub(crate) async fn refused_handshake(
    address: impl FnOnce(SocketAddr) -> String,
    reply: &str,
) -> io::Result<(String, NetError)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let url = address(listener.local_addr()?);
    let network = direct_network(&[]);
    let dialer = network.ws_dialer().expect("a websocket dialer");
    let connector = WsConnector::new(dialer, Arc::clone(network.clock()), Arc::new(NoIdentity));
    let endpoint = Endpoint::parse(ChainId::Ethereum, Transport::WsJsonrpc, &url)
        .expect("a loopback websocket endpoint");

    let served = async {
        let (mut stream, _) = listener.accept().await?;
        let head = read_head(&mut stream).await?;
        stream.write_all(reply.as_bytes()).await?;
        Ok::<String, io::Error>(head)
    };
    let (head, connected) = tokio::join!(served, connector.connect(&endpoint));
    Ok((head?, connected.expect_err("the server refuses the upgrade")))
}

#[derive(Debug)]
pub(crate) struct FakeConnection {
    pub(crate) url: String,
}

#[derive(Debug, Default)]
pub(crate) struct FakeConnector {
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) connects: Mutex<Vec<String>>,
    pub(crate) identity_checks: Mutex<Vec<String>>,
    pub(crate) refused_urls: Mutex<Vec<String>>,
    pub(crate) wrong_network_urls: Mutex<Vec<String>>,
    pub(crate) advance_on_connect: Mutex<Duration>,
    pub(crate) silent_identity_urls: Mutex<Vec<String>>,
    pub(crate) silent_connect_urls: Mutex<Vec<String>>,
    pub(crate) connect_delays: Mutex<HashMap<String, Duration>>,
}

#[async_trait]
impl Connect<FakeConnection> for FakeConnector {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<FakeConnection>, NetError> {
        let url = endpoint.url().to_owned();
        self.connects.lock().push(url.clone());
        self.clock.advance(*self.advance_on_connect.lock());
        if self.silent_connect_urls.lock().contains(&url) {
            pending::<()>().await;
        }
        let delay = self.connect_delays.lock().get(&url).copied();
        if let Some(delay) = delay {
            sleep(delay).await;
        }
        if self.refused_urls.lock().contains(&url) {
            return Err(NetError::endpoint(
                endpoint.label(),
                FailureKind::Connect,
                io::Error::other("refused"),
            ));
        }
        Ok(Arc::new(FakeConnection { url }))
    }

    async fn identify(
        &self,
        endpoint: &Endpoint,
        _connection: &FakeConnection,
    ) -> Result<Identity, NetError> {
        let url = endpoint.url().to_owned();
        self.identity_checks.lock().push(url.clone());
        if self.silent_identity_urls.lock().contains(&url) {
            pending::<()>().await;
        }
        if self.wrong_network_urls.lock().contains(&url) {
            return Ok(Identity::Mismatch { expected: "1".to_owned(), found: "56".to_owned() });
        }
        Ok(Identity::confirmed("chain id 1"))
    }
}

#[derive(Debug)]
pub(crate) struct Harness {
    pub(crate) runtime: Arc<NetRuntime>,
    pub(crate) connector: Arc<FakeConnector>,
    pub(crate) pool: Pool<FakeConnection>,
}

impl Harness {
    pub(crate) fn health(&self) -> &HealthTracker {
        self.runtime.health()
    }

    pub(crate) fn pool_over(&self, endpoints: Vec<Endpoint>) -> Pool<FakeConnection> {
        self.runtime.pool(
            ChainId::Ethereum,
            Transport::HttpJsonrpc,
            Arc::<FakeConnector>::clone(&self.connector),
            endpoints,
        )
    }
}

pub(crate) fn endpoint(url: &str) -> Result<Endpoint, NetError> {
    Endpoint::parse(ChainId::Ethereum, Transport::HttpJsonrpc, url)
}

pub(crate) fn harness(urls: &[&str]) -> Harness {
    harness_with(urls, PacerPolicy::UNTHROTTLED)
}

pub(crate) fn harness_with(urls: &[&str], pacing: PacerPolicy) -> Harness {
    let clock = Arc::new(FakeClock::default());
    let runtime = NetRuntime::with_pacing(Arc::<FakeClock>::clone(&clock), pacing);
    let connector = Arc::new(FakeConnector { clock, ..FakeConnector::default() });
    let endpoints = urls.iter().map(|url| endpoint(url).expect("a canonical url")).collect();
    let pool = runtime.pool(
        ChainId::Ethereum,
        Transport::HttpJsonrpc,
        Arc::<FakeConnector>::clone(&connector),
        endpoints,
    );
    Harness { runtime, connector, pool }
}

/// The score of an endpoint nobody has tried, and what these outcomes make of it.
pub(crate) const UNTRIED: u16 = 750;
pub(crate) const ONE_ANSWER: u16 = 825;
pub(crate) const ONE_FAILURE: u16 = 525;
pub(crate) const TWO_FAILURES: u16 = 368;
