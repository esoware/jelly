use std::collections::VecDeque;
use std::fmt;
use std::future::pending;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, ChainAdapter, ChainError, ChainSyncProgress, Clock, CursorStore, Deadline, EventSink,
    FeeQuote, KeyMaterial, SignedTx, Subaddresses, TxId, TxRequest, UnsignedTx, WatchedAddress,
    duration_millis, sole_key,
};
use monero_interface::FeeRate;
use parking_lot::{Mutex, RwLock};
use tokio::sync::Mutex as AsyncMutex;
use tokio::try_join;

use crate::account::MoneroAccount;
use crate::broadcast::BroadcastReply;
use crate::config::MoneroConfig;
use crate::cursor::Blobs;
use crate::decoys::{Distribution, RingMaker};
use crate::error::MoneroError;
use crate::fee::{FeeLadder, MoneroPriority};
use crate::node::{Delivery, MoneroNode, broadcast_through_ring};
use crate::params::check_chain;
use crate::pending::InFlight;
use crate::sign::{parse_signed, sign};
use crate::state::{OwnedOutput, ScanState, timelock_now_secs};
use crate::subaddress::Subaddress;
use crate::sync::{Carried, Pass};
use crate::watched::Watched;
use crate::{fee, send, sync};

const TARGET: &str = "jelly::monero::adapter";

/// Nothing is reserved before broadcast, so dropping the oldest signature leaks nothing.
const MAX_AWAITING_BROADCAST: usize = 8;

const MAX_RING_LAG_BLOCKS: u64 = 10;

const FEE_TTL: Duration = Duration::from_secs(120);
const DISTRIBUTION_TTL: Duration = Duration::from_secs(600);
const LOOKAHEAD_STEP: u32 = 200;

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
    awaiting_broadcast: Mutex<VecDeque<InFlight>>,
    fees: AsyncMutex<Option<Cached<FeeLadder>>>,
    distribution: AsyncMutex<Option<Cached<Arc<Distribution>>>>,
    /// Its lock also makes `sync` single-flight.
    carried: AsyncMutex<Carried>,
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
    at_millis: u64,
}

impl<T> Cached<T> {
    fn is_fresh(&self, now_millis: u64, ttl: Duration) -> bool {
        now_millis.saturating_sub(self.at_millis) < duration_millis(ttl)
    }
}

struct RingSource {
    distribution: Arc<Distribution>,
    is_kept: bool,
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
    ///
    /// `generated_at_unix_secs` lets the first scan start later, closer to that time. Pass it only
    /// for a phrase Jelly generated then, while `restore_height` is still the one it started with.
    pub async fn new(
        node: Arc<dyn MoneroNode>,
        account: MoneroAccount,
        config: MoneroConfig,
        cursors: Arc<dyn CursorStore>,
        clock: Arc<dyn Clock>,
        restore_height: u64,
        generated_at_unix_secs: Option<i64>,
    ) -> Result<Self, ChainError> {
        let blobs = Blobs::new(cursors);
        let (public_spend, lookahead) = (account.public_spend(), config.lookahead());
        let state =
            blobs.restore(public_spend, restore_height, generated_at_unix_secs, lookahead).await?;
        let carried = AsyncMutex::new(Carried::new(&config, generated_at_unix_secs));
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
            carried,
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
            has_widened |= guard.widen(subaddress, LOOKAHEAD_STEP);
        }
        if has_widened {
            guard.read_again();
        }
        has_widened
    }

    async fn ladder(&self) -> Result<FeeLadder, MoneroError> {
        let mut guard = self.fees.lock().await;
        let now_millis = self.clock.elapsed_millis();
        if let Some(cached) = guard.as_ref()
            && cached.is_fresh(now_millis, FEE_TTL)
        {
            return Ok(cached.value.clone());
        }
        let ladder = self.node.fee_ladder().await?;
        *guard = Some(Cached { value: ladder.clone(), at_millis: self.clock.elapsed_millis() });
        Ok(ladder)
    }

    async fn ring_source(&self, major: u32) -> Result<RingSource, MoneroError> {
        let mut guard = self.distribution.lock().await;
        let now_millis = self.clock.elapsed_millis();
        let oldest_height = self.state.lock().tip_height().saturating_sub(MAX_RING_LAG_BLOCKS);
        if let Some(cached) = guard.as_ref()
            && cached.is_fresh(now_millis, DISTRIBUTION_TTL)
            && cached.value.height() >= oldest_height
            && !self.node.is_cooling_down(cached.value.endpoint())
        {
            let has_unlocked_since = self.state.lock().has_unlocked_since(
                major,
                cached.value.height(),
                timelock_now_secs(self.clock.as_ref()),
            );
            if !has_unlocked_since {
                return Ok(RingSource { distribution: Arc::clone(&cached.value), is_kept: true });
            }
        }
        // A node that hasn't reached this height refuses it, and the pool asks the next one.
        let height = self.node.tip_height().await?.max(oldest_height);
        let fetched = Arc::new(self.node.distribution(height).await?);
        *guard = Some(Cached { value: Arc::clone(&fetched), at_millis: now_millis });
        Ok(RingSource { distribution: fetched, is_kept: false })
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
        parsed: &send::Request,
        priority: Option<MoneroPriority>,
        rate: FeeRate,
        ring_height: u64,
    ) -> send::Plan {
        let Subaddress { major, minor } = parsed.subaddress;
        let from = self.account.address(major, minor);
        let now = timelock_now_secs(self.clock.as_ref());
        let guard = self.state.lock();
        let spendable = guard.spendable_outputs(major, ring_height, now);
        let coins = parsed.coins(spendable, rate, self.config.max_inputs);
        let amounts = coins.iter().map(|owned| u128::from(owned.amount()));
        let left_out = amounts.skip(self.config.max_inputs).sum();
        let candidates = coins.into_iter().take(self.config.max_inputs).cloned().collect();
        send::Plan {
            recipient: parsed.recipient,
            from,
            subaddress: parsed.subaddress,
            target_piconero: parsed.target_piconero,
            priority,
            rate,
            candidates,
            left_out: Amount::from_base_units(left_out),
            balance: guard.account_balance(major, ring_height, now),
            scan_gap: ring_height.max(guard.tip_height()).saturating_sub(guard.synced_height()),
        }
    }

    async fn build_from(
        &self,
        distribution: &Arc<Distribution>,
        parsed: &send::Request,
        priority: Option<MoneroPriority>,
        rate: FeeRate,
    ) -> Result<UnsignedTx, MoneroError> {
        let plan = self.plan(parsed, priority, rate, distribution.height());
        let rings = RingMaker {
            node: self.node.as_ref(),
            distribution,
            state: &self.state,
            blobs: &self.blobs,
        };
        let built = send::build(&rings, &self.config, &self.account, &plan).await;
        if let Err(error) = &built
            && error.is_ring_node_fault()
        {
            self.forget_distribution(distribution).await;
        }
        if matches!(built, Err(MoneroError::Decoys)) {
            self.node.distrust(distribution.endpoint());
        }
        built
    }

    fn remember_signed(&self, send: InFlight) {
        let mut guard = self.awaiting_broadcast.lock();
        guard.retain(|known| known.txid != send.txid);
        guard.push_back(send);
        while guard.len() > MAX_AWAITING_BROADCAST {
            guard.pop_front();
        }
    }

    fn take_signed(&self, txid: &[u8; 32]) -> Option<InFlight> {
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
        let Some(mut send) = self.take_signed(txid) else { return Ok(None) };
        let ring_endpoint = send.endpoint.clone();
        {
            let mut guard = self.state.lock();
            // The scan tip can predate this unlock, and the budget counts from now.
            send.sent_at_height = send.sent_at_height.max(guard.tip_height());
            guard.sends_mut().begin_first_attempt(send);
        }
        let mut attempt = FirstAttempt { state: &self.state, txid: *txid, is_reserved: false };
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

    /// Has no timeout of its own. The engine's watchdog is the hard cutoff, and a timeout
    /// at the deadline would discard the progress made.
    async fn sync(
        &self,
        deadline: Deadline,
        events: &dyn EventSink,
    ) -> Result<ChainSyncProgress, ChainError> {
        // A build that is downloading one holds the lock, and a pass doesn't wait for it.
        if let Ok(mut guard) = self.distribution.try_lock() {
            let now_millis = self.clock.elapsed_millis();
            guard.take_if(|cached| !cached.is_fresh(now_millis, DISTRIBUTION_TTL));
        }
        let mut carried = self.carried.lock().await;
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
        Ok(sync::run(&pass, &mut carried).await?)
    }

    async fn wait_activity(&self) {
        let has_blocks_left = {
            let state = self.state.lock();
            state.synced_height() < state.tip_height()
        };
        if !has_blocks_left {
            pending::<()>().await;
        }
    }

    async fn quote_fee(&self, request: &TxRequest) -> Result<FeeQuote, ChainError> {
        let parsed = send::Request::parse(request, &self.watched.read())?;
        let ladder = self.ladder().await?;
        let (_, rate) = ladder.resolve(parsed.fee)?;
        // Same outputs and order as a build, but judged at the scan tip so a quote never
        // waits for a distribution.
        let amounts_piconero: Vec<u64> = {
            let guard = self.state.lock();
            let spendable = guard.spendable_outputs(
                parsed.subaddress.major,
                guard.tip_height(),
                timelock_now_secs(self.clock.as_ref()),
            );
            let coins = parsed.coins(spendable, rate, self.config.max_inputs);
            coins.into_iter().map(OwnedOutput::amount).collect()
        };
        Ok(fee::quote(&self.config, &ladder, rate, &amounts_piconero, parsed.target_piconero))
    }

    async fn read_ahead(&self, request: &TxRequest) {
        let Ok(parsed) = send::Request::parse(request, &self.watched.read()) else { return };
        let major = parsed.subaddress.major;
        let is_payable = {
            let guard = self.state.lock();
            let now = timelock_now_secs(self.clock.as_ref());
            let spendable = guard.spendable_outputs(major, guard.tip_height(), now);
            match parsed.target_piconero {
                Some(target) => {
                    let held: u128 = spendable.iter().map(|coin| u128::from(coin.amount())).sum();
                    held >= u128::from(target)
                }
                None => spendable.iter().any(|coin| coin.subaddress() == parsed.subaddress),
            }
        };
        if !is_payable || self.distribution.try_lock().is_err() {
            return;
        }
        if let Err(error) = self.ring_source(major).await {
            tracing::debug!(
                target: TARGET,
                %error,
                "the monero output distribution could not be read ahead"
            );
        }
    }

    async fn build_tx(&self, request: &TxRequest) -> Result<UnsignedTx, ChainError> {
        let parsed = send::Request::parse(request, &self.watched.read())?;
        let major = parsed.subaddress.major;
        let pricing = async { self.ladder().await?.resolve(parsed.fee) };
        let ((priority, rate), source) = try_join!(pricing, self.ring_source(major))?;
        let mut built = self.build_from(&source.distribution, &parsed, priority, rate).await;
        // Its node can have gone since the quote that read it.
        if source.is_kept && matches!(built, Err(MoneroError::Net(_))) {
            let source = self.ring_source(major).await?;
            built = self.build_from(&source.distribution, &parsed, priority, rate).await;
        }
        Ok(built?)
    }

    fn sign_tx(&self, tx: &UnsignedTx, keys: &[KeyMaterial]) -> Result<SignedTx, ChainError> {
        let key = sole_key(keys)?;
        let tip = self.state.lock().tip_height();
        let (signed, send) = sign(&self.account, tx, key, tip, self.config.max_payload_age_blocks)?;
        self.remember_signed(send);
        Ok(signed)
    }

    async fn broadcast(&self, tx: &SignedTx) -> Result<TxId, ChainError> {
        check_chain(tx.chain())?;
        let transaction = parse_signed(tx.raw.as_bytes())?;
        let txid = transaction.hash();

        let (first_attempt, endpoint) =
            if let Some((attempt, endpoint)) = self.reserve(&txid).await? {
                (Some(attempt), endpoint)
            } else {
                let guard = self.state.lock();
                let sends = guard.sends();
                let endpoint = sends
                    .to_follow_up()
                    .find(|send| send.txid == txid)
                    .map(|send| send.endpoint.clone())
                    .ok_or_else(|| {
                        // It may have landed, or may yet if its first attempt is still out.
                        if sends.sent_from(&txid).is_some() {
                            ChainError::unresolved(MoneroError::NotSignedHere)
                        } else {
                            MoneroError::NotSignedHere.into()
                        }
                    })?;
                (None, endpoint)
            };

        let delivered = broadcast_through_ring(self.node.as_ref(), &endpoint, &transaction).await;
        let (error, is_absent) = match delivered {
            Ok(Delivery { reply: BroadcastReply::Accepted, .. }) => {
                return Ok(tx.txid.clone());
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
        if let Err(unwritten) = writer.change(&self.state, |sends| sends.forget(&txid)).await {
            tracing::warn!(
                target: TARGET,
                error = %unwritten,
                "a refused monero transaction could not be released on disk"
            );
            // The next session would find it stored and send it again.
            return Err(ChainError::unresolved(error));
        }
        Err(error.into())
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
        let paid = self.state.lock().unlisted();
        let watched = self.watched.read();
        // Another copy of the wallet may have handed out those down to the next row.
        let first = |paid: Subaddress| {
            let rows = watched.subaddresses().filter(|row| row.major == paid.major);
            rows.filter(|row| row.minor < paid.minor).map(|row| row.minor + 1).max().unwrap_or(0)
        };
        paid.into_iter().map(|paid| (paid.major, first(paid)..=paid.minor)).collect()
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{
        RawTx, SystemClock,
        test_util::{FakeClock, FakeEventSink, MemoryCursorStore},
    };
    use jelly_net::test_util::LoopbackHttp;
    use monero_wallet::transaction::{Input, Timelock, Transaction, TransactionPrefix};
    use serde_json::{Value, json};

    use super::*;
    use crate::fixtures::{account, pooled};
    use crate::node::NodeChoice;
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

    async fn adapter(daemons: &[&LoopbackHttp]) -> MoneroAdapter {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let (_, node) = pooled(daemons);
        let node = Arc::new(node);
        let cursors = Arc::new(MemoryCursorStore::new());
        MoneroAdapter::new(node, account(), MoneroConfig::default(), cursors, clock, HEIGHT, None)
            .await
            .expect("the adapter builds")
    }

    #[tokio::test]
    async fn a_pass_drops_a_distribution_that_no_build_can_use_anymore() {
        let clock = Arc::new(FakeClock::default());
        let (_, node) = pooled(&[]);
        let adapter = MoneroAdapter::new(
            Arc::new(node),
            account(),
            MoneroConfig::default(),
            Arc::new(MemoryCursorStore::new()),
            Arc::<FakeClock>::clone(&clock),
            HEIGHT,
            None,
        )
        .await
        .expect("the adapter builds");
        let value = Arc::new(Distribution::new(vec![1], HEIGHT, "https://node.invalid"));
        let at_millis = clock.elapsed_millis();
        *adapter.distribution.lock().await = Some(Cached { value, at_millis });
        for (waited_secs, is_kept) in [(599, true), (1, false)] {
            clock.advance(Duration::from_secs(waited_secs));
            let synced = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
            synced.expect_err("there is no node");
            assert_eq!(adapter.distribution.lock().await.is_some(), is_kept, "{waited_secs}");
        }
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
            endpoint: busy.url().to_owned(),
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

    #[tokio::test]
    async fn bug_a_node_that_is_catching_up_is_not_failed_for_the_blocks_it_lacks() {
        const UNTRIED_PERMILLE: u16 = 750;
        let syncing = daemon(HEIGHT - 5, false, "BUSY").await;
        let synced = daemon(HEIGHT, true, "OK").await;
        let (runtime, node) = pooled(&[&syncing, &synced]);
        let tip = node.tip_height().await.unwrap();
        node.blocks(NodeChoice::Any, tip - 1..=tip).await.expect_err("the fake serves no blocks");
        node.distribution(tip).await.expect_err("nor a distribution");
        let score =
            |daemon: &LoopbackHttp| runtime.health().entry(CHAIN, daemon.url()).score_permille;
        assert!(score(&syncing) >= UNTRIED_PERMILLE, "it lacks only what it has yet to download");
        assert!(score(&synced) < UNTRIED_PERMILLE, "a node at the tip has no such excuse");
    }
}
