use std::collections::BTreeMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::EndpointLabel;
use jelly_net::{Connect, Endpoint, HttpClient, HttpRequest, Identity, NetError};
use monero_daemon_rpc::{HttpTransport, MoneroDaemon};
use monero_interface::{
    EvaluateUnlocked, InterfaceError, ProvidesDecoys, ProvidesScannableBlocks,
    ProvidesUnvalidatedScannableBlocks, ProvidesUnvalidatedTransactions,
    PrunedTransactionWithPrunableHash, ScannableBlock, TransactionsError,
    UnvalidatedScannableBlock,
};
use monero_wallet::block::Block;
use monero_wallet::ed25519::Point;
use monero_wallet::transaction::{Pruned, Transaction};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::join;

use crate::blocks::{self, ReadBlock};
use crate::broadcast::BroadcastReply;
use crate::error::MoneroError;
use crate::fee::{self, FeeLadder, MoneroPriority};
use crate::params::{LAST_HARDFORK_BLOCK, MAX_ASKED_TRANSACTIONS, MAX_HARDFORK_VERSION};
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
            let mut request =
                HttpRequest::post_bytes(content_type, &body).with_timeout(self.timeout);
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
        let source = BlockSource(self);
        let answer = ProvidesScannableBlocks::contiguous_scannable_blocks(&source, range).await;
        let blocks = self.checked_at(end, answer).await?;
        if blocks.iter().any(|block| is_past_its_fork(&block.block)) {
            // A node that missed the fork can go on extending a chain the network left.
            return Err(MoneroError::answer(self.label(), "its chain missed a hard fork").into());
        }
        Ok(blocks)
    }

    /// `None` for an answer that can't be read this way.
    async fn binary_blocks(
        &self,
        range: RangeInclusive<usize>,
    ) -> Result<Option<Vec<UnvalidatedScannableBlock>>, InterfaceError> {
        let (mut next, end) = (*range.start() as u64, *range.end() as u64);
        if next == 0 {
            return Ok(None);
        }
        let mut blocks = Vec::new();
        while next <= end {
            let left = end - next + 1;
            let request = blocks::request(next, left);
            let answer = self.daemon.bin_call(blocks::ROUTE, request, blocks::ANSWER_BYTES).await?;
            let read = blocks::read(&answer, left).filter(|read| !read.is_empty());
            drop(answer);
            let Some(read) = read else { return Ok(None) };
            next += read.len() as u64;

            // All of them. A choice among them would tell the node something about the wallet.
            let unhashed: Vec<[u8; 32]> = read.iter().flat_map(ReadBlock::unhashed).collect();
            let mut hashes = BTreeMap::new();
            for txids in unhashed.chunks(MAX_ASKED_TRANSACTIONS) {
                let answer = self.transactions(txids).await;
                let answer = answer.map_err(|error| self.transport.stash(error))?;
                let Some(found) = answer.prunable_hashes() else { return Ok(None) };
                hashes.extend(found);
            }
            for block in read {
                let Some(block) = block.complete(&hashes) else { return Ok(None) };
                blocks.push(block);
            }
        }
        Ok(Some(blocks))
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
        let answer = self.transactions(txids).await?;
        answer.pooled().ok_or_else(|| {
            MoneroError::answer(self.label(), "the node did not send transactions of its pool")
                .into()
        })
    }

    async fn transactions(&self, txids: &[[u8; 32]]) -> Result<TransactionsAnswer, NetError> {
        let hashes: Vec<String> = txids.iter().map(hex::encode).collect();
        let params = json!({ "txs_hashes": hashes, "prune": true });
        let limit = TRANSACTION_ANSWER_BYTES.saturating_mul(txids.len());
        self.rpc("get_transactions", &params, limit).await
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

/// Reads a range from its binary answer where the library would ask for every block alone.
///
/// The library checks what comes out either way: the range, that each block builds on the one
/// before, and that every transaction has the id the block gives it.
struct BlockSource<'a>(&'a DaemonEndpoint);

impl ProvidesUnvalidatedScannableBlocks for BlockSource<'_> {
    fn contiguous_scannable_blocks(
        &self,
        range: RangeInclusive<usize>,
    ) -> impl Send + Future<Output = Result<Vec<UnvalidatedScannableBlock>, InterfaceError>> {
        async move {
            if let Some(blocks) = self.0.binary_blocks(range.clone()).await? {
                return Ok(blocks);
            }
            tracing::debug!(
                target: TARGET,
                endpoint = %self.0.label(),
                "the binary blocks can't be read, so they're asked for one by one"
            );
            let daemon = &self.0.daemon;
            ProvidesUnvalidatedScannableBlocks::contiguous_scannable_blocks(daemon, range).await
        }
    }

    fn scannable_block(
        &self,
        hash: [u8; 32],
    ) -> impl Send + Future<Output = Result<UnvalidatedScannableBlock, InterfaceError>> {
        ProvidesUnvalidatedScannableBlocks::scannable_block(&self.0.daemon, hash)
    }
}

/// The library reads a transaction of version 1 whole to check it.
impl ProvidesUnvalidatedTransactions for BlockSource<'_> {
    fn transactions(
        &self,
        hashes: &[[u8; 32]],
    ) -> impl Send + Future<Output = Result<Vec<Transaction>, TransactionsError>> {
        ProvidesUnvalidatedTransactions::transactions(&self.0.daemon, hashes)
    }

    fn pruned_transactions(
        &self,
        hashes: &[[u8; 32]],
    ) -> impl Send + Future<Output = Result<Vec<PrunedTransactionWithPrunableHash>, TransactionsError>>
    {
        ProvidesUnvalidatedTransactions::pruned_transactions(&self.0.daemon, hashes)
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
    fn connect_timeout(&self) -> Duration {
        self.client.connect_timeout()
    }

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
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use jelly_core::Transport;
    use jelly_net::test_util::LoopbackHttp;
    use monero_epee::{Array, Type};
    use monero_wallet::block::BlockHeader;
    use monero_wallet::transaction::{Input, Timelock, TransactionPrefix};
    use serde::Deserialize;

    use super::*;
    use crate::epee;
    use crate::fixtures::{AnsweredBlock, blocks_answer};
    use crate::params::CHAIN;

    const NO_BATCHES: &str = r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32700,"message":""}}"#;

    async fn daemon_at<B: Into<Vec<u8>>>(
        answer: impl Fn(&str) -> B + Send + Sync + 'static,
    ) -> (LoopbackHttp, DaemonEndpoint) {
        let server = LoopbackHttp::start(move |request| ("200 OK", answer(request.path())))
            .await
            .expect("a loopback server");
        let daemon = open(&server).await;
        (server, daemon)
    }

    async fn open(server: &LoopbackHttp) -> DaemonEndpoint {
        let endpoint =
            Endpoint::parse(CHAIN, Transport::MoneroRpc, server.url()).expect("a loopback url");
        let client = HttpClient::new(None).expect("an http client");
        DaemonEndpoint::open(client, &endpoint, Duration::from_secs(5))
            .await
            .expect("the daemon answers")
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

    const RECORDED_FIRST_BLOCK: usize = 1_790_151;
    const RECORDED_LAST_BLOCK: usize = 1_790_250;

    /// What a restricted mainnet node answered on 2026-12-28 for a hundred blocks. All 353
    /// prunable hashes are zeros, and the ones from `get_transactions` are in a second file.
    struct RecordedBlocks {
        without_hashes: Vec<u8>,
        blocks: Vec<UnvalidatedScannableBlock>,
        hashes: BTreeMap<[u8; 32], [u8; 32]>,
    }

    impl RecordedBlocks {
        fn new() -> Self {
            let without_hashes =
                include_bytes!("../tests/fixtures/mainnet_blocks_without_hashes.bin").to_vec();
            let hashes = include_bytes!("../tests/fixtures/mainnet_prunable_hashes.bin");
            let read = blocks::read(&without_hashes, 1_000).expect("the recording reads");
            let txids: Vec<[u8; 32]> = read.iter().flat_map(ReadBlock::unhashed).collect();
            let (hashes, []) = hashes.as_chunks::<32>() else { panic!("a hash is 32 bytes") };
            assert_eq!((read.len(), txids.len(), hashes.len()), (100, 353, 353));
            let hashes = txids.into_iter().zip(hashes.iter().copied()).collect();
            let blocks = read.into_iter().map(|block| block.complete(&hashes).unwrap()).collect();
            Self { without_hashes, blocks, hashes }
        }

        /// As a node answers that sends them.
        fn with_hashes(&self) -> Vec<u8> {
            const FIELD: &[u8] = b"\x0dprunable_hash\x0a\x80";
            let mut answer = self.without_hashes.clone();
            let txids = self.blocks.iter().flat_map(|block| &block.block.transactions);
            let mut from = 0;
            for txid in txids {
                let rest = &answer[from..];
                let field = rest.windows(FIELD.len()).position(|bytes| bytes == FIELD).unwrap();
                from += field + FIELD.len();
                answer[from..from + 32].copy_from_slice(&self.hashes[txid]);
            }
            answer
        }

        fn answered(&self, part: Range<usize>) -> Vec<AnsweredBlock> {
            let answered = |block: &UnvalidatedScannableBlock| {
                let mut next = block.output_index_for_first_ringct_output.unwrap();
                let mut indexes_of = |count: usize| {
                    let indexes = next..next + count as u64;
                    next = indexes.end;
                    indexes.collect()
                };
                let miner = block.block.miner_transaction().prefix().outputs.len();
                let mut indexes = vec![indexes_of(miner)];
                let mut transactions = Vec::new();
                for transaction in &block.transactions {
                    let transaction = transaction.as_ref();
                    indexes.push(indexes_of(transaction.prefix().outputs.len()));
                    transactions.push((transaction.serialize(), [0; 32]));
                }
                AnsweredBlock { block: block.block.serialize(), transactions, indexes }
            };
            self.blocks[part].iter().map(answered).collect()
        }

        /// Answers the way nodes do that take no batch of JSON requests.
        ///
        /// The binary requests get `answers` in turn, and the last one from then on.
        async fn serve(self, answers: Vec<Vec<u8>>) -> (LoopbackHttp, DaemonEndpoint) {
            let miners_asked = AtomicUsize::new(0);
            let blocks_asked = AtomicUsize::new(0);
            let server = LoopbackHttp::start(move |request| {
                let call: Value = serde_json::from_str(&request.body).unwrap_or_default();
                let answer = match (request.path(), call["method"].as_str()) {
                    ("/get_blocks.bin", _) => {
                        let at = blocks_asked.fetch_add(1, Ordering::Relaxed);
                        return ("200 OK", answers[at.min(answers.len() - 1)].clone());
                    }
                    ("/get_o_indexes.bin", _) => {
                        // The body is a transaction id, and the miner's are asked for in turn.
                        let at = miners_asked.fetch_add(1, Ordering::Relaxed) % self.blocks.len();
                        let index = self.blocks[at].output_index_for_first_ringct_output;
                        return ("200 OK", output_indexes_answer(&[index.unwrap()]));
                    }
                    ("/get_transactions", _) => self.transactions(&call["txs_hashes"]),
                    ("/json_rpc", Some("get_block")) => {
                        let height = call["params"]["height"].as_u64().unwrap();
                        let at = usize::try_from(height).unwrap() - RECORDED_FIRST_BLOCK;
                        let blob = hex::encode(self.blocks[at].block.serialize());
                        json!({"jsonrpc": "2.0", "id": call["id"], "result": {"blob": blob}})
                    }
                    _ => return ("200 OK", NO_BATCHES.as_bytes().to_vec()),
                };
                ("200 OK", answer.to_string().into_bytes())
            })
            .await
            .expect("a loopback server");
            let daemon = open(&server).await;
            (server, daemon)
        }

        fn transactions(&self, asked: &Value) -> Value {
            let asked: Vec<&str> =
                asked.as_array().unwrap().iter().filter_map(Value::as_str).collect();
            assert!(asked.len() <= 100, "a restricted node refuses {} at once", asked.len());
            let mut held = BTreeMap::new();
            for block in &self.blocks {
                for (txid, transaction) in block.block.transactions.iter().zip(&block.transactions)
                {
                    held.insert(hex::encode(txid), (self.hashes[txid], transaction));
                }
            }
            let entry = |txid: &&str| {
                let (hash, transaction) = &held[*txid];
                let blob = hex::encode(transaction.as_ref().serialize());
                json!({
                    "tx_hash": txid, "in_pool": false, "as_hex": "", "pruned_as_hex": blob,
                    "prunable_hash": hex::encode(hash),
                })
            };
            json!({"status": "OK", "txs": asked.iter().map(entry).collect::<Vec<_>>()})
        }
    }

    fn output_indexes_answer(indexes: &[u64]) -> Vec<u8> {
        let count = u8::try_from(indexes.len()).unwrap() << 2;
        let values: Vec<u8> = indexes.iter().flat_map(|index| index.to_le_bytes()).collect();
        epee::request(&[
            (
                "o_indexes",
                Type::Uint64 as u8 | Array::Array as u8,
                &[&[count], &values[..]].concat(),
            ),
            ("status", Type::String as u8, b"\x08OK"),
        ])
    }

    /// By route, since `daemon` was opened.
    fn counted(server: &LoopbackHttp, before: usize) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for request in server.requests().iter().skip(before) {
            *counts.entry(request.path().to_owned()).or_default() += 1;
        }
        counts
    }

    #[tokio::test]
    async fn bug_a_hundred_blocks_without_prunable_hashes_take_five_requests() {
        const RANGE: RangeInclusive<usize> = RECORDED_FIRST_BLOCK..=RECORDED_LAST_BLOCK;
        let recorded = RecordedBlocks::new();
        let (answer, whole_answer) = (recorded.without_hashes.clone(), recorded.with_hashes());
        let txids: Vec<String> = recorded
            .blocks
            .iter()
            .flat_map(|block| &block.block.transactions)
            .map(hex::encode)
            .collect();
        let (server, daemon) = recorded.serve(vec![answer]).await;

        let opened = server.requests().len();
        let library = ProvidesScannableBlocks::contiguous_scannable_blocks(&daemon.daemon, RANGE);
        let by_library = library.await.unwrap();
        let expected = [
            ("/get_blocks.bin", 1),
            ("/get_o_indexes.bin", 100),
            ("/get_transactions", 79),
            ("/json_rpc", 100),
        ];
        let expected = expected.map(|(route, count)| (route.to_owned(), count));
        assert_eq!(counted(&server, opened), BTreeMap::from(expected), "the library alone");

        let before = server.requests().len();
        let blocks = daemon.scannable_blocks(RANGE).await.unwrap();
        let expected = [("/get_blocks.bin", 1), ("/get_transactions", 4)];
        let expected = expected.map(|(route, count)| (route.to_owned(), count));
        assert_eq!(counted(&server, before), BTreeMap::from(expected));
        assert!(blocks == by_library, "both ways read the same blocks");

        // Leaving any out would tell the node something about the wallet.
        let asked: Vec<String> = server.requests()[before + 1..]
            .iter()
            .flat_map(|request| {
                let call: Value = serde_json::from_str(&request.body).unwrap();
                serde_json::from_value::<Vec<String>>(call["txs_hashes"].clone()).unwrap()
            })
            .collect();
        assert_eq!(asked, txids, "every transaction of the range, in the order of the chain");

        // A node that sends the hashes is asked for nothing else.
        let (server, daemon) = RecordedBlocks::new().serve(vec![whole_answer]).await;
        let opened = server.requests().len();
        let library = ProvidesScannableBlocks::contiguous_scannable_blocks(&daemon.daemon, RANGE);
        assert!(
            library.await.unwrap() == blocks,
            "the output indexes are where the library has them"
        );
        let whole = daemon.scannable_blocks(RANGE).await.unwrap();
        assert!(whole == blocks, "and so are the rest");
        assert_eq!(counted(&server, opened), BTreeMap::from([("/get_blocks.bin".to_owned(), 2)]));
    }

    #[tokio::test]
    async fn blocks_past_the_range_are_ignored_and_ones_short_of_it_asked_for() {
        const LAST_BLOCK: usize = RECORDED_FIRST_BLOCK + 39;
        let recorded = RecordedBlocks::new();
        let in_range = |blocks: &[UnvalidatedScannableBlock]| {
            blocks.iter().map(|block| block.transactions.len()).sum::<usize>()
        };
        let wanted = in_range(&recorded.blocks[..40]);
        let answer = recorded.without_hashes.clone();
        let (server, daemon) = recorded.serve(vec![answer]).await;
        let opened = server.requests().len();
        let blocks = daemon.scannable_blocks(RECORDED_FIRST_BLOCK..=LAST_BLOCK).await.unwrap();
        assert_eq!(blocks.len(), 40, "an old node sends as many as fit");
        let asked: usize = server.requests()[opened + 1..]
            .iter()
            .map(|request| request.body.matches(',').count())
            .sum();
        assert_eq!(asked, wanted, "one comma each, the last before `prune`");

        let recorded = RecordedBlocks::new();
        let answers = [0..25, 25..40].map(|part| blocks_answer(&recorded.answered(part))).to_vec();
        let (server, daemon) = recorded.serve(answers).await;
        let opened = server.requests().len();
        let again = daemon.scannable_blocks(RECORDED_FIRST_BLOCK..=LAST_BLOCK).await.unwrap();
        assert!(again == blocks, "a node stops at its limit, and the rest comes after");
        let requests = server.requests();
        let binary: Vec<&str> = requests[opened..]
            .iter()
            .filter(|request| request.path() == "/get_blocks.bin")
            .map(|request| request.body.as_str())
            .collect();
        // Block 1790176, which is 0x1b50e0, is no valid UTF-8, so this reads the count after it.
        let [_, second] = binary[..] else { panic!("two requests, not {}", binary.len()) };
        assert!(second.ends_with("max_block_count\u{5}\u{f}\0\0\0\0\0\0\0"), "{second:?}");
    }

    #[tokio::test]
    async fn a_false_transaction_hash_or_chain_is_refused() {
        const RANGE: RangeInclusive<usize> = RECORDED_FIRST_BLOCK..=RECORDED_FIRST_BLOCK + 9;
        let recorded = RecordedBlocks::new;
        let first_txid = recorded().blocks[0].block.transactions[0];

        let mut other_hash = recorded();
        other_hash.hashes.insert(first_txid, [1; 32]);
        let honest = other_hash.without_hashes.clone();

        let mut other_transaction = recorded().answered(0..10);
        // The last bytes are a commitment.
        *other_transaction[0].transactions[0].0.last_mut().unwrap() ^= 1;

        let mut other_block = recorded().answered(0..10);
        other_block[4] = recorded().answered(50..51).remove(0);
        let mut gap = recorded().answered(0..11);
        gap.remove(5);
        for (case, node, answer) in [
            ("a hash of nothing", other_hash, honest),
            ("another commitment", recorded(), blocks_answer(&other_transaction)),
            ("a block from elsewhere", recorded(), blocks_answer(&other_block)),
            ("a block left out", recorded(), blocks_answer(&gap)),
        ] {
            let (_server, daemon) = node.serve(vec![answer]).await;
            let refused = daemon.scannable_blocks(RANGE).await.map(drop);
            assert!(matches!(refused, Err(NetError::Protocol { .. })), "{case}: {refused:?}");
        }
        let (_server, daemon) = recorded().serve(vec![recorded().without_hashes]).await;
        assert_eq!(daemon.scannable_blocks(RANGE).await.unwrap().len(), 10, "as it was sent");
    }

    #[tokio::test]
    async fn blocks_in_an_answer_of_another_shape_are_asked_for_one_by_one() {
        const RANGE: RangeInclusive<usize> = RECORDED_FIRST_BLOCK..=RECORDED_FIRST_BLOCK + 9;
        let recorded = RecordedBlocks::new();
        let mut answer = recorded.without_hashes.clone();
        let name = b"output_indices";
        let at = answer.windows(name.len()).rposition(|bytes| bytes == name).unwrap();
        answer[at] = b'x';
        let honest = recorded.without_hashes.clone();
        let (server, daemon) = recorded.serve(vec![answer]).await;
        let opened = server.requests().len();
        let blocks = daemon.scannable_blocks(RANGE).await.unwrap();
        let counts = counted(&server, opened);
        assert_eq!((counts["/json_rpc"], counts["/get_o_indexes.bin"]), (10, 10), "{counts:?}");
        let (_server, daemon) = RecordedBlocks::new().serve(vec![honest]).await;
        assert!(daemon.scannable_blocks(RANGE).await.unwrap() == blocks, "the same blocks");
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
