use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::EndpointLabel;
use jelly_net::{Connect, Endpoint, HttpClient, HttpRequest, Identity, NetError};
use monero_daemon_rpc::{HttpTransport, MoneroDaemon};
use monero_interface::{
    EvaluateUnlocked, InterfaceError, ProvidesDecoys, ProvidesScannableBlocks, ScannableBlock,
    TransactionsError,
};
use monero_wallet::block::Block;
use monero_wallet::ed25519::Point;
use monero_wallet::transaction::{Pruned, Transaction};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::join;

use crate::broadcast::BroadcastReply;
use crate::error::MoneroError;
use crate::fee::{self, FeeLadder, MoneroPriority};
use crate::params::{LAST_HARDFORK_BLOCK, MAX_HARDFORK_VERSION};
use crate::rpc::{
    FeeEstimateAnswer, Header, HeadersAnswer, InfoAnswer, PoolHashesAnswer, PoolStatsAnswer,
    SendRawAnswer, TipAnswer, TransactionsAnswer,
};
use crate::{distribution, identity};

const TARGET: &str = "jelly::monero::daemon";

/// What wallet2 passes.
const FEE_GRACE_BLOCKS: u32 = 10;

/// The library scales this for JSON and HTTP overhead.
pub(crate) const SMALL_ANSWER_BYTES: usize = 4096;

const HEADER_ANSWER_BYTES: usize = 1_638;

/// Room for any transaction monerod relays, which weighs at most 149400.
const TRANSACTION_ANSWER_BYTES: usize = 150_000;

/// Room for the ids of a hundred thousand transactions.
const POOL_HASHES_ANSWER_BYTES: usize = 3_200_000;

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
            #[expect(
                clippy::case_sensitive_file_extension_comparisons,
                reason = "an rpc route, which monerod matches case-sensitively"
            )]
            let is_binary = route.ends_with(".bin");
            let content_type =
                if is_binary { "application/octet-stream" } else { "application/json" };
            let mut request = HttpRequest::post_bytes(content_type, &body, self.timeout);
            if let Some(limit) = response_size_limit {
                request = request.with_max_bytes(limit);
            }
            let response = self
                .client
                .send(&self.endpoint, route, request)
                .await
                .map_err(|error| self.stash(error))?;
            response.into_bytes().map_err(|error| self.stash(error))
        }
    }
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
        let answer =
            ProvidesScannableBlocks::contiguous_scannable_blocks(&self.daemon, range).await;
        let blocks = self.checked_at(end, answer).await?;
        if blocks.iter().any(|block| is_past_its_fork(&block.block)) {
            // A node that missed the fork can go on extending a chain the network left.
            return Err(MoneroError::answer(self.label(), "its chain missed a hard fork").into());
        }
        Ok(blocks)
    }

    pub(crate) async fn block_hashes(
        &self,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<[u8; 32]>, NetError> {
        let headers = self.headers(range.clone()).await?;
        let unusable = || MoneroError::answer(self.label(), "the block headers cannot be used");
        if !headers.iter().map(|header| header.height).eq(range) {
            return Err(unusable().into());
        }
        headers
            .iter()
            .map(|header| {
                let hash = hex::decode(&header.hash).ok().and_then(|hash| hash.try_into().ok());
                hash.ok_or_else(|| unusable().into())
            })
            .collect()
    }

    async fn headers(&self, range: RangeInclusive<u64>) -> Result<Vec<Header>, NetError> {
        let (start, end) = (*range.start(), *range.end());
        let count = usize::try_from(end.saturating_sub(start)).unwrap_or(usize::MAX);
        let params = json!({ "start_height": start, "end_height": end });
        let limit = HEADER_ANSWER_BYTES.saturating_mul(count.saturating_add(1));
        let answer: HeadersAnswer =
            self.json_rpc("get_block_headers_range", &params, limit).await?;
        if answer.status != "OK" {
            return Err(
                MoneroError::answer(self.label(), "the node reported no block headers").into()
            );
        }
        Ok(answer.headers)
    }

    pub(crate) async fn output_distribution(&self, height: u64) -> Result<Vec<u64>, NetError> {
        let request = distribution::request(height);
        let limit = distribution::answer_limit(height);
        let answer = self
            .daemon
            .bin_call(distribution::ROUTE, request, limit)
            .await
            .and_then(|answer| distribution::read(&answer, height));
        self.checked_at(height, answer).await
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
    pub(crate) async fn pool_txids(&self) -> Result<Vec<[u8; 32]>, NetError> {
        let answer: PoolHashesAnswer =
            self.rpc("get_transaction_pool_hashes", &json!({}), POOL_HASHES_ANSWER_BYTES).await?;
        answer.txids().ok_or_else(|| {
            MoneroError::answer(self.label(), "the node did not list its pool").into()
        })
    }

    pub(crate) async fn pool_transactions(
        &self,
        txids: &[[u8; 32]],
    ) -> Result<Vec<([u8; 32], Transaction<Pruned>)>, NetError> {
        let hashes: Vec<String> = txids.iter().map(hex::encode).collect();
        let params = json!({ "txs_hashes": hashes, "prune": true });
        let limit = TRANSACTION_ANSWER_BYTES.saturating_mul(txids.len());
        let answer: TransactionsAnswer = self.rpc("get_transactions", &params, limit).await?;
        answer.pooled().ok_or_else(|| {
            MoneroError::answer(self.label(), "the node did not send transactions of its pool")
                .into()
        })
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

    pub(crate) async fn json_rpc<T: DeserializeOwned>(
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

fn is_past_its_fork(block: &Block) -> bool {
    block.header.hardfork_version < MAX_HARDFORK_VERSION
        && block.number() as u64 >= LAST_HARDFORK_BLOCK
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
        _endpoint: &Endpoint,
        connection: &DaemonEndpoint,
    ) -> Result<Identity, NetError> {
        identity::identify(connection).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use jelly_core::Transport;
    use jelly_net::test_util::LoopbackHttp;
    use monero_wallet::block::BlockHeader;
    use monero_wallet::transaction::{Input, Timelock, TransactionPrefix};
    use serde::Deserialize;

    use super::*;
    use crate::params::CHAIN;

    const NO_BATCHES: &str = r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32700,"message":""}}"#;

    async fn daemon_at<B: Into<Vec<u8>>>(
        answer: impl Fn(&str) -> B + Send + Sync + 'static,
    ) -> (LoopbackHttp, DaemonEndpoint) {
        let server = LoopbackHttp::start(move |request| ("200 OK", answer(request.path())))
            .await
            .expect("a loopback server");
        let endpoint =
            Endpoint::parse(CHAIN, Transport::MoneroRpc, server.url()).expect("a loopback url");
        let client = HttpClient::new(None).expect("an http client");
        let daemon = DaemonEndpoint::open(client, &endpoint, Duration::from_secs(5))
            .await
            .expect("the daemon answers");
        (server, daemon)
    }

    #[test]
    fn a_block_of_an_older_version_past_the_last_fork_is_from_a_chain_that_missed_it() {
        let block = |height: u64, version| {
            let prefix = TransactionPrefix {
                additional_timelock: Timelock::None,
                inputs: vec![Input::Gen(usize::try_from(height).unwrap())],
                outputs: Vec::new(),
                extra: Vec::new(),
            };
            let header = BlockHeader {
                hardfork_version: version,
                hardfork_signal: version,
                timestamp: 0,
                previous: [0; 32],
                nonce: 0,
            };
            Block::new(header, Transaction::V2 { prefix, proofs: None }, Vec::new()).unwrap()
        };
        assert!(!is_past_its_fork(&block(LAST_HARDFORK_BLOCK - 1, 15)));
        assert!(is_past_its_fork(&block(LAST_HARDFORK_BLOCK, 15)));
        assert!(!is_past_its_fork(&block(LAST_HARDFORK_BLOCK, 16)));
        assert!(!is_past_its_fork(&block(LAST_HARDFORK_BLOCK, 17)), "the scan halts at that one");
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
        let (_server, daemon) = daemon_at(move |route| {
            let (answer, cut) = match route {
                "/get_blocks.bin" => (&blocks, cuts[0]),
                "/get_outs.bin" => (&outputs, cuts[1]),
                "/get_output_distribution.bin" => (&distribution, cuts[2]),
                _ => {
                    let info = json!({"status": "OK", "height": 3_837_552, "synchronized": true});
                    return json!({"jsonrpc": "2.0", "id": 0, "result": info})
                        .to_string()
                        .into_bytes();
                }
            };
            let end = if cuts_answers.load(Ordering::Relaxed) { cut } else { answer.len() };
            answer[..end].to_vec()
        })
        .await;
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

    /// What a restricted mainnet node answered on 2026-12-28.
    #[tokio::test]
    async fn a_nodes_pool_is_read_without_the_transactions_it_lost() {
        #[derive(Deserialize)]
        struct Recorded {
            hashes: Value,
            transactions: Value,
        }
        let recorded: Recorded =
            serde_json::from_str(include_str!("../tests/fixtures/mainnet_pool.json"))
                .expect("the fixture parses");
        let mut other = recorded.transactions.clone();
        other["txs"][0]["prunable_hash"] = json!("00".repeat(32));
        let is_other = Arc::new(AtomicBool::new(false));
        let answers_other = Arc::clone(&is_other);
        let (_server, daemon) = daemon_at(move |route| match route {
            "/get_transaction_pool_hashes" => recorded.hashes.to_string(),
            "/get_transactions" if answers_other.load(Ordering::Relaxed) => other.to_string(),
            "/get_transactions" => recorded.transactions.to_string(),
            _ => NO_BATCHES.to_owned(),
        })
        .await;

        let txids = daemon.pool_txids().await.unwrap();
        let [txid] = txids[..] else { panic!("it held one transaction, not {txids:?}") };
        let held = daemon.pool_transactions(&[txid, [1; 32]]).await.unwrap();
        let [(read, transaction)] = &held[..] else { panic!("only one of the two was there") };
        assert_eq!(*read, txid);
        assert_eq!((transaction.prefix().inputs.len(), transaction.prefix().outputs.len()), (1, 3));

        is_other.store(true, Ordering::Relaxed);
        let held = daemon.pool_transactions(&[txid]).await.unwrap();
        assert!(held.is_empty(), "its id is of a transaction with other proofs");
    }

    #[tokio::test]
    async fn bug_a_transaction_the_daemon_does_not_hold_is_reported_as_unknown() {
        // epee's `serialize_stl_container_t_obj` leaves out an empty container, here `txs`.
        const MISSED: &str = r#"{"credits":0,"missed_tx":["0101010101010101010101010101010101010101010101010101010101010101"],"status":"OK","top_hash":"","untrusted":false}"#;
        let (_server, daemon) = daemon_at(|route| {
            let body = if route == "/json_rpc" { NO_BATCHES } else { MISSED };
            body.to_owned()
        })
        .await;

        let answer = daemon.is_known([1; 32]).await;
        assert!(
            matches!(answer, Ok(false)),
            "expected a transaction in no block and no pool to be unknown, so a dropped send is \
             resent or given up, got {answer:?}"
        );
    }
}
