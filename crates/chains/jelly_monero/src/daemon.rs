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
use serde::Deserialize;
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
    PoolStatsAnswer, PrunableHashesAnswer, SendRawAnswer, TipAnswer, TransactionsAnswer, hash_in,
};

const TARGET: &str = "jelly::monero::daemon";

/// What wallet2 passes.
const FEE_GRACE_BLOCKS: u32 = 10;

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

const UNUSABLE: &str = "the daemon's answer cannot be used";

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
            NetError::protocol(label, UNUSABLE)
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

    /// Leaves as much room for JSON and HTTP overhead as the library does, up to the most monerod
    /// queues.
    async fn call(
        &self,
        route: &str,
        params: &Value,
        budget_bytes: usize,
    ) -> Result<Vec<u8>, NetError> {
        const MAX_ANSWER_BYTES: usize = 100 * 1024 * 1024;
        let limit = (budget_bytes * 8 + 65_535).min(MAX_ANSWER_BYTES);
        self.send(route, params.to_string().as_bytes(), Some(limit)).await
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
        let places = ends_of(answer, b"\x0dprunable_hash\x0a\x80");
        if !places.iter().any(|&at| answer.get(at..at + 32) == Some(&[0; 32])) {
            return Ok(());
        }
        let txids_at = |at: usize| {
            let rest = answer.get(at..)?;
            // The low two bits of an epee length say how many bytes it takes.
            let mut blob = rest.get(1 << (rest.first()? & 3)..)?;
            Some(Block::read(&mut blob).ok()?.transactions)
        };
        let blocks = ends_of(answer, b"\x05block\x0a").into_iter();
        let txids: Vec<[u8; 32]> = blocks.filter_map(txids_at).flatten().collect();
        if places.len() != txids.len() {
            return Ok(());
        }
        // All of them. A choice among them would tell the node something about the wallet.
        for (txids, places) in
            txids.chunks(MAX_ASKED_TRANSACTIONS).zip(places.chunks(MAX_ASKED_TRANSACTIONS))
        {
            let hashes: Vec<String> = txids.iter().map(hex::encode).collect();
            let asked = json!({ "txs_hashes": hashes, "prune": true }).to_string();
            let held = self.send("get_transactions", asked.as_bytes(), limit).await?;
            let held: PrunableHashesAnswer = serde_json::from_slice(&held).unwrap_or_default();
            for (&at, transaction) in places.iter().zip(&held.txs) {
                if let Some(hash) = hash_in(&transaction.prunable_hash)
                    && let Some(place) = answer.get_mut(at..at + 32)
                {
                    place.copy_from_slice(&hash);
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
            b"\x07amounts\x85\x04\0\0\0\0\0\0\0\0",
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
        let unknown = txids.difference(known).take(MAX_REQUESTS * MAX_ASKED_TRANSACTIONS);
        let unknown: Vec<String> = unknown.map(hex::encode).collect();
        let mut transactions = Vec::new();
        for asked in unknown.chunks(MAX_ASKED_TRANSACTIONS) {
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
        #[derive(Deserialize)]
        struct Answer<T> {
            result: Option<T>,
        }
        let call = json!({ "jsonrpc": "2.0", "method": method, "params": params, "id": 0 });
        let answer = self.transport.call("json_rpc", &call, budget_bytes).await?;
        let answer: Answer<T> = self.parsed(method, &answer)?;
        answer.result.ok_or_else(|| NetError::protocol(self.label(), UNUSABLE))
    }

    async fn rpc<T: DeserializeOwned>(
        &self,
        route: &str,
        params: &Value,
        budget_bytes: usize,
    ) -> Result<T, NetError> {
        let answer = self.transport.call(route, params, budget_bytes).await?;
        self.parsed(route, &answer)
    }

    /// Logs only the position, because serde's message quotes the answer back.
    fn parsed<T: DeserializeOwned>(&self, call: &str, answer: &[u8]) -> Result<T, NetError> {
        serde_json::from_slice(answer).map_err(|source| {
            tracing::debug!(
                target: TARGET,
                endpoint = %self.label(),
                call,
                line = source.line(),
                column = source.column(),
                "a daemon answer does not parse"
            );
            let detail = if source.is_data() {
                "the answer is not the shape that was asked for"
            } else {
                UNUSABLE
            };
            NetError::protocol(self.label(), detail)
        })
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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use jelly_core::Transport;
    use jelly_net::test_util::LoopbackHttp;
    use serde::Deserialize;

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
    async fn the_binary_answers_of_a_mainnet_node_are_read_and_a_cut_one_is_refused() {
        const FIRST_BLOCK: u64 = 3_837_116;
        const FIRST_OUTPUT: u64 = 171_038_365;
        const LOCKED_OUTPUT: u64 = 171_078_259;
        const COUNTED_HEIGHT: u64 = 1_220_516 + 19;
        #[derive(Deserialize)]
        struct Recorded {
            blocks: String,
            outputs: String,
            distribution: String,
        }
        let recorded: Recorded =
            serde_json::from_str(include_str!("../tests/fixtures/mainnet_binary_answers.json"))
                .expect("the fixture parses");
        let Recorded { blocks, outputs, distribution } = recorded;
        let [blocks, outputs, distribution] =
            [blocks, outputs, distribution].map(|answer| hex::decode(answer).expect("hex"));
        // Within the blocks, the outputs, and the counts. An answer that only loses its last
        // bytes still reads.
        let cut_at = |answer: &[u8], within: &[u8]| {
            answer.windows(within.len()).position(|bytes| bytes == within).unwrap() + 40
        };
        let cuts = [
            cut_at(&blocks, b"blocks"),
            cut_at(&outputs, b"outs"),
            cut_at(&distribution, b"distributions"),
        ];
        let is_cut = Arc::new(AtomicBool::new(false));
        let cuts_answers = Arc::clone(&is_cut);
        let server = LoopbackHttp::start(move |request| {
            let (answer, cut) = match request.path() {
                "/get_blocks.bin" => (&blocks, cuts[0]),
                "/get_outs.bin" => (&outputs, cuts[1]),
                "/get_output_distribution.bin" => (&distribution, cuts[2]),
                _ => {
                    let info = json!({"status": "OK", "height": 3_837_552, "synchronized": true});
                    let answer = json!({"jsonrpc": "2.0", "id": 0, "result": info});
                    return ("200 OK", answer.to_string().into_bytes());
                }
            };
            let end = if cuts_answers.load(Ordering::Relaxed) { cut } else { answer.len() };
            ("200 OK", answer[..end].to_vec())
        })
        .await
        .expect("a loopback server");
        let daemon = open(&server).await;
        let first = usize::try_from(FIRST_BLOCK).unwrap();
        let mut indexes: Vec<u64> = (FIRST_OUTPUT..FIRST_OUTPUT + 15).collect();
        indexes.push(LOCKED_OUTPUT);

        let blocks = daemon.scannable_blocks(first..=first + 1).await.unwrap();
        let read: Vec<_> = blocks
            .iter()
            .map(|block| {
                let first_output = block.output_index_for_first_ringct_output;
                (hex::encode(block.block.hash()), block.transactions.len(), first_output)
            })
            .collect();
        let ids = [
            "a0d2b0ab171683e6cd28af63c22571266a278386e8ba09ac446e7fbc68be6584",
            "a9bb3f0aaf218783059b1c3fa0bd62ec2f9b4a2f0dde2f9d66a1704b075543de",
        ];
        assert_eq!(
            read,
            [
                (ids[0].to_owned(), 5, Some(FIRST_OUTPUT)),
                (ids[1].to_owned(), 0, Some(FIRST_OUTPUT + 11)),
            ]
        );
        let members = daemon.ring_members(&indexes).await.unwrap();
        let locked: Vec<bool> = members.iter().map(Option::is_none).collect();
        assert_eq!(locked, [[false; 15].as_slice(), &[true]].concat(), "only the last is locked");
        let counts = daemon.output_distribution(COUNTED_HEIGHT).await.unwrap();
        assert_eq!((counts.len(), counts[..5].to_vec()), (20, vec![1, 12, 12, 23, 23]));
        assert_eq!(counts.last(), Some(&148));

        is_cut.store(true, Ordering::Relaxed);
        let refusals = [
            daemon.scannable_blocks(first..=first + 1).await.map(drop),
            daemon.ring_members(&indexes).await.map(drop),
            daemon.output_distribution(COUNTED_HEIGHT).await.map(drop),
        ];
        for (route, refused) in ["blocks", "outputs", "distribution"].iter().zip(refusals) {
            assert!(matches!(refused, Err(NetError::Protocol { .. })), "{route}: {refused:?}");
        }
    }

    /// Answers with `blocks`, and with `hashes` in turn for the transactions it's asked for.
    async fn serving_blocks(blocks: Vec<u8>, hashes: Vec<[u8; 32]>) -> LoopbackHttp {
        let served = AtomicUsize::new(0);
        LoopbackHttp::start(move |request| {
            let body = match request.path() {
                "/get_blocks.bin" => blocks.clone(),
                "/get_transactions" => {
                    let txids = asked_in(&request.body);
                    assert!(txids.len() <= 100, "a restricted node refuses {}", txids.len());
                    let first = served.fetch_add(txids.len(), Ordering::Relaxed);
                    let held = txids.iter().zip(hashes.iter().skip(first)).map(
                        |(txid, hash)| json!({"tx_hash": txid, "prunable_hash": hex::encode(hash)}),
                    );
                    let held: Vec<Value> = held.collect();
                    json!({"status": "OK", "txs": held}).to_string().into_bytes()
                }
                _ => NO_BATCHES.into(),
            };
            ("200 OK", body)
        })
        .await
        .expect("a loopback server")
    }

    fn asked_in(body: &str) -> Vec<String> {
        let call: Value = serde_json::from_str(body).expect("json");
        serde_json::from_value(call["txs_hashes"].clone()).expect("transaction ids")
    }

    #[tokio::test]
    async fn bug_a_hundred_blocks_without_prunable_hashes_take_five_requests() {
        // A restricted mainnet node answered this on 2026-12-28. All 353 prunable hashes are
        // zeros, and the ones from `get_transactions` are in a second file.
        const FIRST_BLOCK: usize = 1_790_151;
        const LAST_BLOCK: usize = 1_790_250;
        let without_hashes =
            include_bytes!("../tests/fixtures/mainnet_blocks_without_hashes.bin").to_vec();
        let hashes = include_bytes!("../tests/fixtures/mainnet_prunable_hashes.bin");
        let (hashes, []) = hashes.as_chunks::<32>() else { panic!("a hash is 32 bytes") };
        let places = ends_of(&without_hashes, b"\x0dprunable_hash\x0a\x80");
        assert_eq!((places.len(), hashes.len()), (353, 353));
        let mut with_hashes = without_hashes.clone();
        for (at, hash) in places.into_iter().zip(hashes) {
            with_hashes[at..at + 32].copy_from_slice(hash);
        }

        let mut read = Vec::new();
        for (answer, expected) in
            [(with_hashes, vec![]), (without_hashes.clone(), vec![100, 100, 100, 53])]
        {
            let server = serving_blocks(answer, hashes.to_vec()).await;
            let daemon = open(&server).await;
            let opened = server.requests().len();
            let blocks = daemon.scannable_blocks(FIRST_BLOCK..=LAST_BLOCK).await.expect("blocks");
            let requests = server.requests().split_off(opened);
            assert_eq!(requests[0].path(), "/get_blocks.bin");
            let asked: Vec<Vec<String>> =
                requests[1..].iter().map(|request| asked_in(&request.body)).collect();
            assert_eq!(asked.iter().map(Vec::len).collect::<Vec<_>>(), expected);
            // Leaving any out would tell the node something about the wallet.
            let txids = blocks.iter().flat_map(|block| &block.block.transactions).map(hex::encode);
            assert!(expected.is_empty() || asked.concat() == txids.collect::<Vec<_>>());
            read.push(blocks);
        }
        assert_eq!(read[0].len(), 100);
        assert!(read[0] == read[1], "both read the same blocks");

        // An old node sends as many blocks as fit, however few were asked for.
        let server = serving_blocks(without_hashes.clone(), hashes.to_vec()).await;
        let daemon = open(&server).await;
        let fewer = daemon.scannable_blocks(FIRST_BLOCK..=FIRST_BLOCK + 39).await.expect("blocks");
        assert!(fewer == read[0][..40], "the rest is ignored");

        let mut other_hash = hashes.to_vec();
        other_hash[0] = [1; 32];
        // A transaction ends with a commitment, right before the name of the next field.
        let mut other_commitment = without_hashes.clone();
        let hash_at = ends_of(&without_hashes, b"\x0dprunable_hash")[0];
        other_commitment[hash_at - b"\x0dprunable_hash".len() - 1] ^= 1;
        let mut cut = without_hashes.clone();
        let last_place = ends_of(&cut, b"\x0dprunable_hash\x0a\x80").pop().expect("a hash");
        cut.truncate(last_place + 8);
        for (case, answer, hashes, first) in [
            ("a hash of nothing", without_hashes.clone(), other_hash, FIRST_BLOCK),
            ("another commitment", other_commitment, hashes.to_vec(), FIRST_BLOCK),
            ("an answer cut inside a hash", cut, hashes.to_vec(), FIRST_BLOCK),
            ("blocks of other heights", without_hashes, hashes.to_vec(), FIRST_BLOCK + 1),
        ] {
            let server = serving_blocks(answer, hashes).await;
            let daemon = open(&server).await;
            let refused = daemon.scannable_blocks(first..=first + 98).await.map(drop);
            assert!(matches!(refused, Err(NetError::Protocol { .. })), "{case}: {refused:?}");
        }
    }

    /// monerod's answer, with the fields in the order it writes them.
    fn distribution_answer(base: u64, start_height: u64, compressed: &[u8]) -> Vec<u8> {
        let length = u8::try_from(compressed.len()).expect("a short answer") << 2;
        [
            HEADER.as_slice(),
            &[VERSION, 1 << 2],
            b"\x0ddistributions\x8c\x04",
            &[6 << 2],
            b"\x06amount\x05\0\0\0\0\0\0\0\0",
            b"\x04base\x05",
            &base.to_le_bytes(),
            b"\x06binary\x0b\x01",
            b"\x08compress\x0b\x01",
            b"\x0fcompressed_data\x0a",
            &[length],
            compressed,
            b"\x0cstart_height\x05",
            &start_height.to_le_bytes(),
        ]
        .concat()
    }

    fn compressed(counts: &[u64]) -> Vec<u8> {
        let mut encoded = Vec::new();
        for count in counts {
            VarInt::write(count, &mut encoded).expect("writing to a Vec cannot fail");
        }
        encoded
    }

    #[test]
    fn a_compressed_distribution_adds_up_to_the_same_counts() {
        // monero's `tests/unit_tests/output_distribution.cpp`.
        for (counts, base, cumulative) in [
            (vec![0, 1, 5, 1, 4], 0, vec![0, 1, 6, 7, 11]),
            (vec![0, 1, 5, 1, 4], 20, vec![20, 21, 26, 27, 31]),
            (vec![127, 128, 16_383, 16_384], 0, vec![127, 255, 16_638, 33_022]),
            (vec![u64::MAX - 1, 1], 0, vec![u64::MAX - 1, u64::MAX]),
        ] {
            let height = 99 + counts.len() as u64;
            let answer = distribution_answer(base, 100, &compressed(&counts));
            assert_eq!(output_counts(&answer, height), Some(cumulative), "{counts:?} from {base}");
        }
    }

    #[test]
    fn a_distribution_that_does_not_hold_what_was_asked_for_is_refused() {
        let five = compressed(&[0, 1, 5, 1, 4]);
        let whole = distribution_answer(0, 100, &five);
        assert_eq!(output_counts(&whole, 104), Some(vec![0, 1, 6, 7, 11]));
        let holding = |distributions: u8| {
            let mut answer = whole.clone();
            let count_at = ends_of(&answer, b"distributions\x8c")[0];
            answer[count_at] = distributions << 2;
            answer
        };
        let mut plain = whole.clone();
        let name_ends = ends_of(&plain, b"compressed_data")[0];
        plain[name_ends - 1] = b'x';
        for (case, answer) in [
            ("one block short", distribution_answer(0, 99, &five)),
            ("one block over", distribution_answer(0, 101, &five)),
            ("cut inside a count", distribution_answer(0, 100, &[0, 1, 5, 1, 0x84])),
            (
                "a count padded with a zero byte",
                distribution_answer(0, 100, &[0, 1, 5, 1, 0x84, 0]),
            ),
            (
                "a sum past the end of a u64",
                distribution_answer(0, 100, &compressed(&[u64::MAX, 1, 0, 0, 0])),
            ),
            ("a start past the height", distribution_answer(0, 105, &[])),
            ("no distribution", holding(0)),
            ("two distributions", holding(2)),
            ("not compressed", plain),
        ] {
            assert_eq!(output_counts(&answer, 104), None, "{case}");
        }
        let counts_at = ends_of(&whole, &five)[0] - five.len();
        for end in [12, counts_at, counts_at + 3] {
            assert_eq!(output_counts(&whole[..end], 104), None, "cut at byte {end}");
        }
    }

    #[tokio::test]
    async fn the_request_is_the_one_wallet2_sends() {
        const ARRAY_OF_U64: u8 = 0x85;
        let server = LoopbackHttp::start(|_| ("200 OK", NO_BATCHES)).await.expect("a server");
        let _refused = open(&server).await.output_distribution(0x0102).await;
        let requests = server.requests();
        let request = requests
            .iter()
            .find(|request| request.path() == "/get_output_distribution.bin")
            .expect("the counts are asked for");
        // The server keeps text, and every other byte is ASCII.
        let request: Vec<u8> =
            request.body.chars().map(|read| u8::try_from(read).unwrap_or(ARRAY_OF_U64)).collect();
        let mut epee = Epee::new(request.as_slice()).unwrap();
        let mut fields = epee.entry().unwrap().fields().unwrap();
        let mut names = Vec::new();
        while let Some(field) = fields.next() {
            let (name, value) = field.unwrap();
            let name = String::from_utf8(name.consume().to_vec()).unwrap();
            match name.as_str() {
                "compress" => assert!(value.to_bool().unwrap()),
                "cumulative" => assert!(!value.to_bool().unwrap()),
                "amounts" | "from_height" => assert_eq!(value.to_u64().unwrap(), 0),
                "to_height" => assert_eq!(value.to_u64().unwrap(), 0x0102),
                other => panic!("nothing asks for {other}"),
            }
            names.push(name);
        }
        assert_eq!(names, ["amounts", "compress", "cumulative", "from_height", "to_height"]);
    }

    #[tokio::test]
    async fn a_nodes_pool_is_read_without_the_transactions_it_lost() {
        // What a restricted mainnet node answered on 2026-12-28.
        let recorded: Value =
            serde_json::from_str(include_str!("../tests/fixtures/mainnet_pool.json"))
                .expect("the fixture parses");
        let server = LoopbackHttp::start(move |request| {
            let body = match request.path() {
                "/get_transaction_pool_hashes" => recorded["hashes"].to_string(),
                "/get_transactions" => recorded["transactions"].to_string(),
                _ => NO_BATCHES.to_owned(),
            };
            ("200 OK", body)
        })
        .await
        .expect("a loopback server");
        let daemon = open(&server).await;
        let (txids, held) = daemon.pool(&HashSet::new()).await.unwrap();
        let [(read, transaction)] = &held[..] else { panic!("one of the two was there") };
        assert_eq!(txids, HashSet::from([*read]));
        assert_eq!((transaction.prefix().inputs.len(), transaction.prefix().outputs.len()), (1, 3));
        let (_, held) = daemon.pool(&txids).await.unwrap();
        assert!(held.is_empty(), "it is known already");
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
