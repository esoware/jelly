use std::collections::VecDeque;
use std::fmt;
use std::future::pending;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    ChainAdapter, ChainError, ChainSyncProgress, Clock, CursorStore, Deadline, EventSink, FeeQuote,
    KeyMaterial, SignedTx, Subaddresses, TxId, TxRequest, UnsignedTx, WatchedAddress, sole_key,
};
use parking_lot::{Mutex, RwLock};
use tokio::sync::Mutex as AsyncMutex;
use zeroize::Zeroizing;

use crate::account::MoneroAccount;
use crate::broadcast::BroadcastReply;
use crate::config::MoneroConfig;
use crate::cursor::Blobs;
use crate::decoys::{Candidate, Distribution, OutputPlace, RingMaker};
use crate::error::MoneroError;
use crate::fee::FeeLadder;
use crate::node::{Delivery, MoneroNode, broadcast_through_ring};
use crate::params::{ASSET, check_chain};
use crate::pending::InFlight;
use crate::select::{Coin, Selection, Shortfall, select};
use crate::send::Request;
use crate::sign::{Signed, parse_signed, sign};
use crate::state::{OwnedOutput, ScanState, timelock_now_secs};
use crate::subaddress::Subaddress;
use crate::sync::{Carried, Pass, Passed};
use crate::watched::Watched;
use crate::{fee, send, sync};

const TARGET: &str = "jelly::monero::adapter";

/// Nothing is reserved before broadcast, so dropping the oldest signature leaks nothing.
const MAX_AWAITING_BROADCAST: usize = 8;

const MAX_RING_LAG_BLOCKS: u64 = 10;

const FEE_TTL: Duration = Duration::from_secs(120);
const DISTRIBUTION_TTL: Duration = Duration::from_secs(600);

/// Has no `PendingTracker`. Builds reserve nothing, so two builds can share inputs, and a
/// broadcast reserves its inputs before it sends.
pub struct MoneroAdapter {
    node: Arc<dyn MoneroNode>,
    account: Arc<MoneroAccount>,
    config: MoneroConfig,
    blobs: Blobs,
    clock: Arc<dyn Clock>,
    state: Mutex<ScanState>,
    watched: RwLock<Arc<Watched>>,
    awaiting_broadcast: Mutex<VecDeque<Signed>>,
    fees: AsyncMutex<Option<Cached<FeeLadder>>>,
    distribution: AsyncMutex<Option<Cached<Arc<Distribution>>>>,
    /// Two builds at once could draw a ring each for one coin.
    building: AsyncMutex<()>,
    /// Its lock also makes `sync` single-flight.
    carried: AsyncMutex<Carried>,
    should_go_on: AtomicBool,
}

struct FirstAttempt<'a> {
    state: &'a Mutex<ScanState>,
    txid: [u8; 32],
    is_reserved: bool,
}

impl Drop for FirstAttempt<'_> {
    fn drop(&mut self) {
        let mut guard = self.state.lock();
        if !self.is_reserved {
            guard.sends_mut().forget(&self.txid);
        }
        guard.sends_mut().end_first_attempt(&self.txid);
    }
}

#[derive(Debug)]
struct Cached<T> {
    value: T,
    /// Counts from the answer, since a slow one could outlast its own window.
    expires: Deadline,
}

impl fmt::Debug for MoneroAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock();
        f.debug_struct("MoneroAdapter")
            .field("account", &self.account)
            .field("watched", &self.watched.read().len())
            .field("in_flight", &guard.sends().in_flight_count())
            .field("synced_height", &guard.synced_height())
            .field("tip", &guard.tip_height())
            .finish_non_exhaustive()
    }
}

impl MoneroAdapter {
    /// A `restore_height` above the wallet's birthday misses funds silently. Pass zero
    /// when unsure.
    pub async fn new(
        node: Arc<dyn MoneroNode>,
        account: MoneroAccount,
        config: MoneroConfig,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
        restore_height: u64,
    ) -> Result<Self, ChainError> {
        let blobs = Blobs::new(cursors);
        let state = blobs
            .restore(
                account.public_spend(),
                restore_height,
                (config.lookahead_major, config.lookahead_minor),
            )
            .await?;
        let carried = AsyncMutex::new(Carried::new(&config));
        Ok(Self {
            node,
            account: Arc::new(account),
            config,
            blobs,
            clock,
            state: Mutex::new(state),
            watched: RwLock::new(Arc::default()),
            awaiting_broadcast: Mutex::new(VecDeque::new()),
            fees: AsyncMutex::new(None),
            distribution: AsyncMutex::new(None),
            building: AsyncMutex::new(()),
            carried,
            should_go_on: AtomicBool::new(false),
        })
    }

    #[cfg(feature = "test-util")]
    pub(crate) const fn state(&self) -> &Mutex<ScanState> {
        &self.state
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    fn widen_to(&self, wanted: impl IntoIterator<Item = Subaddress>) -> bool {
        let mut guard = self.state.lock();
        let mut has_widened = false;
        for subaddress in wanted {
            has_widened |= guard.widen(subaddress, self.config.lookahead());
        }
        has_widened
    }

    async fn ladder(&self) -> Result<FeeLadder, MoneroError> {
        let mut guard = self.fees.lock().await;
        if let Some(cached) = guard.as_ref()
            && !cached.expires.is_expired(self.clock.as_ref())
        {
            return Ok(cached.value.clone());
        }
        let ladder = self.node.fee_ladder().await?;
        let expires = self.clock.deadline_in(FEE_TTL);
        *guard = Some(Cached { value: ladder.clone(), expires });
        Ok(ladder)
    }

    async fn distribution(&self, major: u32) -> Result<Arc<Distribution>, MoneroError> {
        let mut guard = self.distribution.lock().await;
        let oldest_height = self.state.lock().tip_height().saturating_sub(MAX_RING_LAG_BLOCKS);
        if let Some(cached) = guard.as_ref()
            && !cached.expires.is_expired(self.clock.as_ref())
            && cached.value.height() >= oldest_height
        {
            let has_unlocked_since = self.state.lock().has_unlocked_since(
                major,
                cached.value.height(),
                timelock_now_secs(self.clock.as_ref()),
            );
            if !has_unlocked_since {
                return Ok(Arc::clone(&cached.value));
            }
        }
        // A node that hasn't reached this height refuses it, and the pool asks the next one.
        let height = self.node.tip_height().await?.max(oldest_height);
        let own: Vec<OutputPlace> = {
            let guard = self.state.lock();
            let now_secs = timelock_now_secs(self.clock.as_ref());
            guard
                .spendable_outputs(major, height, now_secs)
                .into_iter()
                .map(OwnedOutput::place)
                .collect()
        };
        let fetched = Arc::new(self.node.distribution(height, &own).await?);
        let expires = self.clock.deadline_in(DISTRIBUTION_TTL);
        *guard = Some(Cached { value: Arc::clone(&fetched), expires });
        Ok(fetched)
    }

    async fn forget_distribution(&self, failed: &Arc<Distribution>) {
        let mut guard = self.distribution.lock().await;
        if guard.as_ref().is_some_and(|cached| Arc::ptr_eq(&cached.value, failed)) {
            *guard = None;
        }
    }

    /// Judges spendability at `ring_height`. An input still locked there would be newer
    /// than every decoy in its ring.
    fn plan(
        &self,
        parsed: &Request,
        ladder: &FeeLadder,
        ring_height: u64,
    ) -> Result<send::Plan, MoneroError> {
        let (priority, rate) = ladder.resolve(parsed.fee)?;
        let Subaddress { major, minor } = parsed.subaddress;
        let from = self.account.address(major, minor);
        let now = timelock_now_secs(self.clock.as_ref());
        let guard = self.state.lock();
        let spendable_outputs = guard.spendable_outputs(major, ring_height, now);
        let coins: Vec<Coin> = spendable_outputs.iter().copied().map(Coin::from).collect();
        let Selection { coins: chosen, input_count, left_out } =
            select(&coins, parsed.subaddress, parsed.target_piconero, rate, self.config.max_inputs)
                .map_err(|shortfall| match shortfall {
                    Shortfall::Funds { needed, available } => {
                        MoneroError::InsufficientFunds { asset: ASSET, needed, available }
                    }
                    Shortfall::Inputs => {
                        MoneroError::TooManyInputs { maximum: self.config.max_inputs }
                    }
                })?;
        let candidates = chosen
            .into_iter()
            .map(|at| {
                let owned = spendable_outputs[at];
                let key_image = owned.key_image();
                Candidate {
                    place: owned.place(),
                    subaddress: owned.subaddress(),
                    output: owned.output().clone(),
                    key_image,
                    ring: guard.sends().rings().get(&key_image).cloned(),
                }
            })
            .collect();
        Ok(send::Plan {
            recipient: parsed.recipient,
            from,
            subaddress: parsed.subaddress,
            target_piconero: parsed.target_piconero,
            priority,
            rate,
            candidates,
            input_count,
            left_out,
            balance: guard.account_balance(major, ring_height, now),
            scan_gap: ring_height.max(guard.tip_height()).saturating_sub(guard.synced_height()),
        })
    }

    fn remember_signed(&self, signed: Signed) {
        let mut guard = self.awaiting_broadcast.lock();
        guard.retain(|known| known.txid != signed.txid);
        guard.push_back(signed);
        while guard.len() > MAX_AWAITING_BROADCAST {
            guard.pop_front();
        }
    }

    fn take_signed(&self, txid: &[u8; 32]) -> Option<Signed> {
        let mut guard = self.awaiting_broadcast.lock();
        let position = guard.iter().position(|known| known.txid == *txid)?;
        guard.remove(position)
    }

    /// Must finish before the broadcast. A crash between sending and recording would
    /// leave the inputs unreserved for a second send.
    async fn reserve(
        &self,
        txid: &[u8; 32],
    ) -> Result<Option<(FirstAttempt<'_>, String)>, MoneroError> {
        // Taken before the send is tracked, and so released after a failure drops it. A
        // pass writing in between would store a send the user is told never went out.
        let writer = self.blobs.sends_writer().await;
        let Some(signed) = self.take_signed(txid) else { return Ok(None) };
        let Signed {
            tx,
            txid,
            tx_key,
            endpoint,
            key_images,
            build_height,
            amount_piconero,
            recipient,
            subaddress,
        } = signed;
        let ring_endpoint = endpoint.clone();
        {
            let mut guard = self.state.lock();
            // The scan tip can predate this unlock, and the budget counts from now.
            let sent_at_height = guard.tip_height().max(build_height);
            guard.sends_mut().begin_first_attempt(InFlight {
                txid,
                key_images,
                raw: tx.raw.as_bytes().to_vec(),
                sent_at_height,
                amount_piconero,
                recipient,
                subaddress,
                tx_key: Some(tx_key),
                endpoint,
                offered_at_height: None,
            });
        }
        let mut attempt = FirstAttempt { state: &self.state, txid, is_reserved: false };
        if let Err(error) = writer.write(&self.state).await {
            drop(attempt);
            // The failed write may have landed, and must not send the payment at the next start.
            let _ = writer.write(&self.state).await;
            return Err(error);
        }
        attempt.is_reserved = true;
        Ok(Some((attempt, ring_endpoint)))
    }
}

#[async_trait]
impl ChainAdapter for MoneroAdapter {
    async fn set_watch_set(&self, addresses: &[WatchedAddress]) -> Result<(), ChainError> {
        let watched = Watched::from(addresses);
        // Lock order is state, then watched.
        let has_widened = self.widen_to(watched.subaddresses());
        {
            let mut guard = self.state.lock();
            for subaddress in watched.subaddresses() {
                guard.note_listed(subaddress);
            }
        }
        *self.watched.write() = Arc::new(watched);
        if has_widened {
            tracing::info!(
                target: TARGET,
                "a monero subaddress fell outside the scanned window; reading the blocks again"
            );
            self.blobs.write_scan(&self.state).await?;
        }
        Ok(())
    }

    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        let mut carried = self.carried.lock().await;
        self.should_go_on.store(false, Ordering::Release);
        let watched = Arc::clone(&self.watched.read());
        let pass = Pass {
            node: &self.node,
            account: &self.account,
            config: &self.config,
            state: &self.state,
            blobs: &self.blobs,
            clock: &self.clock,
            events,
            deadline,
            watched: &watched,
        };
        let Passed { progress, should_go_on } = sync::run(&pass, &mut carried).await?;
        self.should_go_on.store(should_go_on, Ordering::Release);
        Ok(progress)
    }

    async fn wait_activity(&self) {
        if !self.should_go_on.load(Ordering::Acquire) {
            pending::<()>().await;
        }
    }

    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        let parsed = Request::parse(request, &self.watched.read())?;
        let ladder = self.ladder().await?;
        // Same outputs and order as a build, but judged at the scan tip so a quote never
        // waits for a distribution.
        let coins: Vec<Coin> = {
            let guard = self.state.lock();
            guard
                .spendable_outputs(
                    parsed.subaddress.major,
                    guard.tip_height(),
                    timelock_now_secs(self.clock.as_ref()),
                )
                .into_iter()
                .map(Coin::from)
                .collect()
        };
        let (_, rate) = ladder.resolve(parsed.fee)?;
        let Request { subaddress, target_piconero, .. } = parsed;
        Ok(fee::quote(&self.config, &ladder, rate, &coins, subaddress, target_piconero))
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let parsed = Request::parse(request, &self.watched.read())?;
        let ladder = self.ladder().await?;
        let distribution = self.distribution(parsed.subaddress.major).await?;
        // Before the plan reads the stored rings.
        let _turn = self.building.lock().await;
        let plan = self.plan(&parsed, &ladder, distribution.height())?;
        let rings = RingMaker {
            node: self.node.as_ref(),
            distribution: &distribution,
            state: &self.state,
            blobs: &self.blobs,
        };
        let built = send::build(&rings, &self.config, &self.account, &plan).await;
        if let Err(error) = &built
            && error.is_ring_node_fault()
        {
            self.forget_distribution(&distribution).await;
        }
        Ok(built?)
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        let key = sole_key(keys)?;
        let tip = self.state.lock().tip_height();
        let signed = sign(&self.account, tx, key, tip, self.config.max_payload_age_blocks)?;
        let answer = signed.tx.clone();
        self.remember_signed(signed);
        Ok(answer)
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<(), ChainError> {
        check_chain(tx.chain())?;
        let transaction = parse_signed(tx.raw.as_bytes())?;
        let txid = transaction.hash();

        let (first_attempt, endpoint) = if let Some((attempt, endpoint)) =
            self.reserve(&txid).await?
        {
            (Some(attempt), endpoint)
        } else {
            let guard = self.state.lock();
            let sends = guard.sends();
            let send = sends.to_follow_up().find(|send| send.txid == txid).ok_or_else(|| {
                // It may have landed, or may yet if its first attempt is still out.
                if sends.sent_from(&txid).is_some() {
                    ChainError::unresolved(MoneroError::NotSignedHere)
                } else {
                    MoneroError::NotSignedHere.into()
                }
            })?;
            if send.has_landed(&guard) {
                return Ok(());
            }
            (None, send.endpoint.clone())
        };

        let delivered = broadcast_through_ring(self.node.as_ref(), &endpoint, &transaction).await;
        let (error, is_absent) = match delivered {
            Ok(Delivery { reply: BroadcastReply::Accepted, .. }) => {
                return Ok(());
            }
            Ok(Delivery { reply: BroadcastReply::Refused(rejection), can_be_held_elsewhere }) => {
                (MoneroError::Rejected(rejection), !can_be_held_elsewhere)
            }
            Err(error) => {
                let is_unsent = error.is_unsent();
                (error, is_unsent)
            }
        };
        // No node holds it only if none could have read it before either.
        if first_attempt.is_none() || !is_absent {
            return Err(ChainError::unresolved(error));
        }
        let writer = self.blobs.sends_writer().await;
        let released = self.state.lock().sends_mut().forget(&txid);
        if let Err(unwritten) = writer.write(&self.state).await {
            tracing::warn!(
                target: TARGET,
                error = %unwritten,
                "a refused monero transaction could not be released on disk"
            );
            // The next session would find it stored and send it again.
            if let Some(send) = released {
                self.state.lock().sends_mut().track(send);
            }
            return Err(ChainError::unresolved(error));
        }
        Err(error.into())
    }

    fn tx_key(&self, txid: &TxId) -> Option<Zeroizing<String>> {
        check_chain(txid.chain()).ok()?;
        let mut hash = [0; 32];
        hex::decode_to_slice(txid.value(), &mut hash).ok()?;
        let guard = self.state.lock();
        let key = guard.sends().tx_key(&hash)?;
        Some(key.with_bytes(|bytes| Zeroizing::new(hex::encode(bytes))))
    }

    fn subaddresses(&self) -> Option<&dyn Subaddresses> {
        Some(self)
    }
}

#[async_trait]
impl Subaddresses for MoneroAdapter {
    async fn register_window(&self, major: u32, minor: u32) -> Result<(), ChainError> {
        if self.widen_to([Subaddress::new(major, minor)]) {
            self.blobs.write_scan(&self.state).await?;
        }
        Ok(())
    }

    fn unlisted(&self) -> Vec<(u32, RangeInclusive<u32>)> {
        self.state.lock().unlisted().into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        RawTx, SystemClock, Transport,
        test_util::{FakeEventSink, MemoryCursorStore},
    };
    use jelly_net::{Endpoint, HttpClient, NetRuntime, PacerPolicy, test_util::LoopbackHttp};
    use monero_wallet::transaction::{Input, Timelock, Transaction, TransactionPrefix};
    use serde_json::{Value, json};

    use super::*;
    use crate::daemon::MoneroConnector;
    use crate::fixtures::{account, compressed, distributions_answer};
    use crate::node::{NodeChoice, PooledNode};
    use crate::params::CHAIN;

    const HEIGHT: u64 = 3_000_000;
    const GENESIS: &str = "418015bb9ae982a1975da7d79277c2705727a56894ba0fb246adaabb1f4632e3";
    const SUBMIT: &str = "/send_raw_transaction";
    /// monerod's epee answer to a range that ends past its tip, a lone `status` of `Failed`.
    const FAILED: &str = "\x01\x11\x01\x01\x01\x01\x02\x01\x01\x04\x06status\x0a\x18Failed";

    async fn daemon(
        height: u64,
        is_synchronized: bool,
        submit_status: &'static str,
    ) -> LoopbackHttp {
        LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).unwrap_or_default();
            let body = match (request.path(), call["method"].as_str()) {
                ("/json_rpc", Some("get_info")) => json!({"jsonrpc": "2.0", "id": 1, "result": {
                    "status": "OK",
                    "nettype": "mainnet",
                    "height": height,
                    "target_height": if is_synchronized { 0 } else { HEIGHT },
                    "synchronized": is_synchronized,
                }}),
                ("/json_rpc", Some("on_get_block_hash")) => {
                    json!({"jsonrpc": "2.0", "id": 1, "result": GENESIS})
                }
                ("/json_rpc", _) => json!({"id": 0, "error": {"code": -32_700, "message": ""}}),
                ("/get_height", _) => json!({"status": "OK", "height": height}),
                ("/get_transactions", _) => {
                    json!({"status": "OK", "missed_tx": call["txs_hashes"]})
                }
                (SUBMIT, _) => json!({"status": submit_status}),
                ("/get_blocks.bin" | "/get_output_distribution.bin", _) => {
                    return ("200 OK", FAILED.to_owned());
                }
                _ => return ("404 Not Found", String::new()),
            };
            ("200 OK", body.to_string())
        })
        .await
        .expect("a loopback server")
    }

    fn pooled(daemons: &[&LoopbackHttp]) -> (Arc<NetRuntime>, PooledNode) {
        let runtime = NetRuntime::with_pacing(Arc::new(SystemClock), PacerPolicy::UNTHROTTLED);
        let client = HttpClient::new(None).expect("an http client");
        let connector = MoneroConnector::new(client, Duration::from_secs(5));
        let endpoints = daemons
            .iter()
            .map(|daemon| {
                Endpoint::parse(CHAIN, Transport::MoneroRpc, daemon.url()).expect("a loopback url")
            })
            .collect();
        let pool = runtime.pool(CHAIN, Transport::MoneroRpc, Arc::new(connector), endpoints);
        (runtime, PooledNode::new(Arc::new(pool)))
    }

    async fn adapter(daemons: &[&LoopbackHttp]) -> MoneroAdapter {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let (_, node) = pooled(daemons);
        let node = Arc::new(node);
        let cursors = Arc::new(MemoryCursorStore::new());
        MoneroAdapter::new(node, account(), MoneroConfig::default(), cursors, clock, HEIGHT)
            .await
            .expect("the adapter builds")
    }

    #[tokio::test]
    async fn bug_a_send_a_busy_ring_node_turned_away_is_offered_to_another() {
        // Until it has synced, monerod's `CHECK_CORE_READY` answers BUSY to a submitted
        // transaction, but it still serves rings.
        let busy = daemon(HEIGHT, true, "BUSY").await;
        let ready = daemon(HEIGHT, true, "OK").await;
        let adapter = adapter(&[&busy, &ready]).await;
        let prefix = TransactionPrefix {
            additional_timelock: Timelock::None,
            inputs: vec![Input::Gen(1)],
            outputs: Vec::new(),
            extra: Vec::new(),
        };
        let tx: Transaction = Transaction::V2 { prefix, proofs: None };
        adapter.state.lock().sends_mut().track(InFlight {
            txid: tx.hash(),
            key_images: Vec::new(),
            raw: tx.serialize(),
            sent_at_height: HEIGHT,
            amount_piconero: 1_000,
            recipient: "4AAA".to_owned(),
            subaddress: Subaddress::PRIMARY,
            tx_key: None,
            endpoint: busy.url().to_owned(),
            offered_at_height: None,
        });

        let raw = RawTx::from_bytes(tx.serialize());
        let txid = TxId::new(CHAIN, hex::encode(tx.hash()));
        let sent = adapter.broadcast(&SignedTx { raw, txid }).await;
        for _ in 0..3 {
            let _outcome = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
        }
        assert!(
            ready.requests().iter().any(|request| request.path() == SUBMIT),
            "expected the ready node to be offered a payment the busy one never read, but nothing \
             was submitted to it and the broadcast answered {sent:?}"
        );
    }

    /// Answers for the outputs of the last blocks before [`HEIGHT`].
    async fn counting(counts: &[u64]) -> LoopbackHttp {
        let start = HEIGHT - counts.len() as u64;
        let counts = compressed(counts);
        LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).unwrap_or_default();
            let result = match (request.path(), call["method"].as_str()) {
                ("/get_output_distribution.bin", _) => {
                    let data = ("compressed_data", counts.as_slice());
                    return ("200 OK", distributions_answer(1, 0, 0, start, data));
                }
                (_, Some("get_info")) => json!({
                    "status": "OK", "nettype": "mainnet", "height": HEIGHT, "synchronized": true,
                }),
                (_, Some("on_get_block_hash")) => json!(GENESIS),
                _ => {
                    let refused = json!({"id": 0, "error": {"code": -32_700, "message": ""}});
                    return ("200 OK", refused.to_string().into_bytes());
                }
            };
            let answer = json!({"jsonrpc": "2.0", "id": 1, "result": result});
            ("200 OK", answer.to_string().into_bytes())
        })
        .await
        .expect("a loopback server")
    }

    #[tokio::test]
    async fn bug_a_node_whose_counts_leave_out_a_coin_is_passed_over() {
        // Blocks with ten outputs each, and the coin in the fifth of the last twenty.
        let honest = [10; 20];
        let mut flat = honest;
        flat[3..].fill(0);
        let coin = OutputPlace { height: HEIGHT - 16, index: 45 };
        let (short, whole) = (counting(&flat).await, counting(&honest).await);
        let (_runtime, node) = pooled(&[&short, &whole]);
        let fetched = node.distribution(HEIGHT - 1, &[coin]).await.unwrap();
        assert_eq!(fetched.endpoint(), whole.url(), "the ring comes from the honest node");

        // Two nodes that agree mean that the coin is the one placed wrongly, which a build finds.
        let more = [counting(&honest).await, counting(&honest).await, counting(&honest).await];
        let (_runtime, node) = pooled(&more.each_ref());
        let misplaced = OutputPlace { index: 1_000, ..coin };
        let fetched = node.distribution(HEIGHT - 1, &[misplaced]).await.unwrap();
        assert_eq!(fetched.endpoint(), more[1].url());
        let asked = |server: &LoopbackHttp| {
            server.requests().iter().any(|request| request.path().ends_with("distribution.bin"))
        };
        assert_eq!(more.each_ref().map(asked), [true, true, false]);
    }

    #[tokio::test]
    async fn the_only_node_is_followed_even_while_it_is_still_syncing() {
        let syncing = daemon(HEIGHT - 5, false, "BUSY").await;
        let adapter = adapter(&[&syncing]).await;
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert_eq!(progress.tip_height, Some(HEIGHT - 6));
    }

    #[tokio::test]
    async fn bug_a_node_that_is_still_syncing_is_passed_over_for_one_that_has_synced() {
        let syncing = daemon(1_000_000, false, "BUSY").await;
        let synced = daemon(HEIGHT, true, "OK").await;
        let adapter = adapter(&[&syncing, &synced]).await;
        let progress = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.unwrap();
        assert_eq!(
            progress.tip_height,
            Some(HEIGHT - 1),
            "expected the wallet to follow the node that has synced, but it followed one that \
             reports itself two million blocks short: {progress:?}"
        );
    }

    const UNTRIED_PERMILLE: u16 = 750;

    #[tokio::test]
    async fn bug_a_node_that_is_catching_up_is_not_failed_for_the_blocks_it_lacks() {
        let syncing = daemon(HEIGHT - 5, false, "BUSY").await;
        let synced = daemon(HEIGHT, true, "OK").await;
        let (runtime, node) = pooled(&[&syncing, &synced]);
        let tip = node.tip_height().await.unwrap();
        node.blocks(NodeChoice::Any, tip - 1..=tip).await.expect_err("the fake serves no blocks");
        node.distribution(tip, &[]).await.expect_err("nor a distribution");
        let score =
            |daemon: &LoopbackHttp| runtime.health().entry(CHAIN, daemon.url()).score_permille;
        assert!(score(&syncing) >= UNTRIED_PERMILLE, "it lacks only what it has yet to download");
        assert!(score(&synced) < UNTRIED_PERMILLE, "a node at the tip has no such excuse");
    }
}
