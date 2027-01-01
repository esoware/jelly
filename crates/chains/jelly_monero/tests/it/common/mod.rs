use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainAdapter as _, ChainId, ChainSyncProgress, Clock, CoreError, CursorBytes,
    CursorScope, CursorStore, FailureKind, FeeSelection, KeyKind, KeyMaterial, Rejection,
    ReservationSlot, ScanStream, SignedTx, TxDetail, TxRequest, UnsignedTx, WalletEvent,
    WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
        balance_updates,
    },
};
use jelly_keypair::{PathTemplate, test_util::test_seed};
pub(crate) use jelly_monero::test_util::{Recorded, recorded, recorded_block};
use jelly_monero::{
    BroadcastReply, Distribution, FeeLadder, MemPool, MoneroAccount, MoneroAdapter, MoneroConfig,
    MoneroError, MoneroNode, NodeChoice, SPEC,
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
use zeroize::Zeroizing;

pub(crate) const ENDPOINT: &str = "https://node.invalid:18081";
const OTHER_ENDPOINT: &str = "https://other.invalid:18081";

/// Four a block, from the recorded one on, which is block 5.
const fn outputs_through(height: u64) -> u64 {
    height.saturating_sub(4) * 4
}

/// Decoy selection draws output ages with a median of about a day and a half and
/// rejects any older than the chain, so a shorter chain can't fill a ring.
pub(crate) const CHAIN_BLOCKS: u64 = 3_000;

pub(crate) const RATES: [u64; 3] = [1, 4, 16];

const RING_LEN: u8 = 16;

pub(crate) fn hd_account(index: u32) -> KeyMaterial {
    let path = PathTemplate::parse(SPEC.default_path).path_at(index).expect("the default path");
    test_seed().key_material_at(SPEC.key_kind, &path).expect("an account key")
}

pub(crate) fn bytes32(value: &str) -> [u8; 32] {
    hex::decode(value).expect("hex").try_into().expect("32 bytes")
}

pub(crate) fn account(recorded: &Recorded) -> MoneroAccount {
    MoneroAccount::from_spend_bytes(&bytes32(&recorded.spend_key)).expect("a reduced key")
}

/// Account `a` of `vectors/monero_seed.json`.
const STRANGER_SPEND: &str = "8d8c8eeca38ac3b46aa293fd519b3860e96b5f873c12a95e3e1cdeda0bac4903";
const STRANGER_VIEW: &str = "99c57d1f0f997bc8ca98559a0ccc3fada3899756e63d1516dba58b7e468cfc05";

pub(crate) fn stranger() -> MoneroAccount {
    MoneroAccount::from_spend_bytes(&bytes32(STRANGER_SPEND)).expect("a reduced key")
}

pub(crate) fn paid_to_stranger(
    block: ScannableBlock,
    subaddresses: &[SubaddressIndex],
) -> Vec<WalletOutput> {
    scanned_with(&stranger(), STRANGER_VIEW, block, subaddresses)
}

/// The last block a pass read.
pub(crate) fn synced_height(progress: ChainSyncProgress) -> Option<u64> {
    progress.tip_height?.checked_sub(progress.blocks_left?)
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
    scanned_with(&account(recorded), &recorded.view_key, block, subaddresses)
}

fn scanned_with(
    account: &MoneroAccount,
    view_key: &str,
    block: ScannableBlock,
    subaddresses: &[SubaddressIndex],
) -> Vec<WalletOutput> {
    let spend = CompressedPoint::from(account.public_spend())
        .decompress()
        .expect("a public spend key is a curve point");
    let view = Zeroizing::new(
        Scalar::read(&mut bytes32(view_key).as_slice()).expect("a reduced view key"),
    );
    let view_pair = ViewPair::new(spend, view).expect("the keys are a usable view pair");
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

#[derive(Debug, Default)]
pub(crate) struct ChainBuilder {
    previous: [u8; 32],
    blocks: Vec<ScannableBlock>,
}

impl ChainBuilder {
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
            output_index_for_first_ringct_output: Some(outputs_through(height - 1)),
        });
        self
    }

    pub(crate) fn finish(self) -> Vec<ScannableBlock> {
        self.blocks
    }

    pub(crate) fn blocks(&self) -> &[ScannableBlock] {
        &self.blocks
    }
}

type Chain = BTreeMap<u64, ScannableBlock>;

fn chain_of(blocks: Vec<ScannableBlock>) -> Chain {
    blocks.into_iter().map(|block| (block.block.number() as u64, block)).collect()
}

pub(crate) struct FakeNode {
    tip: Mutex<u64>,
    blocks: Mutex<Chain>,
    /// What the node behind [`OTHER_ENDPOINT`] has instead.
    other_blocks: Mutex<Option<Chain>>,
    is_distrusted: AtomicBool,
    is_cooling_down: AtomicBool,
    outputs_through: Mutex<Box<dyn Fn(u64) -> u64 + Send + Sync>>,
    real_outputs: Mutex<HashMap<u64, [Point; 2]>>,
    published: Mutex<Vec<Vec<u8>>>,
    known_txids: Mutex<HashSet<[u8; 32]>>,
    /// What only the ring node says it holds.
    withheld_txids: Mutex<HashSet<[u8; 32]>>,
    /// A mined transaction leaves it and comes back with a reorganization.
    pool: Mutex<BTreeMap<[u8; 32], Transaction<Pruned>>>,
    refusal: Mutex<Option<Rejection>>,
    ring_endpoints: Mutex<Vec<String>>,
    /// The positions of every request, whether or not it was answered.
    ring_requests: Mutex<Vec<Vec<u64>>>,
    broadcast_endpoints: Mutex<Vec<Option<String>>>,
    known_endpoints: Mutex<Vec<Option<String>>>,
    named_failure: Mutex<Option<FailureKind>>,
    is_unreachable: AtomicBool,
    has_named_answers_lost: Mutex<bool>,
    missing_members: Mutex<HashSet<u64>>,
    rings_time_out_until: AtomicUsize,
    fee_calls: AtomicUsize,
    distribution_calls: AtomicUsize,
    block_endpoints: Mutex<Vec<String>>,
    blocks_served: AtomicUsize,
    max_blocks_at_once: AtomicUsize,
    before_blocks: Mutex<Option<BlocksHook>>,
    should_time_out: Mutex<Option<BlocksPredicate>>,
    before_broadcast: Mutex<Option<BroadcastHook>>,
    before_fees: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    before_distribution: Mutex<Option<DistributionHook>>,
}

type Pause = Pin<Box<dyn Future<Output = ()> + Send>>;

type BlocksHook = Box<dyn Fn(&RangeInclusive<u64>) -> Pause + Send + Sync>;

type BlocksPredicate = Box<dyn Fn(&RangeInclusive<u64>) -> bool + Send + Sync>;

type DistributionHook = Box<dyn Fn() -> Pause + Send + Sync>;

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
        Self {
            tip: Mutex::new(tip),
            blocks: Mutex::new(BTreeMap::new()),
            other_blocks: Mutex::new(None),
            is_distrusted: AtomicBool::new(false),
            is_cooling_down: AtomicBool::new(false),
            outputs_through: Mutex::new(Box::new(outputs_through)),
            real_outputs: Mutex::new(HashMap::new()),
            published: Mutex::new(Vec::new()),
            known_txids: Mutex::new(HashSet::new()),
            withheld_txids: Mutex::new(HashSet::new()),
            pool: Mutex::new(BTreeMap::new()),
            refusal: Mutex::new(None),
            ring_endpoints: Mutex::new(Vec::new()),
            ring_requests: Mutex::new(Vec::new()),
            broadcast_endpoints: Mutex::new(Vec::new()),
            known_endpoints: Mutex::new(Vec::new()),
            named_failure: Mutex::new(None),
            is_unreachable: AtomicBool::new(false),
            has_named_answers_lost: Mutex::new(false),
            missing_members: Mutex::new(HashSet::new()),
            rings_time_out_until: AtomicUsize::new(0),
            fee_calls: AtomicUsize::new(0),
            distribution_calls: AtomicUsize::new(0),
            block_endpoints: Mutex::new(Vec::new()),
            blocks_served: AtomicUsize::new(0),
            max_blocks_at_once: AtomicUsize::new(usize::MAX),
            before_blocks: Mutex::new(None),
            should_time_out: Mutex::new(None),
            before_broadcast: Mutex::new(None),
            before_fees: Mutex::new(None),
            before_distribution: Mutex::new(None),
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

    pub(crate) fn stop_after_blocks(&self, count: usize) {
        self.max_blocks_at_once.store(count, Ordering::SeqCst);
    }

    pub(crate) fn hook_broadcasts(
        &self,
        hook: impl Fn(Option<&str>) -> Pause + Send + Sync + 'static,
    ) {
        *self.before_broadcast.lock() = Some(Box::new(hook));
    }

    pub(crate) fn hook_fees(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.before_fees.lock() = Some(Box::new(hook));
    }

    pub(crate) fn hook_distributions(&self, hook: impl Fn() -> Pause + Send + Sync + 'static) {
        *self.before_distribution.lock() = Some(Box::new(hook));
    }

    pub(crate) fn serve(&self, blocks: Vec<ScannableBlock>) {
        *self.blocks.lock() = chain_of(blocks);
    }

    pub(crate) fn serve_elsewhere(&self, blocks: Vec<ScannableBlock>) {
        *self.other_blocks.lock() = Some(chain_of(blocks));
    }

    fn endpoint_for<'a>(&self, choice: NodeChoice<'a>) -> &'a str {
        match choice {
            NodeChoice::Only(url) => url,
            NodeChoice::AnyBut(ENDPOINT) => OTHER_ENDPOINT,
            NodeChoice::Any if self.is_distrusted.load(Ordering::SeqCst) => OTHER_ENDPOINT,
            NodeChoice::Any | NodeChoice::AnyBut(_) => ENDPOINT,
        }
    }

    fn read_chain<T>(&self, endpoint: &str, read: impl FnOnce(&Chain) -> T) -> T {
        match *self.other_blocks.lock() {
            Some(ref other) if endpoint == OTHER_ENDPOINT => read(other),
            _ => read(&self.blocks.lock()),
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
        self.withheld_txids.lock().remove(txid);
        self.pool.lock().remove(txid);
    }

    /// Every node claims it from now on.
    pub(crate) fn know(&self, txid: [u8; 32]) {
        self.known_txids.lock().insert(txid);
    }

    /// The ring node goes on claiming it, and no other node has it.
    pub(crate) fn withhold(&self, txid: [u8; 32]) {
        self.forget(&txid);
        self.withheld_txids.lock().insert(txid);
    }

    pub(crate) fn refuse_with(&self, refusal: Rejection) {
        *self.refusal.lock() = Some(refusal);
    }

    pub(crate) fn ring_endpoints(&self) -> Vec<String> {
        self.ring_endpoints.lock().clone()
    }

    pub(crate) fn ring_requests(&self) -> Vec<Vec<u64>> {
        self.ring_requests.lock().clone()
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

    /// No node can be offered a transaction.
    pub(crate) fn set_unreachable(&self) {
        self.set_named_unreachable(true);
        self.is_unreachable.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_named_with(&self, kind: FailureKind) {
        *self.named_failure.lock() = Some(kind);
    }

    pub(crate) fn lose_named_answers(&self) {
        *self.has_named_answers_lost.lock() = true;
    }

    pub(crate) fn drop_member(&self, position: u64) {
        self.missing_members.lock().insert(position);
    }

    /// Serves a commitment of order four there.
    pub(crate) fn twist_member(&self, position: u64) {
        let twisted = CompressedPoint::from([0; 32]).decompress().expect("a curve point");
        self.real_outputs.lock().insert(position, [unowned_point(0xa1, position), twisted]);
    }

    pub(crate) fn distribute(&self, outputs_through: impl Fn(u64) -> u64 + Send + Sync + 'static) {
        *self.outputs_through.lock() = Box::new(outputs_through);
    }

    pub(crate) fn cool_ring_node_down(&self) {
        self.is_cooling_down.store(true, Ordering::SeqCst);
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
        self.pool.lock().insert(transaction.hash(), transaction.clone().into());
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
        self.block_endpoints.lock().len()
    }

    pub(crate) fn block_endpoints(&self) -> Vec<String> {
        self.block_endpoints.lock().clone()
    }
}

#[async_trait]
impl MoneroNode for FakeNode {
    async fn tip_height(&self) -> Result<u64, MoneroError> {
        let is_other = self.endpoint_for(NodeChoice::Any) == OTHER_ENDPOINT;
        let other_tip =
            self.other_blocks.lock().as_ref().and_then(|chain| chain.keys().last().copied());
        Ok(other_tip.filter(|_| is_other).unwrap_or_else(|| *self.tip.lock()))
    }

    async fn blocks(
        &self,
        choice: NodeChoice<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<(Vec<ScannableBlock>, String), MoneroError> {
        let before = self.before_blocks.lock().as_ref().map(|hook| hook(&range));
        if let Some(before) = before {
            before.await;
        }
        let endpoint = self.endpoint_for(choice);
        self.block_endpoints.lock().push(endpoint.to_owned());
        if self.should_time_out.lock().as_ref().is_some_and(|should| should(&range)) {
            return Err(timed_out());
        }
        let range = range.take(self.max_blocks_at_once.load(Ordering::SeqCst));
        let blocks: Vec<ScannableBlock> = self.read_chain(endpoint, |chain| {
            range.filter_map(|height| chain.get(&height).cloned()).collect()
        });
        self.blocks_served.fetch_add(blocks.len(), Ordering::SeqCst);
        Ok((blocks, endpoint.to_owned()))
    }

    async fn block_hashes(
        &self,
        choice: NodeChoice<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<[u8; 32]>, MoneroError> {
        let hashes: Option<Vec<[u8; 32]>> = self.read_chain(self.endpoint_for(choice), |chain| {
            range.map(|height| Some(chain.get(&height)?.block.hash())).collect()
        });
        hashes.ok_or_else(timed_out)
    }

    fn distrust(&self, endpoint: &str) {
        self.is_distrusted.store(endpoint == ENDPOINT, Ordering::SeqCst);
    }

    fn is_cooling_down(&self, endpoint: &str) -> bool {
        endpoint == ENDPOINT && self.is_cooling_down.load(Ordering::SeqCst)
    }

    async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError> {
        self.fee_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = self.before_fees.lock().as_ref() {
            hook();
        }
        Ok(FeeLadder::new(RATES, 1).expect("the fake's rates are not zero"))
    }

    async fn distribution(&self, height: u64) -> Result<Distribution, MoneroError> {
        self.distribution_calls.fetch_add(1, Ordering::SeqCst);
        let before = self.before_distribution.lock().as_ref().map(|hook| hook());
        if let Some(before) = before {
            before.await;
        }
        let cumulative = (0..=height).map(&*self.outputs_through.lock()).collect();
        Ok(Distribution::new(cumulative, height, ENDPOINT))
    }

    async fn ring_members(
        &self,
        endpoint: &str,
        indexes: &[u64],
    ) -> Result<Vec<Option<[Point; 2]>>, MoneroError> {
        self.ring_requests.lock().push(indexes.to_vec());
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
        choice: NodeChoice<'_>,
        transaction: &Transaction,
    ) -> Result<BroadcastReply, MoneroError> {
        let endpoint = named(choice);
        self.broadcast_endpoints.lock().push(endpoint.map(str::to_owned));
        let before = self.before_broadcast.lock().as_ref().map(|hook| hook(endpoint));
        if let Some(before) = before {
            before.await;
        }
        self.refuse_named(endpoint)?;
        if self.is_unreachable.load(Ordering::SeqCst) {
            return Err(MoneroError::Net(NetError::NoEndpoints { chain: ChainId::Monero }));
        }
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

    async fn is_known(&self, choice: NodeChoice<'_>, txid: [u8; 32]) -> Result<bool, MoneroError> {
        let endpoint = named(choice);
        self.known_endpoints.lock().push(endpoint.map(str::to_owned));
        self.refuse_named(endpoint)?;
        let is_withheld = endpoint.is_some() && self.withheld_txids.lock().contains(&txid);
        Ok(is_withheld || self.known_txids.lock().contains(&txid))
    }

    async fn pool(&self, known: &HashSet<[u8; 32]>) -> Result<MemPool, MoneroError> {
        let blocks = self.blocks.lock();
        let mut pool = self.pool.lock().clone();
        pool.retain(|txid, _| {
            !blocks.values().any(|block| block.block.transactions.contains(txid))
        });
        let txids = pool.keys().copied().collect();
        pool.retain(|txid, _| !known.contains(txid));
        Ok((txids, pool.into_iter().collect()))
    }
}

const fn named(choice: NodeChoice<'_>) -> Option<&str> {
    match choice {
        NodeChoice::Only(url) => Some(url),
        NodeChoice::Any | NodeChoice::AnyBut(_) => None,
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
        lookahead_major: 2,
        lookahead_minor: 2,
        checkpoint_interval: Duration::from_secs(0),
        ..MoneroConfig::default()
    }
}

pub(crate) fn base_chain(height: u64) -> ChainBuilder {
    ChainBuilder::default().recorded(recorded_block(&recorded())).run(height + 1, CHAIN_BLOCKS, 1)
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
        let adapter = fixture_adapter(
            Arc::<FakeNode>::clone(&node),
            Arc::<MemoryCursorStore>::clone(&cursors),
            Arc::<FakeClock>::clone(&clock),
            config,
        )
        .await;
        let primary = account.address(0, 0);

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
    reopen_generated(harness, account, restore_height, None, config).await
}

pub(crate) async fn reopen_generated(
    harness: &Harness,
    account: MoneroAccount,
    restore_height: u64,
    generated_at_unix_secs: Option<i64>,
    config: MoneroConfig,
) -> MoneroAdapter {
    let adapter = MoneroAdapter::new(
        Arc::<FakeNode>::clone(&harness.node),
        account.clone(),
        config,
        Arc::<MemoryCursorStore>::clone(&harness.cursors),
        Arc::<FakeClock>::clone(&harness.clock),
        restore_height,
        generated_at_unix_secs,
    )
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

/// What each announcement said is free.
pub(crate) fn balances_announced(events: &[WalletEvent], address_id: i64) -> Vec<Amount> {
    let updates = balance_updates(events).into_iter();
    updates
        .filter(|update| update.address_id == address_id)
        .map(|update| {
            update.held.values().fold(update.balance, |free, held| free.saturating_sub(*held))
        })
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
    let adapter = MoneroAdapter::new(node, account.clone(), config, cursors, clock, height, None)
        .await
        .expect("the adapter builds");
    adapter
        .set_watch_set(&[watched(PRIMARY_ID, 0, 0, &account.address(0, 0))])
        .await
        .expect("the watch set is taken");
    adapter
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
