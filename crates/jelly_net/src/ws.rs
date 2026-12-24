use std::collections::BTreeMap;
use std::fmt;
use std::mem::take;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt as _, StreamExt as _};
use jelly_core::{Clock, EndpointLabel, FailureKind, duration_millis};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{self, Bytes, Message};
use url::Url;

use crate::connect::{Connect, Identity, IdentityCheck};
use crate::credentials::Credentials;
use crate::dialer::{Dialer, Socket};
use crate::endpoint::{Endpoint, UrlRejection};
use crate::error::NetError;
use crate::jsonrpc::{JsonRpcRequest, JsonRpcResponse, decode_result, envelope_result};
use crate::pool::{Outcome, Pool};
use crate::retry_after::RetryAfter;

const TARGET: &str = "jelly::net::ws";

const WATCH_RETRY: Duration = Duration::from_secs(5);

const QUEUE_DEPTH: usize = 32;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const KEEPALIVE: Duration = Duration::from_secs(30);
const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

#[async_trait]
pub(crate) trait WsSockets: Send + Sync + fmt::Debug {
    fn label(&self) -> &EndpointLabel;

    fn url(&self) -> &str;

    async fn open(&self) -> Result<Box<dyn Socket>, NetError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsSubscription {
    method: String,
    params: serde_json::Value,
}

impl WsSubscription {
    pub fn new(method: impl Into<String>, params: serde_json::Value) -> Self {
        Self { method: method.into(), params }
    }
}

/// Pushes are counted, never read. A push only wakes sync, so a bad backend can cause
/// spurious wakes but never supply wallet data.
pub struct WsClient {
    sockets: Box<dyn WsSockets>,
    clock: Arc<dyn Clock>,
    connection: AsyncMutex<Option<Arc<WsConnection>>>,
    watching: AsyncMutex<Option<WatchState>>,
    notice_wait: AsyncMutex<()>,
    sockets_opened: AtomicU64,
}

struct WatchState {
    connection: Arc<WsConnection>,
    registered: Vec<WsSubscription>,
    seen: u64,
    last_wake_millis: u64,
    is_fresh: bool,
}

impl fmt::Debug for WsClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsClient")
            .field("label", self.label())
            .field("sockets_opened", &self.sockets_opened.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl WsClient {
    pub(crate) async fn open(
        sockets: Box<dyn WsSockets>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, NetError> {
        let connection = WsConnection::open(sockets.as_ref()).await?;
        Ok(Self {
            sockets,
            clock,
            connection: AsyncMutex::new(Some(Arc::new(connection))),
            watching: AsyncMutex::new(None),
            notice_wait: AsyncMutex::new(()),
            sockets_opened: AtomicU64::new(1),
        })
    }

    pub fn label(&self) -> &EndpointLabel {
        self.sockets.label()
    }

    pub async fn call<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<T, NetError> {
        let connection = self.connection().await?;
        let raw = connection.call(method, params).await?;
        decode_result(self.label(), &raw)
    }

    pub async fn register(&self, subscriptions: &[WsSubscription]) -> Result<(), NetError> {
        let connection = self.connection().await?;
        let mut guard = self.watching.lock().await;
        match guard.as_mut() {
            Some(state) if Arc::ptr_eq(&state.connection, &connection) => {
                for subscription in subscriptions {
                    if !state.registered.contains(subscription) {
                        connection.subscribe(subscription).await?;
                        state.registered.push(subscription.clone());
                    }
                }
            }
            _ => {
                let mut registered = Vec::with_capacity(subscriptions.len());
                for subscription in subscriptions {
                    connection.subscribe(subscription).await?;
                    registered.push(subscription.clone());
                }
                let seen = *connection.notices().borrow();
                let last_wake_millis = guard.as_ref().map_or(0, |state| state.last_wake_millis);
                *guard = Some(WatchState {
                    connection: Arc::clone(&connection),
                    registered,
                    seen,
                    last_wake_millis,
                    is_fresh: true,
                });
            }
        }
        Ok(())
    }

    /// Returns at once after a fresh registration, so sync covers the unwatched gap.
    /// Canceling keeps unread pushes for the next call.
    pub async fn wait_notice(&self, floor: Duration) -> Result<(), NetError> {
        let _waiting = self.notice_wait.lock().await;
        loop {
            let (connection, seen, is_fresh, last_wake_millis) = {
                let guard = self.watching.lock().await;
                let Some(state) = guard.as_ref() else {
                    return Err(NetError::protocol(
                        self.label(),
                        "nothing is registered to wait on",
                    ));
                };
                (Arc::clone(&state.connection), state.seen, state.is_fresh, state.last_wake_millis)
            };
            if !is_fresh {
                let mut notices = connection.notices();
                if *notices.borrow() == seen && notices.changed().await.is_err() {
                    return Err(closed(self.label()));
                }
            }

            let floor_millis = duration_millis(floor);
            let since_millis = self.clock.elapsed_millis() - last_wake_millis;
            if since_millis < floor_millis {
                sleep(Duration::from_millis(floor_millis - since_millis)).await;
            }

            let mut guard = self.watching.lock().await;
            let Some(state) = guard.as_mut() else {
                continue;
            };
            if !Arc::ptr_eq(&state.connection, &connection) {
                continue;
            }
            state.is_fresh = false;
            state.seen = *connection.notices().borrow();
            state.last_wake_millis = self.clock.elapsed_millis();
            return if connection.is_live() { Ok(()) } else { Err(closed(self.label())) };
        }
    }

    /// Holds the lock across the dial, so concurrent callers share one redial.
    async fn connection(&self) -> Result<Arc<WsConnection>, NetError> {
        let mut guard = self.connection.lock().await;
        if let Some(existing) = guard.as_ref()
            && existing.is_live()
        {
            return Ok(Arc::clone(existing));
        }
        *guard = None;
        let fresh = Arc::new(WsConnection::open(self.sockets.as_ref()).await?);
        self.sockets_opened.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(
            target: TARGET,
            endpoint = %self.label(),
            sockets = self.sockets_opened.load(Ordering::Relaxed),
            "websocket opened"
        );
        *guard = Some(Arc::clone(&fresh));
        Ok(fresh)
    }
}

impl Pool<WsClient> {
    pub async fn wait_push(
        &self,
        operation: &'static str,
        floor: Duration,
        subscriptions: impl Fn() -> Vec<WsSubscription> + Send,
    ) {
        loop {
            let current = subscriptions();
            let registered = self
                .call(operation, rotate_on_any_failure, |client| {
                    let current = current.clone();
                    async move {
                        client.register(&current).await?;
                        Ok(client)
                    }
                })
                .await;
            if let Ok(client) = registered
                && client.wait_notice(floor).await.is_ok()
            {
                return;
            }
            sleep(WATCH_RETRY).await;
        }
    }
}

const fn rotate_on_any_failure(_: &NetError) -> Outcome {
    Outcome::Rotate
}

fn closed(label: &EndpointLabel) -> NetError {
    NetError::protocol(label, "the websocket closed")
}

/// Reparsed because the canonical form drops an empty path's slash, which the request
/// target needs. tungstenite ignores userinfo, so it goes out as basic credentials.
fn handshake_request(label: &EndpointLabel, url: &str) -> Result<Request, NetError> {
    let mut parsed = Url::parse(url).map_err(|_| UrlRejection::Unparsable)?;
    let credentials = Credentials::of(&parsed);
    parsed.set_username("").expect("an endpoint has a host");
    parsed.set_password(None).expect("an endpoint has a host");

    let refused = |source| NetError::endpoint(label, FailureKind::Protocol, source);
    let mut request = parsed.as_str().into_client_request().map_err(refused)?;
    if let Some(credentials) = credentials {
        let mut value =
            HeaderValue::try_from(credentials.basic()).map_err(|source| refused(source.into()))?;
        value.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    Ok(request)
}

/// Drops the answer, whose `Location` header can repeat a keyed URL.
fn handshake_failure(label: &EndpointLabel, source: tungstenite::Error) -> NetError {
    let tungstenite::Error::Http(answer) = source else {
        return NetError::endpoint(label, FailureKind::Protocol, source);
    };
    if answer.status().is_success() {
        return NetError::protocol(label, "the server did not switch to a websocket");
    }
    NetError::refused(label.clone(), answer.status().as_u16(), RetryAfter::of(answer.headers()))
}

struct WsConnection {
    /// First, so a drop aborts both loops before closing `outgoing` could end the write loop
    /// with a close frame.
    _tasks: JoinSet<()>,
    inner: Arc<Inner>,
    outgoing: mpsc::Sender<Message>,
    next_id: AtomicU64,
}

impl fmt::Debug for WsConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsConnection")
            .field("label", &self.inner.label)
            .field("is_live", &self.is_live())
            .finish_non_exhaustive()
    }
}

type Ws = WebSocketStream<Box<dyn Socket>>;
type Answer = Result<Box<RawValue>, NetError>;

impl WsConnection {
    async fn open(sockets: &dyn WsSockets) -> Result<Self, NetError> {
        let label = sockets.label().clone();
        let request = handshake_request(&label, sockets.url())?;
        let io = sockets.open().await?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        let (stream, _response) =
            tokio_tungstenite::client_async_with_config(request, io, Some(config))
                .await
                .map_err(|source| handshake_failure(&label, source))?;
        let (sink, reader) = stream.split();

        let (outgoing, queue) = mpsc::channel(QUEUE_DEPTH);
        let (notices, _) = watch::channel(0u64);
        let inner = Arc::new(Inner {
            label,
            is_live: AtomicBool::new(true),
            waiters: Mutex::default(),
            notices,
        });
        let mut tasks = JoinSet::new();
        tasks.spawn(read_loop(reader, Arc::clone(&inner), outgoing.clone()));
        tasks.spawn(write_loop(sink, queue, Arc::clone(&inner)));
        Ok(Self { _tasks: tasks, inner, outgoing, next_id: AtomicU64::new(1) })
    }

    fn is_live(&self) -> bool {
        self.inner.is_live.load(Ordering::Acquire)
    }

    fn notices(&self) -> watch::Receiver<u64> {
        self.inner.notices.subscribe()
    }

    async fn subscribe(&self, subscription: &WsSubscription) -> Result<(), NetError> {
        self.call(&subscription.method, &subscription.params).await.map(drop)
    }

    /// Registers the waiter before sending, so a fast reply has somewhere to go.
    async fn call<P: Serialize + Sync>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<Box<RawValue>, NetError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = JsonRpcRequest::new(id, method, params)?;
        let wait = self.inner.register(id)?;
        if self.outgoing.send(Message::text(request.as_str())).await.is_err() {
            self.inner.abandon(id);
            return Err(closed(&self.inner.label));
        }
        match timeout(REQUEST_TIMEOUT, wait).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(closed(&self.inner.label)),
            Err(_) => {
                self.inner.abandon(id);
                self.inner.close();
                Err(NetError::timed_out(&self.inner.label, REQUEST_TIMEOUT))
            }
        }
    }
}

struct Inner {
    label: EndpointLabel,
    is_live: AtomicBool,
    /// `register` checks `is_live` under this lock and `close` drains it after clearing
    /// `is_live`, so no waiter lands after the drain.
    waiters: Mutex<BTreeMap<u64, oneshot::Sender<Answer>>>,
    notices: watch::Sender<u64>,
}

impl Inner {
    fn register(&self, id: u64) -> Result<oneshot::Receiver<Answer>, NetError> {
        let mut waiters = self.waiters.lock();
        if !self.is_live.load(Ordering::Acquire) {
            return Err(closed(&self.label));
        }
        let (reply, wait) = oneshot::channel();
        waiters.insert(id, reply);
        Ok(wait)
    }

    fn abandon(&self, id: u64) {
        self.waiters.lock().remove(&id);
    }

    fn close(&self) {
        if !self.is_live.swap(false, Ordering::AcqRel) {
            return;
        }
        let waiters = take(&mut *self.waiters.lock());
        for reply in waiters.into_values() {
            let _ = reply.send(Err(closed(&self.label)));
        }
        self.notices.send_modify(|count| *count += 1);
    }

    fn deliver(&self, bytes: &[u8]) -> bool {
        let Ok(envelope) = serde_json::from_slice::<JsonRpcResponse<Box<RawValue>>>(bytes) else {
            return false;
        };
        let Some(id) = envelope.id else {
            self.notices.send_modify(|count| *count += 1);
            return true;
        };
        let waiter = self.waiters.lock().remove(&id);
        if let Some(reply) = waiter {
            let _ = reply.send(envelope_result(&self.label, envelope));
        }
        true
    }
}

async fn read_loop(mut reader: SplitStream<Ws>, inner: Arc<Inner>, control: mpsc::Sender<Message>) {
    while let Some(next) = reader.next().await {
        let Ok(message) = next else { break };
        match message {
            Message::Text(text) => {
                if !inner.deliver(text.as_bytes()) {
                    break;
                }
            }
            Message::Binary(bytes) => {
                if !inner.deliver(&bytes) {
                    break;
                }
            }
            // A pong dropped on a full queue is fine, since the server pings again.
            Message::Ping(payload) => {
                let _ = control.try_send(Message::Pong(payload));
            }
            Message::Close(_) => break,
            Message::Pong(_) | Message::Frame(_) => {}
        }
    }
    inner.close();
}

async fn write_loop(
    mut sink: SplitSink<Ws, Message>,
    mut queue: mpsc::Receiver<Message>,
    inner: Arc<Inner>,
) {
    let mut keepalive = interval(KEEPALIVE);
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The first tick fires at once, and the handshake just proved the socket.
    keepalive.tick().await;
    loop {
        tokio::select! {
            outgoing = queue.recv() => match outgoing {
                Some(message) => {
                    if sink.send(message).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            _ = keepalive.tick() => {
                if sink.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = sink.close().await;
    inner.close();
}

#[derive(Debug)]
struct DialedSockets {
    dialer: Dialer,
    endpoint: Endpoint,
}

#[async_trait]
impl WsSockets for DialedSockets {
    fn label(&self) -> &EndpointLabel {
        self.endpoint.label()
    }

    fn url(&self) -> &str {
        self.endpoint.url()
    }

    async fn open(&self) -> Result<Box<dyn Socket>, NetError> {
        self.dialer.connect(&self.endpoint).await
    }
}

#[derive(Debug, Clone)]
pub struct WsConnector {
    dialer: Dialer,
    clock: Arc<dyn Clock>,
    check: Arc<dyn IdentityCheck<WsClient>>,
}

impl WsConnector {
    pub const fn new(
        dialer: Dialer,
        clock: Arc<dyn Clock>,
        check: Arc<dyn IdentityCheck<WsClient>>,
    ) -> Self {
        Self { dialer, clock, check }
    }
}

#[async_trait]
impl Connect<WsClient> for WsConnector {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<WsClient>, NetError> {
        let sockets =
            Box::new(DialedSockets { dialer: self.dialer.clone(), endpoint: endpoint.clone() });
        let client = WsClient::open(sockets, Arc::clone(&self.clock)).await?;
        Ok(Arc::new(client))
    }

    async fn identify(
        &self,
        endpoint: &Endpoint,
        connection: &WsClient,
    ) -> Result<Identity, NetError> {
        self.check.identify(endpoint, connection).await
    }
}
