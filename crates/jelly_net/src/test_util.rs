use std::collections::{HashMap, VecDeque};
use std::future::pending;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt as _, StreamExt as _};
use jelly_core::test_util::{FakeClock, MemoryPinStore};
use jelly_core::{ChainId, Clock, EndpointLabel, Transport};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;

use crate::connect::{Connect, Identity, IdentityCheck, NoIdentity};
use crate::dialer::Socket;
use crate::endpoint::Endpoint;
use crate::error::NetError;
use crate::http::{HttpClient, HttpConnector, HttpEndpoint};
use crate::network::Network;
use crate::pacer::PacerPolicy;
use crate::pool::Pool;
use crate::registry::ChainEntries;
use crate::runtime::NetRuntime;
use crate::ws::{WsClient, WsSockets};

const PIPE_CAPACITY_BYTES: usize = 65_536;

const URL: &str = "wss://ws.invalid";

pub fn direct_network(chains: ChainEntries) -> Arc<Network> {
    Network::start(Arc::new(FakeClock::default()), Arc::new(MemoryPinStore::new()), None, chains)
        .expect("a network with no proxy starts")
}

pub const fn overlap_dials<C: Send + Sync + 'static>(pool: &mut Pool<C>, delay: Duration) {
    pool.set_next_dial_delay(delay);
}

pub fn http_pool(
    chain: ChainId,
    transport: Transport,
    clock: Arc<dyn Clock>,
    urls: &[&str],
) -> Arc<Pool<HttpEndpoint>> {
    let endpoints = urls
        .iter()
        .map(|url| Endpoint::parse(chain, transport, url).expect("an endpoint url"))
        .collect();
    http_pool_over(chain, transport, clock, endpoints)
}

pub fn http_pool_over(
    chain: ChainId,
    transport: Transport,
    clock: Arc<dyn Clock>,
    endpoints: Vec<Endpoint>,
) -> Arc<Pool<HttpEndpoint>> {
    let http = HttpClient::new(None).expect("a client without a proxy builds");
    let connector = HttpConnector::new(http, Arc::new(NoIdentity));
    let runtime = NetRuntime::with_pacing(clock, PacerPolicy::UNTHROTTLED);
    Arc::new(runtime.pool(chain, transport, Arc::new(connector), endpoints))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsAnswer {
    Result(String),
    Error { code: i64, message: String },
    HangUp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsCall {
    pub method: String,
    pub params: String,
}

#[derive(Debug)]
struct State {
    label: EndpointLabel,
    queued: Mutex<HashMap<String, VecDeque<WsAnswer>>>,
    fallbacks: Mutex<HashMap<String, WsAnswer>>,
    pushes: broadcast::Sender<String>,
    /// True keeps the sockets open without reading them.
    hangups: broadcast::Sender<bool>,
    calls: Mutex<Vec<WsCall>>,
    sockets_opened: AtomicU64,
    /// The tasks hold the state weakly, so dropping the last handle aborts them.
    servers: Mutex<JoinSet<()>>,
}

#[derive(Debug, Clone)]
pub struct FakeWs {
    state: Arc<State>,
}

impl Default for FakeWs {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeWs {
    pub fn new() -> Self {
        let (pushes, _) = broadcast::channel(64);
        let (hangups, _) = broadcast::channel(4);
        Self {
            state: Arc::new(State {
                label: EndpointLabel::from_url(URL),
                queued: Mutex::new(HashMap::new()),
                fallbacks: Mutex::new(HashMap::new()),
                pushes,
                hangups,
                calls: Mutex::new(Vec::new()),
                sockets_opened: AtomicU64::new(0),
                servers: Mutex::new(JoinSet::new()),
            }),
        }
    }

    pub fn on(&self, method: &str, answer: WsAnswer) {
        self.state.queued.lock().entry(method.to_owned()).or_default().push_back(answer);
    }

    pub fn always(&self, method: &str, answer: WsAnswer) {
        self.state.fallbacks.lock().insert(method.to_owned(), answer);
    }

    pub fn push_notification(&self, method: &str, params: &str) {
        let line = format!(r#"{{"jsonrpc":"2.0","method":"{method}","params":{params}}}"#);
        let _ = self.state.pushes.send(line);
    }

    pub fn push_text(&self, text: &str) {
        let _ = self.state.pushes.send(text.to_owned());
    }

    pub fn hang_up_sockets(&self) {
        let _ = self.state.hangups.send(false);
    }

    pub fn stall_sockets(&self) {
        let _ = self.state.hangups.send(true);
    }

    pub fn calls(&self) -> Vec<WsCall> {
        self.state.calls.lock().clone()
    }

    pub fn calls_to(&self, method: &str) -> Vec<WsCall> {
        self.calls().into_iter().filter(|call| call.method == method).collect()
    }

    pub fn has_been_called(&self, method: &str) -> bool {
        self.state.calls.lock().iter().any(|call| call.method == method)
    }

    pub fn sockets_opened(&self) -> u64 {
        self.state.sockets_opened.load(Ordering::SeqCst)
    }

    pub async fn client(&self, clock: Arc<dyn Clock>) -> Result<WsClient, NetError> {
        WsClient::open(Box::new(FakeWsSockets { fake: self.clone() }), URL.to_owned(), clock).await
    }

    pub fn connector(
        &self,
        clock: Arc<dyn Clock>,
        check: Arc<dyn IdentityCheck<WsClient>>,
    ) -> FakeWsConnector {
        FakeWsConnector { fake: self.clone(), clock, check }
    }

    pub fn pool(
        &self,
        chain: ChainId,
        clock: Arc<dyn Clock>,
        check: Arc<dyn IdentityCheck<WsClient>>,
    ) -> Arc<Pool<WsClient>> {
        let runtime = NetRuntime::with_pacing(Arc::clone(&clock), PacerPolicy::UNTHROTTLED);
        let endpoint = Endpoint::parse(chain, Transport::WsJsonrpc, URL).expect("the fake's url");
        let connector = Arc::new(self.connector(clock, check));
        Arc::new(runtime.pool(chain, Transport::WsJsonrpc, connector, vec![endpoint]))
    }

    fn next_answer(&self, method: &str) -> WsAnswer {
        let queued = self.state.queued.lock().get_mut(method).and_then(VecDeque::pop_front);
        if let Some(answer) = queued {
            return answer;
        }
        let fallback = self.state.fallbacks.lock().get(method).cloned();
        fallback.unwrap_or_else(|| WsAnswer::Error {
            code: -32601,
            message: "unknown method".to_owned(),
        })
    }

    fn spawn_socket(&self) -> Box<dyn Socket> {
        self.state.sockets_opened.fetch_add(1, Ordering::SeqCst);
        let (client, server) = duplex(PIPE_CAPACITY_BYTES);
        let mut servers = self.state.servers.lock();
        while servers.try_join_next().is_some() {}
        servers.spawn(serve(Arc::downgrade(&self.state), server));
        Box::new(client)
    }

    fn respond(&self, text: &str) -> WsReply {
        let value: Value = serde_json::from_str(text).expect("the client sends json");
        let id = value.get("id").and_then(Value::as_u64).expect("every request has an id");
        let method = value.get("method").and_then(Value::as_str).expect("a method name");
        let params = value.get("params").expect("every request has params").to_string();
        self.state.calls.lock().push(WsCall { method: method.to_owned(), params });

        match self.next_answer(method) {
            WsAnswer::HangUp => WsReply::HangUp,
            WsAnswer::Result(json) => {
                WsReply::Now(format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{json}}}"#))
            }
            WsAnswer::Error { code, message } => {
                let quoted = serde_json::to_string(&message).expect("a string serializes");
                WsReply::Now(format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":{quoted}}}}}"#
                ))
            }
        }
    }
}

enum WsReply {
    Now(String),
    HangUp,
}

async fn serve(state: Weak<State>, stream: DuplexStream) {
    let Some((mut pushes, mut hangups)) =
        state.upgrade().map(|state| (state.pushes.subscribe(), state.hangups.subscribe()))
    else {
        return;
    };
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    loop {
        tokio::select! {
            is_stall = hangups.recv() => match is_stall {
                Ok(true) => pending().await,
                Ok(false) | Err(_) => return,
            },
            next = socket.next() => {
                let Some(Ok(message)) = next else { return };
                let text = match message {
                    Message::Text(text) => text,
                    Message::Close(_) => return,
                    Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {
                        continue;
                    }
                };
                let Some(fake) = state.upgrade().map(|state| FakeWs { state }) else { return };
                let reply = fake.respond(&text);
                drop(fake);
                match reply {
                    WsReply::HangUp => return,
                    WsReply::Now(reply) => {
                        if socket.send(Message::text(reply)).await.is_err() {
                            return;
                        }
                    }
                }
            }
            line = pushes.recv() => {
                match line {
                    Ok(line) => {
                        if socket.send(Message::text(line)).await.is_err() {
                            return;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
            }
        }
    }
}

#[derive(Debug)]
struct FakeWsSockets {
    fake: FakeWs,
}

#[async_trait]
impl WsSockets for FakeWsSockets {
    fn label(&self) -> &EndpointLabel {
        &self.fake.state.label
    }

    async fn open(&self) -> Result<Box<dyn Socket>, NetError> {
        Ok(self.fake.spawn_socket())
    }
}

#[derive(Debug, Clone)]
pub struct FakeWsConnector {
    fake: FakeWs,
    clock: Arc<dyn Clock>,
    check: Arc<dyn IdentityCheck<WsClient>>,
}

#[async_trait]
impl Connect<WsClient> for FakeWsConnector {
    async fn connect(&self, _endpoint: &Endpoint) -> Result<Arc<WsClient>, NetError> {
        Ok(Arc::new(self.fake.client(Arc::clone(&self.clock)).await?))
    }

    async fn identify(
        &self,
        endpoint: &Endpoint,
        connection: &WsClient,
    ) -> Result<Identity, NetError> {
        self.check.identify(endpoint, connection).await
    }
}

/// Byte at a time, so a TLS handshake after the head stays unread.
pub async fn read_head(stream: &mut TcpStream) -> io::Result<String> {
    let mut head: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await?;
        head.extend_from_slice(&byte);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedRequest {
    pub head: String,
    pub body: String,
}

impl ServedRequest {
    fn target(&self) -> &str {
        self.head.split(' ').nth(1).expect("the request line names a target")
    }

    pub fn path(&self) -> &str {
        let target = self.target();
        target.split_once('?').map_or(target, |(path, _)| path)
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        let (_, query) = self.target().split_once('?')?;
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(field, _)| *field == name)
            .map(|(_, value)| value)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.head
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }
}

#[derive(Debug)]
pub struct LoopbackHttp {
    url: String,
    requests: Arc<Mutex<Vec<ServedRequest>>>,
    _server: JoinSet<()>,
}

impl LoopbackHttp {
    pub async fn start<B: Into<Vec<u8>>>(
        reply: impl Fn(&ServedRequest) -> (&'static str, B) + Send + 'static,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&requests);
        let mut server = JoinSet::new();
        server.spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let read = async {
                    let mut request =
                        ServedRequest { head: read_head(&mut stream).await?, body: String::new() };
                    let length = request.header("content-length").map_or(0, |value| {
                        value.parse::<usize>().expect("a content length is a number")
                    });
                    let mut body = vec![0u8; length];
                    stream.read_exact(&mut body).await?;
                    request.body = String::from_utf8_lossy(&body).into_owned();
                    Ok::<ServedRequest, io::Error>(request)
                };
                let Ok(request) = read.await else { continue };
                let (status, body) = reply(&request);
                let body: Vec<u8> = body.into();
                kept.lock().push(request);
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n",
                    body.len()
                );
                if stream.write_all(&[head.as_bytes(), body.as_slice()].concat()).await.is_ok() {
                    let _ = stream.shutdown().await;
                }
            }
        });
        Ok(Self { url, requests, _server: server })
    }

    pub async fn json_rpc(
        answer: impl Fn(&str, &Value) -> Result<Value, (i64, &'static str)> + Send + 'static,
    ) -> io::Result<Self> {
        Self::start(move |request| {
            let respond = |call: &Value| {
                let method = call["method"].as_str().expect("a call names its method");
                let mut answered = json!({ "jsonrpc": "2.0", "id": call["id"] });
                match answer(method, &call["params"]) {
                    Ok(result) => answered["result"] = result,
                    Err((code, message)) => {
                        answered["error"] = json!({ "code": code, "message": message });
                    }
                }
                answered
            };
            let asked: Value = serde_json::from_str(&request.body).expect("a json-rpc request");
            let body: Value = asked
                .as_array()
                .map_or_else(|| respond(&asked), |calls| calls.iter().map(respond).collect());
            ("200 OK", body.to_string())
        })
        .await
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn requests(&self) -> Vec<ServedRequest> {
        self.requests.lock().clone()
    }
}
