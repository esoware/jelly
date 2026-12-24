use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainId, ChainSyncProgress, Clock, CoreError, CursorBytes,
    CursorScope, CursorStore, FailureKind, FeeSelection, HeldReservation, KeyKind, KeyMaterial,
    Rejection, ReservationSlot, ScanAdvance, ScanStream, SignedTx, TxDetail, TxRequest, UnsignedTx,
    WalletEvent, WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
        balances,
    },
};
use jelly_keypair::{PathTemplate, test_util::test_seed};
use jelly_monero::{
    BlockSource, BroadcastReply, Distribution, FeeLadder, MoneroAccount, MoneroAdapter,
    MoneroConfig, MoneroError, MoneroKeys, MoneroNode, SPEC,
};
use jelly_net::NetError;
use monero_address::SubaddressIndex;
use monero_interface::ScannableBlock;
use monero_wallet::block::{Block, BlockHeader};
use monero_wallet::ed25519::{CompressedPoint, Point, Scalar};
use monero_wallet::ringct::{PrunedRctProofs, RctBase, RctType};
use monero_wallet::transaction::{
    Input, NotPruned, Pruned, Timelock, Transaction, TransactionPrefix,
};
use monero_wallet::{Scanner, ViewPair, WalletOutput};
use parking_lot::Mutex;
use serde::Deserialize;
use zeroize::Zeroizing;

pub(crate) const ENDPOINT: &str = "https://node.invalid:18081";

const DISTRIBUTION_BLOCKS: u64 = 8_000;
const OUTPUTS_PER_BLOCK: u64 = 4;

/// Decoy selection draws output ages with a median of about a day and a half and
/// rejects any older than the chain, so a shorter chain can't fill a ring.
pub(crate) const CHAIN_BLOCKS: u64 = 3_000;

pub(crate) const RATES: [u64; 3] = [1, 4, 16];

const RING_LEN: u8 = 16;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Recorded {
    pub(crate) spend_key: String,
    pub(crate) view_key: String,
    pub(crate) block: String,
    pub(crate) pruned_transactions: Vec<String>,
    pub(crate) output_index_for_first_ringct_output: Option<u64>,
    pub(crate) tx_hash: String,
    pub(crate) output_amount: u64,
}

pub(crate) fn recorded() -> Recorded {
    serde_json::from_str(include_str!("../../fixtures/test_chain_block.json"))
        .expect("the fixture parses")
}

pub(crate) fn hd_account(index: u32) -> KeyMaterial {
    let path = PathTemplate::parse(SPEC.default_path).path_at(index).expect("the default path");
    test_seed().key_material_at(SPEC.key_kind, &path).expect("an account key")
}

pub(crate) fn bytes32(value: &str) -> [u8; 32] {
    hex::decode(value).expect("hex").try_into().expect("32 bytes")
}

pub(crate) fn account(recorded: &Recorded) -> MoneroAccount {
    MoneroAccount::try_from(MoneroKeys::from_spend_bytes(&bytes32(&recorded.spend_key)))
        .expect("the fixture's keys are usable")
}

pub(crate) fn stranger() -> MoneroAccount {
    MoneroAccount::try_from(MoneroKeys::from_spend_bytes(&[0x42; 32])).expect("usable keys")
}

pub(crate) fn recorded_block(recorded: &Recorded) -> ScannableBlock {
    let block = Block::read(&mut hex::decode(&recorded.block).expect("hex").as_slice())
        .expect("the block decodes");
    let transactions = recorded
        .pruned_transactions
        .iter()
        .map(|raw| {
            Transaction::<Pruned>::read(&mut hex::decode(raw).expect("hex").as_slice())
                .expect("the transaction decodes")
        })
        .collect();
    ScannableBlock {
        block,
        transactions,
        output_index_for_first_ringct_output: recorded.output_index_for_first_ringct_output,
    }
}

pub(crate) fn recorded_height(recorded: &Recorded) -> u64 {
    recorded_block(recorded).block.number() as u64
}

pub(crate) fn scanned(recorded: &Recorded) -> Vec<WalletOutput> {
    owned_in(recorded, recorded_block(recorded), &[])
}

pub(crate) fn owned_in(
    recorded: &Recorded,
    block: ScannableBlock,
    subaddresses: &[SubaddressIndex],
) -> Vec<WalletOutput> {
    let spend = CompressedPoint::from(account(recorded).public_spend())
        .decompress()
        .expect("the fixture's public spend key is a curve point");
    let view = Zeroizing::new(
        Scalar::read(&mut bytes32(&recorded.view_key).as_slice()).expect("a reduced view key"),
    );
    let view_pair = ViewPair::new(spend, view).expect("the fixture's keys are a usable view pair");
    let mut scanner = Scanner::new(view_pair);
    for &index in subaddresses {
        scanner.register_subaddress(index);
    }
    scanner.scan(block).expect("the block scans").ignore_additional_timelock()
}

/// `biased_hash` clears the cofactor, so the point is torsion free and not the
/// identity, as a ring member must be.
pub(crate) fn unowned_point(tag: u8, index: u64) -> Point {
    let mut seed = [tag; 32];
    seed[..8].copy_from_slice(&index.to_le_bytes());
    Point::biased_hash(seed)
}

#[derive(Debug)]
pub(crate) struct ChainBuilder {
    previous: [u8; 32],
    blocks: Vec<ScannableBlock>,
}

impl ChainBuilder {
    pub(crate) const fn new(previous: [u8; 32]) -> Self {
        Self { previous, blocks: Vec::new() }
    }

    #[must_use]
    pub(crate) fn recorded(mut self, block: ScannableBlock) -> Self {
        self.previous = block.block.hash();
        self.blocks.push(block);
        self
    }

    /// `salt` makes two chains at the same heights differ.
    #[must_use]
    pub(crate) fn run(mut self, from: u64, count: u64, salt: u8) -> Self {
        for offset in 0..count {
            self = self.block(from + offset, salt, Vec::new());
        }
        self
    }

    #[must_use]
    pub(crate) fn spending(
        self,
        height: u64,
        salt: u8,
        txid: [u8; 32],
        key_images: &[[u8; 32]],
        fee: u64,
    ) -> Self {
        let prefix = TransactionPrefix {
            additional_timelock: Timelock::None,
            inputs: key_images
                .iter()
                .map(|image| Input::ToKey {
                    amount: None,
                    key_offsets: vec![1u64; usize::from(RING_LEN)],
                    key_image: CompressedPoint::from(*image),
                })
                .collect(),
            outputs: Vec::new(),
            extra: Vec::new(),
        };
        let transaction = Transaction::<Pruned>::V2 {
            prefix,
            proofs: Some(PrunedRctProofs {
                rct_type: RctType::ClsagBulletproofPlus,
                base: RctBase {
                    fee,
                    pseudo_outs: Vec::new(),
                    encrypted_amounts: Vec::new(),
                    commitments: Vec::new(),
                },
            }),
        };
        self.block(height, salt, vec![(txid, transaction)])
    }

    #[must_use]
    pub(crate) fn landed(self, height: u64, salt: u8, signed: &SignedTx) -> Self {
        let transaction = Transaction::<NotPruned>::read(&mut signed.raw.as_bytes())
            .expect("the library reads its own bytes");
        let txid = transaction.hash();
        self.block(height, salt, vec![(txid, Transaction::<Pruned>::from(transaction))])
    }

    #[must_use]
    fn block(
        mut self,
        height: u64,
        salt: u8,
        transactions: Vec<([u8; 32], Transaction<Pruned>)>,
    ) -> Self {
        let header = BlockHeader {
            hardfork_version: 16,
            hardfork_signal: 16,
            timestamp: 1_700_000_000 + height * 120,
            previous: self.previous,
            nonce: u32::from(salt),
        };
        let miner = Transaction::V2 {
            prefix: TransactionPrefix {
                additional_timelock: Timelock::None,
                inputs: vec![Input::Gen(
                    usize::try_from(height).expect("a test height fits a usize"),
                )],
                outputs: Vec::new(),
                extra: Vec::new(),
            },
            proofs: None,
        };
        let hashes: Vec<[u8; 32]> = transactions.iter().map(|(txid, _)| *txid).collect();
        let bodies: Vec<Transaction<Pruned>> =
            transactions.into_iter().map(|(_, body)| body).collect();
        let block = Block::new(header, miner, hashes).expect("a well-formed block");
        self.previous = block.hash();
        self.blocks.push(ScannableBlock {
            block,
            transactions: bodies,
            output_index_for_first_ringct_output: Some(0),
        });
        self
    }

    pub(crate) fn finish(self) -> Vec<ScannableBlock> {
        self.blocks
    }
}

pub(crate) struct FakeNode {
    tip: Mutex<u64>,
    blocks: Mutex<BTreeMap<u64, ScannableBlock>>,
    distribution: Mutex<Vec<u64>>,
    real_outputs: Mutex<HashMap<u64, [Point; 2]>>,
    published: Mutex<Vec<Vec<u8>>>,
    known_txids: Mutex<HashSet<[u8; 32]>>,
    refusal: Mutex<Option<Rejection>>,
    ring_endpoints: Mutex<Vec<String>>,
    broadcast_endpoints: Mutex<Vec<Option<String>>>,
    known_endpoints: Mutex<Vec<Option<String>>>,
    named_failure: Mutex<Option<FailureKind>>,
    has_named_answers_lost: Mutex<bool>,
    missing_members: Mutex<HashSet<u64>>,
    rings_time_out_until: AtomicUsize,
    fee_calls: AtomicUsize,
    distribution_calls: AtomicUsize,
    block_calls: AtomicUsize,
    blocks_served: AtomicUsize,
    known_calls: AtomicUsize,
    before_blocks: Mutex<Option<BlocksHook>>,
    should_time_out: Mutex<Option<BlocksPredicate>>,
    before_broadcast: Mutex<Option<BroadcastHook>>,
}

type Pause = Pin<Box<dyn Future<Output = ()> + Send>>;

type BlocksHook = Box<dyn Fn(&RangeInclusive<u64>) -> Pause + Send + Sync>;

type BlocksPredicate = Box<dyn Fn(&RangeInclusive<u64>) -> bool + Send + Sync>;

type BroadcastHook = Box<dyn Fn(Option<&str>) -> Pause + Send + Sync>;

fn timed_out() -> MoneroError {
    MoneroError::Net(NetError::Timeout {
        endpoint: jelly_core::test_util::endpoint(),
        elapsed_millis: 30_000,
    })
}

impl fmt::Debug for FakeNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeNode").field("tip", &self.tip).finish_non_exhaustive()
    }
}

impl FakeNode {
    pub(crate) fn new(tip: u64) -> Self {
        let distribution =
            (0..DISTRIBUTION_BLOCKS).map(|index| (index + 1) * OUTPUTS_PER_BLOCK).collect();
        Self {
            tip: Mutex::new(tip),
            blocks: Mutex::new(BTreeMap::new()),
            distribution: Mutex::new(distribution),
            real_outputs: Mutex::new(HashMap::new()),
            published: Mutex::new(Vec::new()),
            known_txids: Mutex::new(HashSet::new()),
            refusal: Mutex::new(None),
            ring_endpoints: Mutex::new(Vec::new()),
            broadcast_endpoints: Mutex::new(Vec::new()),
            known_endpoints: Mutex::new(Vec::new()),
            named_failure: Mutex::new(None),
            has_named_answers_lost: Mutex::new(false),
            missing_members: Mutex::new(HashSet::new()),
            rings_time_out_until: AtomicUsize::new(0),
            fee_calls: AtomicUsize::new(0),
            distribution_calls: AtomicUsize::new(0),
            block_calls: AtomicUsize::new(0),
            blocks_served: AtomicUsize::new(0),
            known_calls: AtomicUsize::new(0),
            before_blocks: Mutex::new(None),
            should_time_out: Mutex::new(None),
            before_broadcast: Mutex::new(None),
        }
    }

    pub(crate) fn hook_blocks(
        &self,
        hook: impl Fn(&RangeInclusive<u64>) -> Pause + Send + Sync + 'static,
    ) {
        *self.before_blocks.lock() = Some(Box::new(hook));
    }

    pub(crate) fn time_out_blocks_when(
        &self,
        should_time_out: impl Fn(&RangeInclusive<u64>) -> bool + Send + Sync + 'static,
    ) {
        *self.should_time_out.lock() = Some(Box::new(should_time_out));
    }

    pub(crate) fn hook_broadcasts(
        &self,
        hook: impl Fn(Option<&str>) -> Pause + Send + Sync + 'static,
    ) {
        *self.before_broadcast.lock() = Some(Box::new(hook));
    }

    pub(crate) fn serve(&self, blocks: Vec<ScannableBlock>) {
        let mut guard = self.blocks.lock();
        guard.clear();
        for block in blocks {
            guard.insert(block.block.number() as u64, block);
        }
    }

    pub(crate) fn set_tip(&self, tip: u64) {
        *self.tip.lock() = tip;
    }

    /// The library checks a ring's real member byte for byte.
    pub(crate) fn register_real(&self, output: &WalletOutput) {
        self.real_outputs
            .lock()
            .insert(output.index_on_blockchain(), [output.key(), output.commitment().commit()]);
    }

    pub(crate) fn published(&self) -> Vec<Vec<u8>> {
        self.published.lock().clone()
    }

    pub(crate) fn forget(&self, txid: &[u8; 32]) {
        self.known_txids.lock().remove(txid);
    }

    pub(crate) fn refuse_with(&self, refusal: Option<Rejection>) {
        *self.refusal.lock() = refusal;
    }

    pub(crate) fn ring_endpoints(&self) -> Vec<String> {
        self.ring_endpoints.lock().clone()
    }

    pub(crate) fn broadcast_endpoints(&self) -> Vec<Option<String>> {
        self.broadcast_endpoints.lock().clone()
    }

    pub(crate) fn known_endpoints(&self) -> Vec<Option<String>> {
        self.known_endpoints.lock().clone()
    }

    pub(crate) fn set_named_unreachable(&self, is_unreachable: bool) {
        *self.named_failure.lock() = is_unreachable.then_some(FailureKind::Connect);
    }

    pub(crate) fn fail_named_with(&self, kind: FailureKind) {
        *self.named_failure.lock() = Some(kind);
    }

    /// The named node takes a broadcast, but its answer never arrives.
    pub(crate) fn lose_named_answers(&self) {
        *self.has_named_answers_lost.lock() = true;
    }

    pub(crate) fn drop_member(&self, position: u64) {
        self.missing_members.lock().insert(position);
    }

    pub(crate) fn distribute(&self, outputs_through: impl Fn(u64) -> u64) {
        *self.distribution.lock() = (0..DISTRIBUTION_BLOCKS).map(outputs_through).collect();
    }

    pub(crate) fn time_out_rings_until_distribution(&self, count: usize) {
        self.rings_time_out_until.store(count, Ordering::SeqCst);
    }

    fn refuse_named(&self, endpoint: Option<&str>) -> Result<(), MoneroError> {
        let failure = *self.named_failure.lock();
        if endpoint.is_some()
            && let Some(kind) = failure
        {
            return Err(MoneroError::Net(NetError::endpoint(
                &jelly_core::test_util::endpoint(),
                kind,
                io::Error::other("the named node failed"),
            )));
        }
        Ok(())
    }

    fn accept(&self, transaction: &Transaction) {
        self.published.lock().push(transaction.serialize());
        self.known_txids.lock().insert(transaction.hash());
    }

    pub(crate) fn fee_calls(&self) -> usize {
        self.fee_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn distribution_calls(&self) -> usize {
        self.distribution_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn blocks_served(&self) -> usize {
        self.blocks_served.load(Ordering::SeqCst)
    }

    pub(crate) fn block_calls(&self) -> usize {
        self.block_calls.load(Ordering::SeqCst)
    }

    pub(crate) fn known_calls(&self) -> usize {
        self.known_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl MoneroNode for FakeNode {
    async fn tip_height(&self) -> Result<u64, MoneroError> {
        Ok(*self.tip.lock())
    }

    async fn blocks(&self, range: RangeInclusive<u64>) -> Result<Vec<ScannableBlock>, MoneroError> {
        let before = self.before_blocks.lock().as_ref().map(|hook| hook(&range));
        if let Some(before) = before {
            before.await;
        }
        self.block_calls.fetch_add(1, Ordering::SeqCst);
        if self.should_time_out.lock().as_ref().is_some_and(|should| should(&range)) {
            return Err(timed_out());
        }
        let guard = self.blocks.lock();
        let blocks: Vec<ScannableBlock> =
            range.filter_map(|height| guard.get(&height).cloned()).collect();
        self.blocks_served.fetch_add(blocks.len(), Ordering::SeqCst);
        Ok(blocks)
    }

    async fn blocks_from(
        &self,
        _source: BlockSource<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<ScannableBlock>, MoneroError> {
        self.blocks(range).await
    }

    async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError> {
        self.fee_calls.fetch_add(1, Ordering::SeqCst);
        Ok(FeeLadder::new(RATES, 1).expect("the fake's rates are not zero"))
    }

    async fn distribution(&self, height: u64) -> Result<Distribution, MoneroError> {
        self.distribution_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Distribution::new(self.distribution.lock().clone(), height, ENDPOINT))
    }

    async fn ring_members(
        &self,
        endpoint: &str,
        indexes: &[u64],
    ) -> Result<Vec<Option<[Point; 2]>>, MoneroError> {
        if self.distribution_calls() < self.rings_time_out_until.load(Ordering::SeqCst) {
            return Err(timed_out());
        }
        self.ring_endpoints.lock().push(endpoint.to_owned());
        self.refuse_named(Some(endpoint))?;
        let real_outputs = self.real_outputs.lock();
        let missing = self.missing_members.lock();
        Ok(indexes
            .iter()
            .map(|index| {
                (!missing.contains(index)).then(|| {
                    real_outputs.get(index).copied().unwrap_or_else(|| {
                        [unowned_point(0xa1, *index), unowned_point(0xb2, *index)]
                    })
                })
            })
            .collect())
    }

    async fn broadcast(
        &self,
        endpoint: Option<&str>,
        transaction: &Transaction,
    ) -> Result<BroadcastReply, MoneroError> {
        self.broadcast_endpoints.lock().push(endpoint.map(str::to_owned));
        let before = self.before_broadcast.lock().as_ref().map(|hook| hook(endpoint));
        if let Some(before) = before {
            before.await;
        }
        self.refuse_named(endpoint)?;
        if endpoint.is_some() && *self.has_named_answers_lost.lock() {
            self.accept(transaction);
            return Err(timed_out());
        }
        let refusal = self.refusal.lock().clone();
        if let Some(rejection) = refusal {
            return Ok(BroadcastReply::Refused(rejection));
        }
        self.accept(transaction);
        Ok(BroadcastReply::Accepted)
    }

    async fn is_known(&self, endpoint: Option<&str>, txid: [u8; 32]) -> Result<bool, MoneroError> {
        self.known_calls.fetch_add(1, Ordering::SeqCst);
        self.known_endpoints.lock().push(endpoint.map(str::to_owned));
        self.refuse_named(endpoint)?;
        Ok(self.known_txids.lock().contains(&txid))
    }
}

#[derive(Debug)]
pub(crate) struct Harness {
    pub(crate) node: Arc<FakeNode>,
    pub(crate) adapter: MoneroAdapter,
    pub(crate) clock: Arc<FakeClock>,
    pub(crate) cursors: Arc<MemoryCursorStore>,
    pub(crate) recorded: Recorded,
    pub(crate) account: MoneroAccount,
    spend: [u8; 32],
    pub(crate) primary: String,
    pub(crate) height: u64,
    pub(crate) tip: u64,
    pub(crate) outputs: Vec<WalletOutput>,
}

pub(crate) const PRIMARY_ID: i64 = 7;

pub(crate) fn config() -> MoneroConfig {
    MoneroConfig {
        batch_blocks: 500,
        blocks_per_pass: 5_000,
        reorg_overlap_blocks: 4,
        lookahead_major: 2,
        lookahead_minor: 2,
        checkpoint_interval: Duration::from_secs(0),
        ..MoneroConfig::default()
    }
}

pub(crate) fn base_chain(height: u64) -> ChainBuilder {
    ChainBuilder::new([0; 32]).recorded(recorded_block(&recorded())).run(
        height + 1,
        CHAIN_BLOCKS,
        1,
    )
}

pub(crate) fn payment(to: &str, amount: u64) -> TxRequest {
    TxRequestBuilder::new(PRIMARY_ID, to, AssetId::Native(ChainId::Monero), Amount::from(amount))
        .fee(FeeSelection::NORMAL)
        .build()
}

pub(crate) fn watched(id: i64, major: u32, minor: u32, address: &str) -> WatchedAddress {
    WatchedAddressBuilder::new(id, ChainId::Monero, address).subaddress(major, minor).build()
}

impl Harness {
    pub(crate) async fn new() -> Self {
        Self::with(config()).await
    }

    pub(crate) async fn with(config: MoneroConfig) -> Self {
        let harness = Self::unsynced(config).await;
        harness.sync().await;
        harness
    }

    pub(crate) async fn unsynced(config: MoneroConfig) -> Self {
        let recorded = recorded();
        let height = recorded_height(&recorded);
        let tip = height + CHAIN_BLOCKS;
        let account = account(&recorded);
        let spend = bytes32(&recorded.spend_key);
        let outputs = scanned(&recorded);

        let node = Arc::new(FakeNode::new(tip));
        node.serve(base_chain(height).finish());
        for output in &outputs {
            node.register_real(output);
        }

        let clock = Arc::new(FakeClock::default());
        let cursors = Arc::new(MemoryCursorStore::new());
        let adapter = MoneroAdapter::builder(
            Arc::<FakeNode>::clone(&node),
            account.clone(),
            Arc::<MemoryCursorStore>::clone(&cursors),
            Arc::<FakeClock>::clone(&clock),
            height,
        )
        .config(config)
        .build()
        .await
        .expect("the adapter builds");
        let primary = account.address(0, 0);
        adapter
            .set_watch_set(&[watched(PRIMARY_ID, 0, 0, &primary)])
            .await
            .expect("the watch set is taken");

        Self {
            node,
            adapter,
            clock,
            cursors,
            recorded,
            account,
            spend,
            primary,
            height,
            tip,
            outputs,
        }
    }

    pub(crate) async fn sync(&self) -> (ChainSyncProgress, Vec<WalletEvent>) {
        let events = FakeEventSink::new();
        let deadline = self.clock.deadline_in(Duration::from_secs(30));
        let progress = self.adapter.sync(deadline, &events).await.expect("the pass succeeds");
        (progress, events.drain())
    }

    pub(crate) fn request(&self, amount: Option<u64>) -> TxRequest {
        let builder = TxRequestBuilder::new(
            PRIMARY_ID,
            &self.primary,
            AssetId::Native(ChainId::Monero),
            Amount::from(amount.unwrap_or_default()),
        )
        .fee(FeeSelection::NORMAL);
        if amount.is_some() { builder.build() } else { builder.send_max().build() }
    }

    pub(crate) fn spend_key(&self) -> KeyMaterial {
        KeyMaterial::new(KeyKind::MoneroSpend, Zeroizing::new(self.spend.to_vec()))
    }

    pub(crate) async fn send(&self, amount: Option<u64>) -> (UnsignedTx, SignedTx) {
        let unsigned = self.adapter.build_tx(&self.request(amount)).await.expect("it builds");
        let signed = self.adapter.sign_tx(&unsigned, &[self.spend_key()]).expect("it signs");
        self.adapter.broadcast(&signed).await.expect("it broadcasts");
        (unsigned, signed)
    }

    pub(crate) fn own_key_images(&self) -> Vec<[u8; 32]> {
        self.outputs.iter().map(|output| self.account.key_image(output)).collect()
    }
}

pub(crate) async fn reopen(
    harness: &Harness,
    account: MoneroAccount,
    restore_height: u64,
    config: MoneroConfig,
) -> MoneroAdapter {
    let adapter = MoneroAdapter::builder(
        Arc::<FakeNode>::clone(&harness.node),
        account.clone(),
        Arc::<MemoryCursorStore>::clone(&harness.cursors),
        Arc::<FakeClock>::clone(&harness.clock),
        restore_height,
    )
    .config(config)
    .build()
    .await
    .expect("the adapter builds");
    adapter
        .set_watch_set(&[watched(PRIMARY_ID, 0, 0, &account.address(0, 0))])
        .await
        .expect("the watch set is taken");
    adapter
}

pub(crate) fn row<'a>(details: &'a [TxDetail], label: &str) -> Option<&'a str> {
    details.iter().find(|detail| detail.label == label).map(|detail| detail.value.as_str())
}

pub(crate) fn balances_announced(events: &[WalletEvent], address_id: i64) -> Vec<Amount> {
    balances(events)
        .into_iter()
        .filter(|(id, _, _)| *id == address_id)
        .map(|(_, _, balance)| balance)
        .collect()
}

pub(crate) async fn fixture_adapter(
    node: Arc<dyn MoneroNode>,
    cursors: Arc<dyn CursorStore>,
    clock: Arc<dyn Clock>,
    config: MoneroConfig,
) -> MoneroAdapter {
    let recorded = recorded();
    let account = account(&recorded);
    let height = recorded_height(&recorded);
    let adapter = MoneroAdapter::builder(node, account.clone(), cursors, clock, height)
        .config(config)
        .build()
        .await
        .expect("the adapter builds");
    adapter
        .set_watch_set(&[watched(PRIMARY_ID, 0, 0, &account.address(0, 0))])
        .await
        .expect("the watch set is taken");
    adapter
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NullCursorStore;

#[async_trait]
impl CursorStore for NullCursorStore {
    async fn load_scans(
        &self,
        _scopes: &[CursorScope],
        _streams: &[ScanStream],
    ) -> Result<Vec<ScanAdvance>, CoreError> {
        Ok(Vec::new())
    }

    async fn load_reservations(
        &self,
        _scopes: &[CursorScope],
        _slots: &[ReservationSlot],
    ) -> Result<Vec<HeldReservation>, CoreError> {
        Ok(Vec::new())
    }

    async fn advance(
        &self,
        _scope: CursorScope,
        _stream: ScanStream,
        _cursor: CursorBytes,
    ) -> Result<(), CoreError> {
        Ok(())
    }

    async fn reserve(
        &self,
        _scope: CursorScope,
        _slot: ReservationSlot,
        _payload: CursorBytes,
    ) -> Result<(), CoreError> {
        Ok(())
    }

    async fn reserve_all(&self, _reservations: Vec<HeldReservation>) -> Result<(), CoreError> {
        Ok(())
    }
}

pub(crate) async fn stored_scan(
    cursors: &dyn CursorStore,
) -> Result<Option<CursorBytes>, CoreError> {
    cursors.load_scan(CursorScope::Wallet, ScanStream::MoneroScan).await
}

pub(crate) async fn replace_scan(
    cursors: &dyn CursorStore,
    blob: CursorBytes,
) -> Result<(), CoreError> {
    cursors.advance(CursorScope::Wallet, ScanStream::MoneroScan, blob).await
}

pub(crate) async fn stored_sends(
    cursors: &dyn CursorStore,
) -> Result<Option<CursorBytes>, CoreError> {
    cursors.load_reservation(CursorScope::Wallet, ReservationSlot::MoneroSends).await
}

pub(crate) async fn replace_sends(
    cursors: &dyn CursorStore,
    blob: CursorBytes,
) -> Result<(), CoreError> {
    cursors.reserve(CursorScope::Wallet, ReservationSlot::MoneroSends, blob).await
}

pub(crate) fn progress_event_count(events: &[WalletEvent]) -> usize {
    events.iter().filter(|event| matches!(event, WalletEvent::SyncProgress(_))).count()
}

pub(crate) fn balance_event_count(events: &[WalletEvent]) -> usize {
    events.iter().filter(|event| matches!(event, WalletEvent::BalanceChanged(_))).count()
}

pub(crate) fn rings_in(signed: &SignedTx) -> Vec<Vec<u64>> {
    let transaction = Transaction::<NotPruned>::read(&mut signed.raw.as_bytes())
        .expect("the signed bytes decode");
    transaction
        .prefix()
        .inputs
        .iter()
        .filter_map(|input| match input {
            Input::ToKey { key_offsets, .. } => Some(
                key_offsets
                    .iter()
                    .scan(0, |position, offset| {
                        *position += offset;
                        Some(*position)
                    })
                    .collect(),
            ),
            Input::Gen(_) => None,
        })
        .collect()
}
