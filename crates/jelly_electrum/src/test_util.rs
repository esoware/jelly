use std::collections::{BTreeMap, HashMap, VecDeque};
use std::mem::take;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use bitcoin::consensus::encode::serialize_hex;
use bitcoin::constants::genesis_block;
use bitcoin::{BlockHash, Network, Script, block};
use jelly_core::EndpointLabel;
use jelly_net::{Connect, Endpoint, Identity, NetError, Socket, WsSockets};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};
use tokio::task::JoinSet;

use crate::chain::ElectrumChain;
use crate::client::ElectrumClient;
use crate::error::ElectrumError;
use crate::frame::{LineReader, encode_line};
use crate::method::Method;
use crate::script_hash::ElectrumScriptHash;

const DEFAULT_SERVER_VERSION: &str = r#"["Fulcrum 1.12.0","1.6"]"#;
const DEFAULT_PIPE_CAPACITY_BYTES: usize = 65_536;
const READ_CHUNK_BYTES: usize = 4096;

pub fn bitcoin_genesis() -> BlockHash {
    genesis_block(Network::Bitcoin).block_hash()
}

pub fn bitcoin_chain() -> ElectrumChain {
    ElectrumChain { genesis: bitcoin_genesis(), checkpoint: None, is_merge_mined: false }
}

pub fn bitcoin_genesis_header() -> String {
    serialize_hex(&genesis_block(Network::Bitcoin).header)
}

pub fn foreign_genesis_header() -> String {
    serialize_hex(&foreign_header())
}

pub fn foreign_genesis() -> BlockHash {
    foreign_header().block_hash()
}

pub const ENDPOINT_URL: &str = "ssl://electrum.invalid:50002";

pub fn endpoint_label() -> EndpointLabel {
    EndpointLabel::new("ssl", "electrum.invalid", Some(50002))
}

pub fn script_hash(script: &Script) -> String {
    ElectrumScriptHash::of(script).to_string()
}

fn foreign_header() -> block::Header {
    let mut header = genesis_block(Network::Bitcoin).header;
    header.nonce = 7;
    header
}

/// The key of [`Answer::Keyed`] for any other first parameter.
pub const ANYTHING_ELSE: &str = "*";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Result(String),
    Each(Vec<String>),
    Keyed(BTreeMap<String, String>),
    Error {
        code: i64,
        message: String,
    },
    /// One error with a null id for the whole line, as Fulcrum sends to a batch past its limits.
    Unnamed {
        code: i64,
        message: String,
    },
    Deferred(String),
    Silence,
    HangUp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub method: Method,
    pub params: String,
}

#[derive(Debug)]
struct State {
    pipe_capacity_bytes: AtomicUsize,
    max_send_bytes: AtomicUsize,
    queued_answers: Mutex<HashMap<Method, VecDeque<Answer>>>,
    standing_answers: Mutex<HashMap<Method, Answer>>,
    pending_notifications: Mutex<Vec<String>>,
    calls: Mutex<Vec<Call>>,
    sockets_opened: AtomicU64,
    /// The tasks hold the state weakly, so dropping the last handle aborts them.
    servers: Mutex<JoinSet<()>>,
}

#[derive(Debug, Clone)]
pub struct FakeElectrum {
    state: Arc<State>,
}

impl Default for FakeElectrum {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeElectrum {
    pub fn new() -> Self {
        let standing_answers = HashMap::from([
            (Method::ServerVersion, Answer::Result(DEFAULT_SERVER_VERSION.to_owned())),
            (Method::Ping, Answer::Result("null".to_owned())),
            (Method::BlockHeader, Answer::Result(format!("\"{}\"", bitcoin_genesis_header()))),
        ]);
        Self {
            state: Arc::new(State {
                pipe_capacity_bytes: AtomicUsize::new(DEFAULT_PIPE_CAPACITY_BYTES),
                max_send_bytes: AtomicUsize::new(usize::MAX),
                queued_answers: Mutex::new(HashMap::new()),
                standing_answers: Mutex::new(standing_answers),
                pending_notifications: Mutex::new(Vec::new()),
                calls: Mutex::new(Vec::new()),
                sockets_opened: AtomicU64::new(0),
                servers: Mutex::new(JoinSet::new()),
            }),
        }
    }

    pub fn set_pipe_capacity(&self, bytes: usize) {
        self.state.pipe_capacity_bytes.store(bytes.max(1), Ordering::SeqCst);
    }

    pub fn set_max_send(&self, bytes: usize) {
        self.state.max_send_bytes.store(bytes, Ordering::SeqCst);
    }

    pub fn on(&self, method: Method, answer: Answer) {
        self.state.queued_answers.lock().entry(method).or_default().push_back(answer);
    }

    pub fn always(&self, method: Method, answer: Answer) {
        self.state.standing_answers.lock().insert(method, answer);
    }

    /// Queues the header rather than using `always`, since a sync pass asks for other
    /// heights through the same method.
    pub fn serves_bitcoin(&self) {
        let header = bitcoin_genesis_header();
        self.on(Method::BlockHeader, Answer::Result(format!("\"{header}\"")));
    }

    pub fn push_notification(&self, method: Method, params: &str) {
        let line =
            format!(r#"{{"jsonrpc":"2.0","method":"{}","params":{params}}}"#, method.as_str());
        self.state.pending_notifications.lock().push(line);
    }

    pub fn calls(&self) -> Vec<Call> {
        self.state.calls.lock().clone()
    }

    pub fn calls_to(&self, method: Method) -> Vec<Call> {
        self.calls().into_iter().filter(|call| call.method == method).collect()
    }

    pub fn has_been_called(&self, method: Method) -> bool {
        self.state.calls.lock().iter().any(|call| call.method == method)
    }

    pub fn forget_calls(&self) {
        self.state.calls.lock().clear();
    }

    pub fn sockets_opened(&self) -> u64 {
        self.state.sockets_opened.load(Ordering::SeqCst)
    }

    pub async fn client(&self) -> Result<ElectrumClient, ElectrumError> {
        self.client_expecting(bitcoin_chain()).await
    }

    pub async fn client_expecting(
        &self,
        chain: ElectrumChain,
    ) -> Result<ElectrumClient, ElectrumError> {
        ElectrumClient::open(self.source_for(endpoint_label()), chain).await
    }

    pub fn connector(&self, chain: ElectrumChain) -> FakeConnector {
        FakeConnector { fake: self.clone(), chain }
    }

    fn source_for(&self, endpoint: EndpointLabel) -> Box<dyn WsSockets> {
        Box::new(FakeSockets { fake: self.clone(), endpoint })
    }

    fn record(&self, method: Method, params: &str) {
        self.state.calls.lock().push(Call { method, params: params.to_owned() });
    }

    fn next_answer(&self, method: Method) -> Answer {
        let queued =
            self.state.queued_answers.lock().get_mut(&method).and_then(VecDeque::pop_front);
        if let Some(answer) = queued {
            return answer;
        }
        let standing = self.state.standing_answers.lock().get(&method).cloned();
        standing.unwrap_or_else(|| Answer::Error {
            code: -32601,
            message: format!("unknown method {method}"),
        })
    }

    fn take_notifications(&self) -> Vec<String> {
        take(&mut *self.state.pending_notifications.lock())
    }

    fn spawn_socket(&self) -> Box<dyn Socket> {
        let capacity_bytes = self.state.pipe_capacity_bytes.load(Ordering::SeqCst);
        self.state.sockets_opened.fetch_add(1, Ordering::SeqCst);
        let (client, server) = duplex(capacity_bytes);
        let mut servers = self.state.servers.lock();
        while servers.try_join_next().is_some() {}
        servers.spawn(serve(Arc::downgrade(&self.state), server));
        Box::new(client)
    }

    fn respond(&self, line: &[u8]) -> Reply {
        let value: Value = serde_json::from_slice(line).expect("the client sends json");
        let is_batch = value.is_array();
        let requests: Vec<&Value> = match value.as_array() {
            Some(items) => items.iter().collect(),
            None => vec![&value],
        };

        let mut ids = Vec::with_capacity(requests.len());
        let mut keys = Vec::with_capacity(requests.len());
        let mut method: Option<Method> = None;
        for request in &requests {
            ids.push(request.get("id").and_then(Value::as_u64).expect("every request has an id"));
            let params = request.get("params").expect("every request has params");
            keys.push(params.get(0).and_then(Value::as_str).map(str::to_owned));
            let name = request.get("method").and_then(Value::as_str).expect("a method name");
            let parsed = Method::parse(name).expect("the client sends only methods it knows");
            self.record(parsed, &params.to_string());
            method = method.or(Some(parsed));
        }

        let answer = self.next_answer(method.expect("a line carries at least one request"));
        if answer == Answer::HangUp {
            return Reply::HangUp;
        }
        if let Answer::Unnamed { code, ref message } = answer {
            return Reply::Now(failure(None, code, message));
        }
        let is_deferred = matches!(answer, Answer::Deferred(_));
        let Some(elements) = elements(&ids, &keys, &answer) else {
            return Reply::Nothing;
        };
        let text = if is_batch {
            let max_send_bytes = self.state.max_send_bytes.load(Ordering::SeqCst);
            format!("[{}]", within_max_send(elements, max_send_bytes).join(","))
        } else {
            match elements.into_iter().next() {
                Some((_, text)) => text,
                None => return Reply::Nothing,
            }
        };
        if is_deferred { Reply::Later(text) } else { Reply::Now(text) }
    }
}

#[derive(Debug, Clone)]
pub struct FakeConnector {
    fake: FakeElectrum,
    chain: ElectrumChain,
}

#[async_trait]
impl Connect<ElectrumClient> for FakeConnector {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<ElectrumClient>, NetError> {
        let sockets = self.fake.source_for(endpoint.label().clone());
        let client = ElectrumClient::open(sockets, self.chain).await?;
        Ok(Arc::new(client))
    }

    async fn identify(
        &self,
        _endpoint: &Endpoint,
        connection: &ElectrumClient,
    ) -> Result<Identity, NetError> {
        Ok(connection.verify_identity().await?)
    }
}

#[derive(Debug, Clone)]
struct FakeSockets {
    fake: FakeElectrum,
    endpoint: EndpointLabel,
}

#[async_trait]
impl WsSockets for FakeSockets {
    fn label(&self) -> &EndpointLabel {
        &self.endpoint
    }

    async fn open(&self) -> Result<Box<dyn Socket>, NetError> {
        Ok(self.fake.spawn_socket())
    }
}

enum Reply {
    Now(String),
    Later(String),
    HangUp,
    Nothing,
}

fn elements(ids: &[u64], keys: &[Option<String>], answer: &Answer) -> Option<Vec<(u64, String)>> {
    match *answer {
        Answer::Silence | Answer::HangUp | Answer::Unnamed { .. } => None,
        Answer::Result(ref json) | Answer::Deferred(ref json) => {
            Some(ids.iter().map(|id| (*id, success(*id, json))).collect())
        }
        Answer::Each(ref list) => {
            Some(ids.iter().zip(list.iter()).map(|(id, json)| (*id, success(*id, json))).collect())
        }
        Answer::Keyed(ref by_key) => Some(
            ids.iter()
                .zip(keys)
                .filter_map(|(id, key)| {
                    let json = by_key.get(key.as_ref()?).or_else(|| by_key.get(ANYTHING_ELSE))?;
                    Some((*id, success(*id, json)))
                })
                .collect(),
        ),
        Answer::Error { code, ref message } => {
            Some(ids.iter().map(|id| (*id, failure(Some(*id), code, message))).collect())
        }
    }
}

fn within_max_send(elements: Vec<(u64, String)>, max_send_bytes: usize) -> Vec<String> {
    let mut sent_bytes = 0;
    elements
        .into_iter()
        .map(|(id, text)| {
            sent_bytes += text.len();
            if sent_bytes <= max_send_bytes {
                return text;
            }
            failure(Some(id), -32600, &format!("response too large (over {max_send_bytes} bytes"))
        })
        .collect()
}

fn success(id: u64, json: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{json}}}"#)
}

fn failure(id: Option<u64>, code: i64, message: &str) -> String {
    let id = id.map_or_else(|| "null".to_owned(), |id| id.to_string());
    format!(
        r#"{{"jsonrpc":"2.0","id":{id},"error":{{"code":{code},"message":{}}}}}"#,
        serde_json::to_string(message).expect("a string serializes")
    )
}

async fn serve(state: Weak<State>, mut stream: DuplexStream) {
    let mut lines = LineReader::new(usize::MAX);
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    let mut held: Option<String> = None;

    loop {
        let read_bytes = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read_bytes) => read_bytes,
        };
        lines.extend(&chunk[..read_bytes]);

        while let Some(line) = lines.take_line() {
            let Some(fake) = state.upgrade().map(|state| FakeElectrum { state }) else { return };
            let mut replies: Vec<String> = Vec::new();
            match fake.respond(&line) {
                Reply::Nothing => {}
                Reply::HangUp => return,
                Reply::Now(text) => {
                    replies.push(text);
                    if let Some(text) = held.take() {
                        replies.push(text);
                    }
                }
                Reply::Later(text) => held = Some(text),
            }
            replies.extend(fake.take_notifications());
            drop(fake);
            for text in replies {
                if stream.write_all(&encode_line(&text)).await.is_err()
                    || stream.flush().await.is_err()
                {
                    return;
                }
            }
        }
    }
}
