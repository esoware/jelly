use std::collections::HashSet;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::EndpointLabel;
use jelly_net::{Connect, Endpoint, HttpClient, HttpRequest, Identity, NetError};
use monero_daemon_rpc::{HttpTransport, MoneroDaemon};
use monero_epee::{Epee, EpeeEntry, HEADER, VERSION};
use monero_interface::{
    EvaluateUnlocked, InterfaceError, ProvidesDecoys, ProvidesScannableBlocks, ScannableBlock,
    TransactionsError,
};
use monero_wallet::block::Block;
use monero_wallet::ed25519::Point;
use monero_wallet::io::VarInt;
use monero_wallet::transaction::Transaction;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::join;

use crate::broadcast::BroadcastReply;
use crate::error::MoneroError;
use crate::fee::{self, FeeLadder, MoneroPriority};
use crate::identity;
use crate::node::MemPool;
use crate::rpc::{
    FeeEstimateAnswer, Header, HeadersAnswer, HeldTransaction, InfoAnswer, PoolHashesAnswer,
    PoolStatsAnswer, SendRawAnswer, TipAnswer, TransactionsAnswer, hash_in,
};

const TARGET: &str = "jelly::monero::daemon";

/// What wallet2 passes.
const FEE_GRACE_BLOCKS: u32 = 10;

/// The library scales this for JSON and HTTP overhead.
const SMALL_ANSWER_BYTES: usize = 4096;

/// Room for as many as the wallet remembers.
const HEADERS_ANSWER_BYTES: usize = 262_144;

/// Room for any transaction monerod relays, which weighs at most 149400.
const TRANSACTION_ANSWER_BYTES: usize = 150_000;

/// monerod's `RESTRICTED_TRANSACTIONS_COUNT`, the most a restricted node takes in one
/// `get_transactions`.
const MAX_ASKED_TRANSACTIONS: usize = 100;

/// Two million outputs fit in three bytes, and no block holds as many.
const COUNT_BYTES: usize = 3;

#[derive(Debug, Clone)]
struct JellyTransport {
    client: HttpClient,
    endpoint: Endpoint,
    timeout: Duration,
    /// `monero-daemon-rpc` reports failures as an `InterfaceError`, which can't carry a
    /// [`NetError`], so the transport stashes the real one here.
    last_failure: Arc<Mutex<Option<NetError>>>,
}

impl JellyTransport {
    fn stash(&self, error: NetError) -> InterfaceError {
        let text = error.to_string();
        *self.last_failure.lock() = Some(error);
        InterfaceError::InterfaceError(text)
    }

    fn recover(&self, error: &InterfaceError) -> NetError {
        self.last_failure.lock().take().unwrap_or_else(|| {
            let label = self.endpoint.label();
            tracing::debug!(
                target: TARGET,
                endpoint = %label,
                %error,
                "the daemon library refused the answer"
            );
            NetError::protocol(label, "the daemon's answer cannot be used")
        })
    }
}

impl HttpTransport for JellyTransport {
    fn post(
        &self,
        route: &str,
        body: Vec<u8>,
        response_size_limit: Option<usize>,
    ) -> impl Send + Future<Output = Result<Vec<u8>, InterfaceError>> {
        async move {
            let answer = self.send(route, &body, response_size_limit).await;
            let mut answer = answer.map_err(|error| self.stash(error))?;
            if route == "get_blocks.bin" {
                let filled = self.fill_prunable_hashes(&mut answer, response_size_limit).await;
                filled.map_err(|error| self.stash(error))?;
            }
            Ok(answer)
        }
    }
}

impl JellyTransport {
    async fn send(
        &self,
        route: &str,
        body: &[u8],
        limit: Option<usize>,
    ) -> Result<Vec<u8>, NetError> {
        #[expect(
            clippy::case_sensitive_file_extension_comparisons,
            reason = "an rpc route, which monerod matches case-sensitively"
        )]
        let is_binary = route.ends_with(".bin");
        let content_type = if is_binary { "application/octet-stream" } else { "application/json" };
        let mut request = HttpRequest::post_bytes(content_type, body).with_timeout(self.timeout);
        if let Some(limit) = limit {
            request = request.with_max_bytes(limit);
        }
        self.client.send(&self.endpoint, route, request).await?.into_bytes()
    }

    /// Nodes of 2026 send zeros for each hash, which monero issue 10120 reports, and the library
    /// then asks for every block alone. So the hashes are asked for a hundred at a time and written
    /// into the answer. The library checks each one against the id of its transaction, and an answer
    /// that can't be filled in goes to it as it came.
    async fn fill_prunable_hashes(
        &self,
        answer: &mut [u8],
        limit: Option<usize>,
    ) -> Result<(), NetError> {
        let mut txids: Vec<[u8; 32]> = Vec::new();
        for at in ends_of(answer, b"\x05block\x0a") {
            // The low two bits of an epee length say how many bytes it takes.
            let blob = answer.get(at..).and_then(|rest| rest.get(1 << (rest.first()? & 3)..));
            let Some(Ok(block)) = blob.map(|mut blob| Block::read(&mut blob)) else {
                return Ok(());
            };
            txids.extend(&block.transactions);
        }
        let places = ends_of(answer, b"\x0dprunable_hash\x0a\x80");
        if places.len() != txids.len()
            || !places.iter().any(|&at| answer.get(at..at + 32) == Some(&[0; 32]))
        {
            return Ok(());
        }
        // All of them. A choice among them would tell the node something about the wallet.
        for (txids, places) in
            txids.chunks(MAX_ASKED_TRANSACTIONS).zip(places.chunks(MAX_ASKED_TRANSACTIONS))
        {
            let hashes: Vec<String> = txids.iter().map(hex::encode).collect();
            let asked = json!({ "txs_hashes": hashes, "prune": true }).to_string();
            let held = self.send("get_transactions", asked.as_bytes(), limit).await?;
            let held: TransactionsAnswer = serde_json::from_slice(&held).unwrap_or_default();
            for (&at, transaction) in places.iter().zip(&held.txs) {
                if let Some(hash) = hash_in(&transaction.prunable_hash) {
                    answer[at..at + 32].copy_from_slice(&hash);
                }
            }
        }
        Ok(())
    }
}

/// Where each `field` ends in an epee document.
fn ends_of(answer: &[u8], field: &[u8]) -> Vec<usize> {
    let windows = answer.windows(field.len()).enumerate();
    windows.filter(|(_, bytes)| *bytes == field).map(|(at, _)| at + field.len()).collect()
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct NodeTip {
    pub height: u64,
    pub is_synchronized: bool,
}

/// The URL can carry credentials, so `Debug` shows only the label.
pub(crate) struct DaemonEndpoint {
    daemon: MoneroDaemon<JellyTransport>,
    transport: JellyTransport,
}

impl fmt::Debug for DaemonEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonEndpoint").field("label", self.label()).finish_non_exhaustive()
    }
}

impl DaemonEndpoint {
    async fn open(
        client: HttpClient,
        endpoint: &Endpoint,
        timeout: Duration,
    ) -> Result<Self, NetError> {
        let transport = JellyTransport {
            client,
            endpoint: endpoint.clone(),
            timeout,
            last_failure: Arc::default(),
        };
        let daemon = MoneroDaemon::new(transport.clone())
            .await
            .map_err(|error| transport.recover(&error))?;
        Ok(Self { daemon, transport })
    }

    pub(crate) fn url(&self) -> &str {
        self.transport.endpoint.url()
    }

    pub(crate) const fn label(&self) -> &EndpointLabel {
        self.transport.endpoint.label()
    }

    /// monerod's `height` counts blocks, so its last block is one below.
    pub(crate) async fn tip(&self) -> Result<NodeTip, NetError> {
        let answer: TipAnswer = self.json_rpc("get_info", &json!({}), SMALL_ANSWER_BYTES).await?;
        let height =
            answer.height.checked_sub(1).filter(|_| answer.status == "OK").ok_or_else(|| {
                MoneroError::answer(self.label(), "the node reported no chain tip")
            })?;
        Ok(NodeTip { height, is_synchronized: answer.synchronized })
    }

    pub(crate) async fn scannable_blocks(
        &self,
        range: RangeInclusive<usize>,
    ) -> Result<Vec<ScannableBlock>, NetError> {
        let end = *range.end() as u64;
        let answer = ProvidesScannableBlocks::contiguous_scannable_blocks(&self.daemon, range);
        self.checked_at(end, answer.await).await
    }

    pub(crate) async fn block_hashes(
        &self,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<[u8; 32]>, NetError> {
        let headers = self.headers(range).await?;
        let hashes: Option<_> = headers.iter().map(|header| hash_in(&header.hash)).collect();
        hashes.ok_or_else(|| {
            MoneroError::answer(self.label(), "a block header names no block id").into()
        })
    }

    async fn headers(&self, range: RangeInclusive<u64>) -> Result<Vec<Header>, NetError> {
        let params = json!({ "start_height": range.start(), "end_height": range.end() });
        let answer: HeadersAnswer =
            self.json_rpc("get_block_headers_range", &params, HEADERS_ANSWER_BYTES).await?;
        if answer.status != "OK" {
            return Err(
                MoneroError::answer(self.label(), "the node reported no block headers").into()
            );
        }
        Ok(answer.headers)
    }

    /// What wallet2 asks for. The library's request takes eight bytes a block instead of one or
    /// two.
    pub(crate) async fn output_distribution(&self, height: u64) -> Result<Vec<u64>, NetError> {
        let request = [
            HEADER.as_slice(),
            &[VERSION, 5 << 2],
            b"\x07amounts\x88\x04\0",
            b"\x08compress\x0b\x01",
            b"\x0acumulative\x0b\0",
            // monerod caches one distribution, and another start evicts it for every wallet.
            b"\x0bfrom_height\x05\0\0\0\0\0\0\0\0",
            b"\x09to_height\x05",
            &height.to_le_bytes(),
        ]
        .concat();
        let limit = usize::try_from(height).unwrap_or(usize::MAX).saturating_mul(COUNT_BYTES);
        let answer = self.daemon.bin_call("get_output_distribution.bin", request, limit).await;
        let counts = answer.and_then(|answer| {
            output_counts(&answer, height).ok_or_else(|| {
                InterfaceError::InvalidInterface("the distribution does not decode".to_owned())
            })
        });
        self.checked_at(height, counts).await
    }

    /// monerod refuses a height past its tip like a bad request, so only the tip tells them apart.
    async fn checked_at<T: Send>(
        &self,
        height: u64,
        answer: Result<T, InterfaceError>,
    ) -> Result<T, NetError> {
        let error = match answer {
            Ok(answer) => return Ok(answer),
            Err(error) => self.transport.recover(&error),
        };
        let is_behind = matches!(error, NetError::Protocol { .. })
            && self.tip().await.is_ok_and(|tip| tip.height < height);
        Err(if is_behind {
            NetError::passed_over(self.label(), "it has not reached the block this request needs")
        } else {
            error
        })
    }

    pub(crate) async fn ring_members(
        &self,
        indexes: &[u64],
    ) -> Result<Vec<Option<[Point; 2]>>, NetError> {
        ProvidesDecoys::unlocked_ringct_outputs(&self.daemon, indexes, EvaluateUnlocked::Normal)
            .await
            .map_err(|error| self.recover_transactions_error(error))
    }

    /// Asked here because the library can't read an answer without a `txs`.
    pub(crate) async fn is_known(&self, txid: [u8; 32]) -> Result<bool, NetError> {
        let txid = hex::encode(txid);
        let params = json!({ "txs_hashes": [txid], "prune": true });
        let answer: TransactionsAnswer =
            self.rpc("get_transactions", &params, TRANSACTION_ANSWER_BYTES).await?;
        answer.holds(&txid).ok_or_else(|| {
            MoneroError::answer(self.label(), "the node did not say whether it holds it").into()
        })
    }

    /// A restricted node leaves out what it hasn't relayed to everyone yet.
    pub(crate) async fn pool(&self, known: &HashSet<[u8; 32]>) -> Result<MemPool, NetError> {
        // The next pass goes on with the rest of a flood.
        const MAX_REQUESTS: usize = 10;
        let listed: PoolHashesAnswer =
            self.rpc("get_transaction_pool_hashes", &json!({}), 32 * 100_000).await?;
        let txids: Option<HashSet<[u8; 32]>> =
            listed.tx_hashes.iter().map(|text| hash_in(text)).collect();
        let txids = txids
            .filter(|_| listed.status == "OK")
            .ok_or_else(|| MoneroError::answer(self.label(), "the node did not list its pool"))?;
        let unknown: Vec<String> = txids.difference(known).map(hex::encode).collect();
        let mut transactions = Vec::new();
        for asked in unknown.chunks(MAX_ASKED_TRANSACTIONS).take(MAX_REQUESTS) {
            let params = json!({ "txs_hashes": asked, "prune": true });
            let limit = TRANSACTION_ANSWER_BYTES * asked.len();
            let answer: TransactionsAnswer = self.rpc("get_transactions", &params, limit).await?;
            transactions.extend(answer.txs.iter().filter_map(HeldTransaction::read));
        }
        Ok((txids, transactions))
    }

    pub(crate) async fn fee_ladder(&self) -> Result<FeeLadder, NetError> {
        let params = json!({ "grace_blocks": FEE_GRACE_BLOCKS });
        let estimate: FeeEstimateAnswer =
            self.json_rpc("get_fee_estimate", &params, SMALL_ANSWER_BYTES).await?;
        let ladder = estimate.ladder(self.label())?;
        // wallet2 falls back to the slow priority. A Monero fee can't be bumped, so this
        // falls back to normal, as Feather does.
        let normal = match self.automatic_priority().await {
            Ok(priority) => priority,
            Err(error) => {
                tracing::debug!(
                    target: TARGET,
                    endpoint = %self.label(),
                    %error,
                    "no congestion reading; the normal level pays the normal priority"
                );
                MoneroPriority::Normal
            }
        };
        Ok(ladder.with_normal(normal))
    }

    async fn automatic_priority(&self) -> Result<MoneroPriority, NetError> {
        let no_params = json!({});
        let (info, pool) = join!(
            self.json_rpc::<InfoAnswer>("get_info", &no_params, SMALL_ANSWER_BYTES),
            self.rpc::<PoolStatsAnswer>(
                "get_transaction_pool_stats",
                &no_params,
                SMALL_ANSWER_BYTES
            ),
        );
        let info = info?;
        if info.status != "OK" {
            return Err(MoneroError::answer(self.label(), "the node reported no chain info").into());
        }
        let pool = pool?;
        if pool.status != "OK" {
            return Err(
                MoneroError::answer(self.label(), "the node reported no pool statistics").into()
            );
        }
        let recent = u64::from(fee::RECENT_BLOCKS);
        let Some(end) = info.height.checked_sub(1) else {
            return Ok(MoneroPriority::Normal);
        };
        let start = end.saturating_sub(recent - 1);
        let headers = self.headers(start..=end).await?;
        let weights: Vec<u64> = headers.iter().map(|header| header.block_weight).collect();
        Ok(fee::automatic_priority(pool.pool_stats.bytes_total, &weights, info.block_weight_limit))
    }

    pub(crate) async fn send_raw_transaction(
        &self,
        transaction: &Transaction,
    ) -> Result<BroadcastReply, NetError> {
        // monerod's sanity check is an RPC-only heuristic on ring spread, not a relay
        // rule. A sound ring can fail it, and monero-wallet's client disables it too.
        let params = json!({
            "tx_as_hex": hex::encode(transaction.serialize()),
            "do_sanity_checks": false,
        });
        let answer: SendRawAnswer =
            self.rpc("send_raw_transaction", &params, SMALL_ANSWER_BYTES).await?;
        if answer.is_busy() {
            return Err(NetError::rate_limited(self.label()));
        }
        Ok(answer.read())
    }

    fn recover_transactions_error(&self, error: TransactionsError) -> NetError {
        match error {
            TransactionsError::InterfaceError(inner) => self.transport.recover(&inner),
            other @ (TransactionsError::TransactionNotFound
            | TransactionsError::PrunedTransaction) => {
                tracing::debug!(
                    target: TARGET,
                    endpoint = %self.label(),
                    error = %other,
                    "the daemon's transactions cannot be used"
                );
                NetError::protocol(self.label(), "the transactions answer cannot be used")
            }
        }
    }

    async fn json_rpc<T: DeserializeOwned>(
        &self,
        method: &str,
        params: &Value,
        budget_bytes: usize,
    ) -> Result<T, NetError> {
        let body = self
            .daemon
            .json_rpc_call(method, Some(params.to_string()), budget_bytes)
            .await
            .map_err(|error| self.transport.recover(&error))?;
        serde_json::from_str(&body).map_err(|source| self.unparsed(method, &source))
    }

    async fn rpc<T: DeserializeOwned>(
        &self,
        route: &str,
        params: &Value,
        budget_bytes: usize,
    ) -> Result<T, NetError> {
        let body = self
            .daemon
            .rpc_call(route, Some(params.to_string()), budget_bytes)
            .await
            .map_err(|error| self.transport.recover(&error))?;
        serde_json::from_str(&body).map_err(|source| self.unparsed(route, &source))
    }

    /// Logs only the position, because serde's message quotes the answer back.
    fn unparsed(&self, call: &str, source: &serde_json::Error) -> NetError {
        tracing::debug!(
            target: TARGET,
            endpoint = %self.label(),
            call,
            line = source.line(),
            column = source.column(),
            "a daemon answer does not parse"
        );
        NetError::protocol(self.label(), "the answer is not the shape that was asked for")
    }
}

/// The outputs on the chain through each block, from the first block with a `RingCT` output to
/// `height`.
fn output_counts(answer: &[u8], height: u64) -> Option<Vec<u64>> {
    let mut epee = Epee::new(answer).ok()?;
    let mut root = epee.entry().and_then(EpeeEntry::fields).ok()?;
    while let Some(field) = root.next() {
        let (name, value) = field.ok()?;
        if name.consume() != b"distributions" {
            continue;
        }
        let (mut total, mut start_height, mut compressed) = (0u64, None, None);
        let mut fields = value.fields().ok()?;
        while let Some(field) = fields.next() {
            let (name, value) = field.ok()?;
            match name.consume() {
                b"base" => total = value.to_u64().ok()?,
                b"start_height" => start_height = Some(value.to_u64().ok()?),
                b"compressed_data" => compressed = Some(value.to_str().ok()?.consume()),
                _ => {}
            }
        }
        let mut compressed: &[u8] = compressed?;
        let mut cumulative = Vec::with_capacity(compressed.len());
        while !compressed.is_empty() {
            total = total.checked_add(<u64 as VarInt>::read(&mut compressed).ok()?)?;
            cumulative.push(total);
        }
        let blocks = height.checked_sub(start_height?)?.checked_add(1)?;
        return (cumulative.len() as u64 == blocks).then_some(cumulative);
    }
    None
}

#[derive(Debug, Clone)]
pub(crate) struct MoneroConnector {
    client: HttpClient,
    request_timeout: Duration,
}

impl MoneroConnector {
    pub(crate) const fn new(client: HttpClient, request_timeout: Duration) -> Self {
        Self { client, request_timeout }
    }
}

#[async_trait]
impl Connect<DaemonEndpoint> for MoneroConnector {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<DaemonEndpoint>, NetError> {
        DaemonEndpoint::open(self.client.clone(), endpoint, self.request_timeout)
            .await
            .map(Arc::new)
    }

    async fn identify(
        &self,
        endpoint: &Endpoint,
        _connection: &DaemonEndpoint,
    ) -> Result<Identity, NetError> {
        identity::identify(&self.client, endpoint).await
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::Transport;
    use jelly_net::test_util::LoopbackHttp;

    use super::*;
    use crate::params::CHAIN;

    const NO_BATCHES: &str = r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32700,"message":""}}"#;

    async fn open(server: &LoopbackHttp) -> DaemonEndpoint {
        let endpoint =
            Endpoint::parse(CHAIN, Transport::MoneroRpc, server.url()).expect("a loopback url");
        let client = HttpClient::new(None).expect("an http client");
        DaemonEndpoint::open(client, &endpoint, Duration::from_secs(5))
            .await
            .expect("the daemon answers")
    }

    #[tokio::test]
    async fn bug_blocks_without_prunable_hashes_take_two_requests() {
        const FIRST_BLOCK: usize = 3_837_116;
        let recorded: Value =
            serde_json::from_str(include_str!("../tests/fixtures/mainnet_blocks.json"))
                .expect("the fixture parses");
        let whole = hex::decode(recorded["blocks"].as_str().expect("the blocks")).expect("hex");
        let mut without_hashes = whole.clone();
        let mut hashes = Vec::new();
        for at in ends_of(&whole, b"\x0dprunable_hash\x0a\x80") {
            hashes.push(hex::encode(&whole[at..at + 32]));
            without_hashes[at..at + 32].fill(0);
        }
        assert_eq!(hashes.len(), 5);
        let mut read = Vec::new();
        for (answer, expected) in [(whole, 1), (without_hashes, 2)] {
            let hashes = hashes.clone();
            let server = LoopbackHttp::start(move |request| {
                let body = match request.path() {
                    "/get_blocks.bin" => answer.clone(),
                    "/get_transactions" => {
                        let call: Value = serde_json::from_str(&request.body).expect("json");
                        let txids = call["txs_hashes"].as_array().expect("transaction ids");
                        let held = txids.iter().zip(&hashes);
                        let held =
                            held.map(|(id, hash)| json!({"tx_hash": id, "prunable_hash": hash}));
                        let held: Vec<Value> = held.collect();
                        json!({"status": "OK", "txs": held}).to_string().into_bytes()
                    }
                    _ => NO_BATCHES.into(),
                };
                ("200 OK", body)
            })
            .await
            .expect("a loopback server");
            let daemon = open(&server).await;
            let opened = server.requests().len();
            read.push(
                daemon.scannable_blocks(FIRST_BLOCK..=FIRST_BLOCK + 1).await.expect("blocks"),
            );
            assert_eq!(server.requests().len() - opened, expected);
        }
        assert!(read[0] == read[1], "the library checks both against the ids of the transactions");
    }

    #[test]
    fn a_compressed_distribution_adds_up_and_has_to_reach_the_height() {
        let answer = [
            HEADER.as_slice(),
            &[VERSION, 1 << 2],
            b"\x0ddistributions\x8c\x04",
            &[3 << 2],
            b"\x04base\x05\x14\0\0\0\0\0\0\0",
            b"\x0fcompressed_data\x0a\x10\x01\x80\x01\x05",
            b"\x0cstart_height\x05\x64\0\0\0\0\0\0\0",
        ]
        .concat();
        assert_eq!(output_counts(&answer, 102), Some(vec![21, 149, 154]));
        assert_eq!(output_counts(&answer, 103), None, "one block short");
        assert_eq!(output_counts(&answer[..60], 102), None, "cut");
    }

    #[tokio::test]
    async fn bug_a_transaction_the_daemon_does_not_hold_is_reported_as_unknown() {
        // epee's `serialize_stl_container_t_obj` leaves out an empty container, here `txs`.
        const MISSED: &str = r#"{"credits":0,"missed_tx":["0101010101010101010101010101010101010101010101010101010101010101"],"status":"OK","top_hash":"","untrusted":false}"#;
        let server = LoopbackHttp::start(|request| {
            let body = if request.path() == "/json_rpc" { NO_BATCHES } else { MISSED };
            ("200 OK", body.to_owned())
        })
        .await
        .expect("a loopback server");
        let daemon = open(&server).await;

        let answer = daemon.is_known([1; 32]).await;
        assert!(
            matches!(answer, Ok(false)),
            "expected a transaction in no block and no pool to be unknown, so a dropped send is \
             resent or given up, got {answer:?}"
        );
    }
}
