use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use jelly_core::EndpointLabel;
use jelly_net::{JsonRpcBatch, JsonRpcError, JsonRpcRequest, NetError, Socket};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
    split,
};
use tokio::join;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::error::ElectrumError;
use crate::frame::{Frame, Message, TERMINATOR, encode_line, parse_frame};
use crate::method::Method;

const TARGET: &str = "jelly::electrum::rpc_socket";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const READ_CHUNK_BYTES: usize = 65_536;
const QUEUE_DEPTH: usize = 32;
const MAX_LINE_BYTES: u64 = 32 * 1024 * 1024;
/// Blockstream's electrs closes the socket on a larger batch.
pub const MAX_BATCH: usize = 20;
/// What `ElectrumX`, Blockstream's electrs, and Fulcrum answer to a batch that is too large.
///
/// aiorpcx counts a whole batch against `ElectrumX`'s `MAX_SEND`, so every element past the
/// running total gets the error.
const OVERSIZED_ANSWERS: [&str; 3] =
    ["response too large", "response line exceeds max_response_bytes", "Batch limit exceeded"];
/// aiorpcX, under `ElectrumX`, answers with this before a request reaches its handler. Its
/// `SERVER_BUSY`, -102, can come after the handler started.
const EXCESSIVE_RESOURCE_USAGE: i64 = -101;

pub(crate) struct RpcSocket {
    inner: Arc<Inner>,
    outgoing: mpsc::Sender<Vec<u8>>,
    next_id: AtomicU64,
    batches_at_once: AtomicUsize,
    _tasks: JoinSet<()>,
}

impl RpcSocket {
    pub(crate) fn open(socket: Box<dyn Socket>, endpoint: EndpointLabel) -> Self {
        let (outgoing, queue) = mpsc::channel(QUEUE_DEPTH);
        let inner = Arc::new(Inner::new(endpoint));
        let (reader, writer) = split(socket);
        let mut tasks = JoinSet::new();
        tasks.spawn(read_loop(reader, Arc::clone(&inner)));
        tasks.spawn(write_loop(writer, queue, Arc::clone(&inner)));
        // At 50 outstanding requests for a transaction, Fulcrum by default stops reading the socket
        // for 200 ms.
        let batches_at_once = AtomicUsize::new(2);
        Self { inner, outgoing, next_id: AtomicU64::new(1), batches_at_once, _tasks: tasks }
    }

    pub(crate) fn send_one_batch_at_a_time(&self) {
        self.batches_at_once.store(1, Ordering::Relaxed);
    }

    pub(crate) fn label(&self) -> &EndpointLabel {
        &self.inner.endpoint
    }

    pub(crate) fn is_live(&self) -> bool {
        self.inner.is_live.load(Ordering::Acquire)
    }

    /// Also bumped on retirement, so a waiter wakes and sees the socket is dead.
    pub(crate) fn notices(&self) -> watch::Receiver<u64> {
        self.inner.notices.subscribe()
    }

    pub(crate) async fn call<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: Method,
        params: &P,
    ) -> Result<T, ElectrumError> {
        let id = self.next_id();
        let request = JsonRpcRequest::new(id, method.as_str(), params)?;
        let raws = self.dispatch(method, id, vec![id], encode_line(request.as_str())).await?;
        let raw = raws.into_iter().next().expect("a group of one id answers with one result")?;
        decode(self.label(), method, &raw)
    }

    pub(crate) async fn call_many<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: Method,
        params: &[P],
    ) -> Result<Vec<T>, ElectrumError> {
        self.call_each(method, params).await?.into_iter().collect()
    }

    pub(crate) async fn call_each<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: Method,
        params: &[P],
    ) -> Result<Vec<Result<T, ElectrumError>>, ElectrumError> {
        let mut results = Vec::with_capacity(params.len());
        for pair in params.chunks(self.batches_at_once.load(Ordering::Relaxed) * MAX_BATCH) {
            let (first, second) = pair.split_at(pair.len().min(MAX_BATCH));
            let (first, second) = join!(self.answers(method, first), self.answers(method, second));
            for answer in first?.into_iter().chain(second?) {
                match answer {
                    Err(error) if !matches!(error, ElectrumError::Rpc { .. }) => return Err(error),
                    answer => results.push(answer),
                }
            }
        }
        Ok(results)
    }

    async fn answers<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: Method,
        params: &[P],
    ) -> Result<Vec<Result<T, ElectrumError>>, ElectrumError> {
        let mut answers: BTreeMap<usize, Result<T, ElectrumError>> = BTreeMap::new();
        let mut batches: Vec<Vec<usize>> = vec![(0..params.len()).collect()];
        while let Some(batch) = batches.pop() {
            let asked: Vec<&P> = batch.iter().map(|&index| &params[index]).collect();
            let mut oversized = Vec::new();
            for (&index, answer) in batch.iter().zip(self.batch(method, &asked).await?) {
                if batch.len() > 1 && answer.as_ref().is_err_and(is_oversized) {
                    oversized.push(index);
                } else {
                    let decoded = answer.and_then(|raw| decode(self.label(), method, &raw));
                    answers.insert(index, decoded);
                }
            }
            let half = oversized.len().div_ceil(2).max(1);
            batches.extend(oversized.chunks(half).map(<[usize]>::to_vec));
        }
        Ok(answers.into_values().collect())
    }

    async fn batch<P: Serialize + Sync>(&self, method: Method, params: &[P]) -> Answers {
        let mut ids = Vec::with_capacity(params.len());
        let mut requests = Vec::with_capacity(params.len());
        for entry in params {
            let id = self.next_id();
            requests.push(JsonRpcRequest::new(id, method.as_str(), entry)?);
            ids.push(id);
        }
        let Some(group_id) = ids.first().copied() else { return Ok(Vec::new()) };
        let body = JsonRpcBatch::new(&requests);
        self.dispatch(method, group_id, ids, encode_line(body.as_str())).await
    }

    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Registers before sending so no reply arrives with nowhere to go. A timeout retires
    /// the socket, since a half-answered connection can't be reused.
    async fn dispatch(
        &self,
        method: Method,
        group_id: u64,
        ids: Vec<u64>,
        line: Vec<u8>,
    ) -> Answers {
        let wait = self.inner.register(method, group_id, ids)?;
        if self.outgoing.send(line).await.is_err() {
            return Err(ElectrumError::closed(self.label()));
        }
        match timeout(REQUEST_TIMEOUT, wait).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => Err(ElectrumError::closed(self.label())),
            Err(_) => {
                self.inner.retire(RetireReason::Gone);
                Err(ElectrumError::timed_out(self.label(), method, REQUEST_TIMEOUT))
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum RetireReason {
    Gone,
    Malformed,
    Oversize,
}

impl RetireReason {
    fn error(self, endpoint: &EndpointLabel, method: Method) -> ElectrumError {
        match self {
            Self::Gone => ElectrumError::closed(endpoint),
            Self::Malformed => ElectrumError::protocol(
                endpoint,
                method,
                "the server sent a line that is not json-rpc",
            ),
            Self::Oversize => ElectrumError::protocol(
                endpoint,
                method,
                "the server sent a line past the frame limit",
            ),
        }
    }
}

type Answer = Result<Box<RawValue>, ElectrumError>;
type Answers = Result<Vec<Answer>, ElectrumError>;

struct Inner {
    endpoint: EndpointLabel,
    is_live: AtomicBool,
    pending: Mutex<Pending>,
    notices: watch::Sender<u64>,
}

impl Inner {
    fn new(endpoint: EndpointLabel) -> Self {
        let (notices, _) = watch::channel(0u64);
        Self { endpoint, is_live: AtomicBool::new(true), pending: Mutex::default(), notices }
    }

    fn register(
        &self,
        method: Method,
        group_id: u64,
        ids: Vec<u64>,
    ) -> Result<oneshot::Receiver<Answers>, ElectrumError> {
        let mut pending = self.pending.lock();
        // `retire` clears the flag before taking the lock, so a group is either refused
        // here or drained there.
        if !self.is_live.load(Ordering::Acquire) {
            return Err(ElectrumError::closed(&self.endpoint));
        }
        let (reply, wait) = oneshot::channel();
        for (slot, id) in ids.iter().enumerate() {
            pending.routes.insert(*id, Route { group_id, slot });
        }
        let remaining = ids.len();
        let slots = ids.iter().map(|_| None).collect();
        pending.groups.insert(group_id, Group { method, ids, slots, remaining, reply });
        Ok(wait)
    }

    fn retire(&self, reason: RetireReason) {
        if !self.is_live.swap(false, Ordering::AcqRel) {
            return;
        }
        let mut pending = self.pending.lock();
        pending.routes.clear();
        while let Some((_, group)) = pending.groups.pop_first() {
            let _ = group.reply.send(Err(reason.error(&self.endpoint, group.method)));
        }
        drop(pending);
        self.notices.send_modify(|count| *count += 1);
    }

    fn deliver(&self, line: &[u8]) -> Result<(), RetireReason> {
        match parse_frame(line) {
            Err(_) => Err(RetireReason::Malformed),
            Ok(Frame::Single(message)) => self.deliver_single(message),
            Ok(Frame::Batch(messages)) => self.deliver_batch(messages),
        }
    }

    fn deliver_single(&self, message: Message) -> Result<(), RetireReason> {
        let Some(id) = message.id else {
            if let Some(error) = message.error {
                return self.pending.lock().refuse_unnamed(&self.endpoint, &error);
            }
            // A push's content is ignored, since the sync it wakes re-fetches everything.
            self.notices.send_modify(|count| *count += 1);
            return Ok(());
        };
        let mut pending = self.pending.lock();
        // A late answer whose caller gave up.
        let Some(route) = pending.routes.get(&id).copied() else { return Ok(()) };
        pending.apply(&self.endpoint, route, message)
    }

    fn deliver_batch(&self, messages: Vec<Message>) -> Result<(), RetireReason> {
        let Some(first) = messages.first().and_then(|message| message.id) else {
            return Err(RetireReason::Malformed);
        };
        let mut pending = self.pending.lock();
        let Some(route) = pending.routes.get(&first).copied() else {
            return Err(RetireReason::Malformed);
        };
        let group = &pending.groups[&route.group_id];
        let (method, requested) = (group.method, group.ids.len());
        // Fail a short batch now rather than at the timeout.
        if messages.len() != requested {
            let failure = ElectrumError::BatchLength {
                endpoint: self.endpoint.clone(),
                method,
                requested,
                received: messages.len(),
            };
            pending.finish(route.group_id, Err(failure));
            return Ok(());
        }
        for message in messages {
            let Some(id) = message.id else { return Err(RetireReason::Malformed) };
            let Some(element) = pending.routes.get(&id).copied() else {
                return Err(RetireReason::Malformed);
            };
            if element.group_id != route.group_id {
                return Err(RetireReason::Malformed);
            }
            pending.apply(&self.endpoint, element, message)?;
            if !pending.groups.contains_key(&route.group_id) {
                return Ok(());
            }
        }
        Err(RetireReason::Malformed)
    }
}

#[derive(Default)]
struct Pending {
    groups: BTreeMap<u64, Group>,
    routes: HashMap<u64, Route>,
}

impl Pending {
    fn apply(
        &mut self,
        endpoint: &EndpointLabel,
        route: Route,
        message: Message,
    ) -> Result<(), RetireReason> {
        let group = self.groups.get_mut(&route.group_id).expect("a routed id has its group");
        let answer = match (message.error, message.result) {
            (Some(error), _) => Err(refusal(endpoint, group.method, &error)),
            (None, Some(result)) => Ok(result),
            (None, None) => return Err(RetireReason::Malformed),
        };
        if group.fill(route.slot, answer)
            && let Some(group) = self.take(route.group_id)
        {
            let _ = group.reply.send(Ok(group.slots.into_iter().flatten().collect()));
        }
        Ok(())
    }

    /// Fulcrum refuses a whole batch with a null id, but a single request with its own id.
    fn refuse_unnamed(
        &mut self,
        endpoint: &EndpointLabel,
        error: &JsonRpcError,
    ) -> Result<(), RetireReason> {
        let has_batch = self.groups.values().any(|group| group.ids.len() > 1);
        let mut candidates = self
            .groups
            .iter()
            .filter(|(_, group)| !has_batch || group.ids.len() > 1)
            .map(|(group_id, _)| *group_id);
        match (candidates.next(), candidates.next()) {
            (None, _) => Ok(()),
            (Some(group_id), None) => {
                let Group { method, ref ids, .. } = self.groups[&group_id];
                let answers = ids.iter().map(|_| Err(refusal(endpoint, method, error))).collect();
                self.finish(group_id, Ok(answers));
                Ok(())
            }
            (Some(_), Some(_)) => Err(RetireReason::Gone),
        }
    }

    fn finish(&mut self, group_id: u64, outcome: Answers) {
        if let Some(group) = self.take(group_id) {
            let _ = group.reply.send(outcome);
        }
    }

    fn take(&mut self, group_id: u64) -> Option<Group> {
        let group = self.groups.remove(&group_id)?;
        for id in &group.ids {
            self.routes.remove(id);
        }
        Some(group)
    }
}

struct Group {
    method: Method,
    ids: Vec<u64>,
    slots: Vec<Option<Answer>>,
    remaining: usize,
    reply: oneshot::Sender<Answers>,
}

impl Group {
    fn fill(&mut self, slot: usize, answer: Answer) -> bool {
        let entry = &mut self.slots[slot];
        if entry.is_none() {
            *entry = Some(answer);
            self.remaining -= 1;
        }
        self.remaining == 0
    }
}

#[derive(Debug, Clone, Copy)]
struct Route {
    group_id: u64,
    slot: usize,
}

fn refusal(endpoint: &EndpointLabel, method: Method, error: &JsonRpcError) -> ElectrumError {
    if error.code() == EXCESSIVE_RESOURCE_USAGE {
        return NetError::rate_limited(endpoint).into();
    }
    ElectrumError::Rpc {
        endpoint: endpoint.clone(),
        method,
        code: error.code(),
        message: error.message().to_owned(),
    }
}

fn is_oversized(error: &ElectrumError) -> bool {
    matches!(error, ElectrumError::Rpc { message, .. }
        if OVERSIZED_ANSWERS.iter().any(|start| message.starts_with(start)))
}

fn decode<T: DeserializeOwned>(
    endpoint: &EndpointLabel,
    method: Method,
    raw: &RawValue,
) -> Result<T, ElectrumError> {
    serde_json::from_str(raw.get()).map_err(|source| {
        // serde's message quotes the answer, so log only the position.
        tracing::debug!(
            target: TARGET,
            endpoint = %endpoint,
            method = method.as_str(),
            line = source.line(),
            column = source.column(),
            "an answer does not parse"
        );
        ElectrumError::protocol(endpoint, method, "the result is not the shape that was asked for")
    })
}

async fn read_loop<R: AsyncRead + Unpin>(reader: R, inner: Arc<Inner>) {
    let reason = read_frames(reader, &inner).await;
    inner.retire(reason);
}

async fn read_frames<R: AsyncRead + Unpin>(reader: R, inner: &Inner) -> RetireReason {
    let mut reader = BufReader::with_capacity(READ_CHUNK_BYTES, reader);
    loop {
        let mut line = Vec::new();
        let mut limited = (&mut reader).take(MAX_LINE_BYTES);
        if limited.read_until(TERMINATOR, &mut line).await.is_err() {
            return RetireReason::Gone;
        }
        if !line.ends_with(&[TERMINATOR]) {
            let is_cut = limited.limit() == 0;
            return if is_cut { RetireReason::Oversize } else { RetireReason::Gone };
        }
        if let Err(reason) = inner.deliver(&line) {
            return reason;
        }
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut queue: mpsc::Receiver<Vec<u8>>,
    inner: Arc<Inner>,
) {
    while let Some(line) = queue.recv().await {
        if writer.write_all(&line).await.is_err() || writer.flush().await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
    inner.retire(RetireReason::Gone);
}

#[cfg(test)]
mod tests {
    use tokio::io::repeat;

    use super::*;

    #[tokio::test]
    async fn a_line_without_an_end_retires_the_socket_before_it_fills_the_memory() {
        let inner = Inner::new(EndpointLabel::new("ssl", "electrum.invalid", Some(50002)));
        let reason = read_frames(repeat(b' '), &inner).await;
        assert!(matches!(reason, RetireReason::Oversize));
        let reason = read_frames(&b"{\"id\":1}\r\n{\"id\""[..], &inner).await;
        assert!(matches!(reason, RetireReason::Gone), "the socket ended in the second line");
    }

    #[test]
    fn a_full_batch_with_duplicate_or_unknown_ids_fails_without_waiting() {
        for line in [
            r#"[{"id":1,"result":[]},{"id":1,"result":[]}]"#,
            r#"[{"id":1,"result":[]},{"id":3,"result":[]}]"#,
            r#"[{"id":3,"result":[]},{"id":2,"result":[]}]"#,
            r#"[{"id":3,"result":[]},{"id":4,"result":[]}]"#,
        ] {
            let inner = Inner::new(EndpointLabel::new("ssl", "electrum.invalid", Some(50002)));
            let mut wait = inner.register(Method::ListUnspent, 1, vec![1, 2]).unwrap();

            let reason = inner.deliver(line.as_bytes()).expect_err("the batch is malformed");
            inner.retire(reason);

            assert!(matches!(
                wait.try_recv(),
                Ok(Err(ElectrumError::Protocol { method: Method::ListUnspent, .. }))
            ));
        }
    }

    /// Fulcrum's whole answer to a batch past its per-IP limits.
    #[test]
    fn an_error_with_a_null_id_is_never_blamed_on_a_request_it_may_not_mean() {
        let line =
            r#"{"error":{"code":4,"message":"Batch limit exceeded"},"id":null,"jsonrpc":"2.0"}"#;
        let inner = Inner::new(EndpointLabel::new("ssl", "electrum.invalid", Some(50002)));
        let mut broadcast = inner.register(Method::Broadcast, 1, vec![1]).unwrap();
        let mut batch = inner.register(Method::GetTransaction, 2, vec![2, 3]).unwrap();
        inner.deliver(line.as_bytes()).expect("only the batch can be meant");
        let answers = batch.try_recv().expect("the batch is refused at once").expect("answers");
        assert!(matches!(
            answers.as_slice(),
            [Err(ElectrumError::Rpc { code: 4, .. }), Err(ElectrumError::Rpc { code: 4, .. })]
        ));
        broadcast.try_recv().expect_err("the broadcast is still waiting");

        let _first = inner.register(Method::GetHistory, 4, vec![4, 5]).unwrap();
        let _second = inner.register(Method::ListUnspent, 6, vec![6, 7]).unwrap();
        inner.deliver(line.as_bytes()).expect_err("either batch can be meant");
    }

    #[test]
    fn a_request_from_the_server_is_ignored_unless_it_takes_the_id_of_a_call() {
        let request =
            |id: u64| format!(r#"{{"id":{id},"method":"blockchain.block.header","params":[999]}}"#);
        let inner = Inner::new(EndpointLabel::new("ssl", "electrum.invalid", Some(50002)));
        let mut call = inner.register(Method::GetHistory, 1, vec![1]).unwrap();
        inner.deliver(request(9).as_bytes()).expect("nobody waits for it");
        call.try_recv().expect_err("the call is still waiting");
        inner.deliver(request(1).as_bytes()).expect_err("it has neither a result nor an error");
    }
}
