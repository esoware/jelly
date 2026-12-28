use std::array;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use curve25519_dalek::{EdwardsPoint, Scalar as DalekScalar, edwards::CompressedEdwardsY};
use jelly_core::{
    Amount, AssetId, BalanceUpdate, ChainAdapter as _, ChainId, ChainSyncProgress, Clock,
    CoreError, CursorBytes, CursorScope, CursorStore, FailureKind, FeeSelection, KeyKind,
    KeyMaterial, Rejection, ReservationSlot, ScanStream, SignedTx, TxDetail, TxRequest, UnsignedTx,
    WalletEvent, WatchedAddress,
    test_util::{
        FakeClock, FakeEventSink, MemoryCursorStore, TxRequestBuilder, WatchedAddressBuilder,
    },
};
use jelly_keypair::{PathTemplate, test_util::test_seed};
pub(crate) use jelly_monero::test_util::{Recorded, recorded, recorded_block};
use jelly_monero::{
    Answered, BroadcastReply, Distribution, FeeLadder, MoneroAccount, MoneroAdapter, MoneroConfig,
    MoneroError, MoneroNode, NodeChoice, OutputPlace, SPEC,
};
use jelly_net::NetError;
use monero_address::{MoneroAddress, Network, SubaddressIndex};
use monero_interface::ScannableBlock;
use monero_wallet::block::{Block, BlockHeader};
use monero_wallet::ed25519::{Commitment, CompressedPoint, Point, Scalar};
use monero_wallet::primitives::keccak256;
use monero_wallet::ringct::{EncryptedAmount, PrunedRctProofs, RctBase, RctType};
use monero_wallet::transaction::{
    Input, NotPruned, Pruned, Timelock, Transaction, TransactionPrefix,
};
use monero_wallet::{Scanner, ViewPair, WalletOutput};
use parking_lot::Mutex;
use zeroize::Zeroizing;

pub(crate) const ENDPOINT: &str = "https://node.invalid:18081";
pub(crate) const OTHER_ENDPOINT: &str = "https://other.invalid:18081";

/// The recorded block's outputs are the first two on its chain.
const FIRST_RINGCT_BLOCK: u64 = 5;

/// Keeps the chain under the ten thousand outputs from which a ring's median is judged. The
/// chain is too young for that.
const OUTPUTS_PER_BLOCK: u64 = 3;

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
            output_index_for_first_ringct_output: Some(first_output_of(height)),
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

const fn first_output_of(height: u64) -> u64 {
    height.saturating_sub(FIRST_RINGCT_BLOCK) * OUTPUTS_PER_BLOCK
}

type Chain = BTreeMap<u64, ScannableBlock>;

fn chain_of(blocks: Vec<ScannableBlock>) -> Chain {
    blocks.into_iter().map(|block| (block.block.number() as u64, block)).collect()
}

/// The node behind [`OTHER_ENDPOINT`].
enum OtherNode {
    SameChain,
    Absent,
    Chain(Chain),
}

pub(crate) struct FakeNode {
    tip: Mutex<u64>,
    blocks: Mutex<Chain>,
    other: Mutex<OtherNode>,
    is_distrusted: AtomicBool,
    hash_calls: Mutex<Vec<(String, RangeInclusive<u64>)>>,
    /// The first block with a `RingCT` output, and what the chain holds through each block.
    outputs_through: Mutex<(u64, OutputsThrough)>,
    real_outputs: Mutex<HashMap<u64, [Point; 2]>>,
    published: Mutex<Vec<Vec<u8>>>,
    /// A mined transaction leaves the pool and comes back with a reorganization.
    pool: Mutex<BTreeMap<[u8; 32], Transaction<Pruned>>>,
    pool_requests: Mutex<Vec<Vec<[u8; 32]>>>,
    known_txids: Mutex<HashSet<[u8; 32]>>,
    /// What the ring node says it holds, whatever the network does.
    withheld_txids: Mutex<HashSet<[u8; 32]>>,
    denied_txids: Mutex<HashSet<[u8; 32]>>,
    refusal: Mutex<Option<Rejection>>,
    ring_endpoints: Mutex<Vec<String>>,
    ring_requests: Mutex<Vec<Vec<u64>>>,
    broadcast_endpoints: Mutex<Vec<Option<String>>>,
    known_endpoints: Mutex<Vec<Option<String>>>,
    named_failure: Mutex<Option<FailureKind>>,
    is_unreachable: AtomicBool,
    has_named_answers_lost: Mutex<bool>,
    missing_members: Mutex<HashSet<u64>>,
    rings_time_out_until: AtomicUsize,
    fee_calls: AtomicUsize,
    before_fees: Mutex<Option<FeesHook>>,
    distribution_calls: AtomicUsize,
    block_calls: AtomicUsize,
    blocks_served: AtomicUsize,
    before_blocks: Mutex<Option<BlocksHook>>,
    should_time_out: Mutex<Option<BlocksPredicate>>,
    before_broadcast: Mutex<Option<BroadcastHook>>,
}

type Pause = Pin<Box<dyn Future<Output = ()> + Send>>;

type OutputsThrough = Box<dyn Fn(u64) -> u64 + Send + Sync>;

type BlocksHook = Box<dyn Fn(&RangeInclusive<u64>) -> Pause + Send + Sync>;

type FeesHook = Box<dyn Fn() + Send + Sync>;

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
        Self {
            tip: Mutex::new(tip),
            blocks: Mutex::new(BTreeMap::new()),
            other: Mutex::new(OtherNode::SameChain),
            is_distrusted: AtomicBool::new(false),
            hash_calls: Mutex::new(Vec::new()),
            outputs_through: Mutex::new((
                FIRST_RINGCT_BLOCK,
                Box::new(|block| first_output_of(block + 1)),
            )),
            real_outputs: Mutex::new(HashMap::new()),
            published: Mutex::new(Vec::new()),
            pool: Mutex::new(BTreeMap::new()),
            pool_requests: Mutex::new(Vec::new()),
            known_txids: Mutex::new(HashSet::new()),
            withheld_txids: Mutex::new(HashSet::new()),
            denied_txids: Mutex::new(HashSet::new()),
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
            before_fees: Mutex::new(None),
            distribution_calls: AtomicUsize::new(0),
            block_calls: AtomicUsize::new(0),
            blocks_served: AtomicUsize::new(0),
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

    pub(crate) fn hook_fees(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.before_fees.lock() = Some(Box::new(hook));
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
        *self.blocks.lock() = chain_of(blocks);
    }

    pub(crate) fn serve_elsewhere(&self, blocks: Vec<ScannableBlock>) {
        *self.other.lock() = OtherNode::Chain(chain_of(blocks));
    }

    pub(crate) fn leave_no_other_node(&self) {
        *self.other.lock() = OtherNode::Absent;
    }

    /// The endpoint and the range of every request for block ids.
    pub(crate) fn hash_calls(&self) -> Vec<(String, RangeInclusive<u64>)> {
        self.hash_calls.lock().clone()
    }

    fn endpoint_for(&self, choice: NodeChoice<'_>) -> Result<String, MoneroError> {
        let is_absent = matches!(*self.other.lock(), OtherNode::Absent);
        let endpoint = match choice {
            NodeChoice::Any if self.is_distrusted.load(Ordering::SeqCst) && !is_absent => {
                OTHER_ENDPOINT
            }
            NodeChoice::Only(url) => url,
            NodeChoice::AnyBut(ENDPOINT) if is_absent => {
                let chain = ChainId::Monero;
                return Err(MoneroError::Net(NetError::NoEndpoints { chain }));
            }
            NodeChoice::AnyBut(ENDPOINT) => OTHER_ENDPOINT,
            NodeChoice::Any | NodeChoice::AnyBut(_) => ENDPOINT,
        };
        Ok(endpoint.to_owned())
    }

    fn read_chain<T>(&self, endpoint: &str, read: impl FnOnce(&Chain) -> T) -> T {
        if endpoint == OTHER_ENDPOINT
            && let OtherNode::Chain(ref chain) = *self.other.lock()
        {
            return read(chain);
        }
        read(&self.blocks.lock())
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
        self.pool.lock().remove(txid);
    }

    pub(crate) fn relay(&self, txid: [u8; 32], transaction: Transaction<Pruned>) {
        self.pool.lock().insert(txid, transaction);
    }

    /// The transactions of every request for some in the pool.
    pub(crate) fn pool_requests(&self) -> Vec<Vec<[u8; 32]>> {
        self.pool_requests.lock().clone()
    }

    fn pooled(&self) -> BTreeMap<[u8; 32], Transaction<Pruned>> {
        let blocks = self.blocks.lock();
        let mined: HashSet<&[u8; 32]> =
            blocks.values().flat_map(|block| &block.block.transactions).collect();
        let pool = self.pool.lock();
        let is_waiting = |(txid, _): &(&[u8; 32], _)| !mined.contains(txid);
        pool.iter().filter(is_waiting).map(|(&txid, held)| (txid, held.clone())).collect()
    }

    /// The ring node goes on claiming it, and no other node has it.
    pub(crate) fn withhold(&self, txid: [u8; 32]) {
        self.withheld_txids.lock().insert(txid);
        self.forget(&txid);
    }

    /// The ring node stops claiming it, whatever the network holds.
    pub(crate) fn deny(&self, txid: [u8; 32]) {
        self.denied_txids.lock().insert(txid);
    }

    pub(crate) fn refuse_with(&self, refusal: Option<Rejection>) {
        *self.refusal.lock() = refusal;
    }

    pub(crate) fn ring_endpoints(&self) -> Vec<String> {
        self.ring_endpoints.lock().clone()
    }

    /// The positions of every request, whether or not it was answered.
    pub(crate) fn ring_requests(&self) -> Vec<Vec<u64>> {
        self.ring_requests.lock().clone()
    }

    pub(crate) fn is_distrusted(&self) -> bool {
        self.is_distrusted.load(Ordering::SeqCst)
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

    pub(crate) fn distribute(
        &self,
        first_block: u64,
        outputs_through: impl Fn(u64) -> u64 + Send + Sync + 'static,
    ) {
        *self.outputs_through.lock() = (first_block, Box::new(outputs_through));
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
        self.relay(transaction.hash(), Transaction::<Pruned>::from(transaction.clone()));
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
}

#[async_trait]
impl MoneroNode for FakeNode {
    async fn tip_height(&self) -> Result<u64, MoneroError> {
        let endpoint = self.endpoint_for(NodeChoice::Any)?;
        if endpoint == OTHER_ENDPOINT
            && let OtherNode::Chain(ref chain) = *self.other.lock()
        {
            return Ok(*chain.keys().last().expect("the other node has a chain"));
        }
        Ok(*self.tip.lock())
    }

    async fn blocks(
        &self,
        choice: NodeChoice<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Answered<Vec<ScannableBlock>>, MoneroError> {
        let before = self.before_blocks.lock().as_ref().map(|hook| hook(&range));
        if let Some(before) = before {
            before.await;
        }
        self.block_calls.fetch_add(1, Ordering::SeqCst);
        if self.should_time_out.lock().as_ref().is_some_and(|should| should(&range)) {
            return Err(timed_out());
        }
        let endpoint = self.endpoint_for(choice)?;
        let value: Vec<ScannableBlock> = self.read_chain(&endpoint, |chain| {
            range.filter_map(|height| chain.get(&height).cloned()).collect()
        });
        self.blocks_served.fetch_add(value.len(), Ordering::SeqCst);
        Ok(Answered { value, endpoint })
    }

    async fn block_hashes(
        &self,
        choice: NodeChoice<'_>,
        range: RangeInclusive<u64>,
    ) -> Result<Vec<[u8; 32]>, MoneroError> {
        let endpoint = self.endpoint_for(choice)?;
        self.hash_calls.lock().push((endpoint.clone(), range.clone()));
        let hashes: Option<Vec<[u8; 32]>> = self.read_chain(&endpoint, |chain| {
            range.map(|height| Some(chain.get(&height)?.block.hash())).collect()
        });
        hashes.ok_or_else(timed_out)
    }

    fn distrust(&self, endpoint: &str) {
        assert_eq!(endpoint, ENDPOINT, "only the first node is on another branch");
        self.is_distrusted.store(true, Ordering::SeqCst);
    }

    async fn fee_ladder(&self) -> Result<FeeLadder, MoneroError> {
        self.fee_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(hook) = self.before_fees.lock().as_ref() {
            hook();
        }
        Ok(FeeLadder::new(RATES, 1).expect("the fake's rates are not zero"))
    }

    async fn distribution(
        &self,
        height: u64,
        _own: &[OutputPlace],
    ) -> Result<Distribution, MoneroError> {
        self.distribution_calls.fetch_add(1, Ordering::SeqCst);
        let guard = self.outputs_through.lock();
        let (first_block, ref outputs_through) = *guard;
        let cumulative = (first_block..=height).map(outputs_through).collect();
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
        endpoint: Option<&str>,
        transaction: &Transaction,
    ) -> Result<BroadcastReply, MoneroError> {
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

    async fn is_known(
        &self,
        choice: NodeChoice<'_>,
        txid: [u8; 32],
    ) -> Result<Answered<bool>, MoneroError> {
        let endpoint = self.endpoint_for(choice)?;
        let asked = (!matches!(choice, NodeChoice::Any)).then_some(endpoint.as_str());
        self.known_endpoints.lock().push(asked.map(str::to_owned));
        self.refuse_named(asked)?;
        let is_claimed = endpoint == ENDPOINT && self.withheld_txids.lock().contains(&txid);
        let is_denied = endpoint == ENDPOINT && self.denied_txids.lock().contains(&txid);
        let value = !is_denied && (is_claimed || self.known_txids.lock().contains(&txid));
        Ok(Answered { value, endpoint })
    }

    async fn pool_txids(&self) -> Result<Answered<Vec<[u8; 32]>>, MoneroError> {
        let value = self.pooled().into_keys().collect();
        Ok(Answered { value, endpoint: self.endpoint_for(NodeChoice::Any)? })
    }

    async fn pool_transactions(
        &self,
        _endpoint: &str,
        txids: &[[u8; 32]],
    ) -> Result<Vec<([u8; 32], Transaction<Pruned>)>, MoneroError> {
        self.pool_requests.lock().push(txids.to_vec());
        let pooled = self.pooled();
        Ok(txids.iter().filter_map(|txid| Some((*txid, pooled.get(txid)?.clone()))).collect())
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
    let adapter = MoneroAdapter::new(
        Arc::<FakeNode>::clone(&harness.node),
        account.clone(),
        config,
        Arc::<MemoryCursorStore>::clone(&harness.cursors),
        Arc::<FakeClock>::clone(&harness.clock),
        restore_height,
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

pub(crate) fn balance_updates(events: &[WalletEvent]) -> Vec<BalanceUpdate> {
    let of_event = |event: &WalletEvent| match event {
        WalletEvent::BalanceChanged(update) => Some(update.clone()),
        WalletEvent::TxDetected(_)
        | WalletEvent::TxUpdated(_)
        | WalletEvent::TxConfirmed(_)
        | WalletEvent::TxDropped(_)
        | WalletEvent::TxRetracted(_)
        | WalletEvent::SyncProgress(_)
        | WalletEvent::ControlChanged(_) => None,
    };
    events.iter().filter_map(of_event).collect()
}

/// What each announcement said is free.
pub(crate) fn free_balances(events: &[WalletEvent], address_id: i64) -> Vec<Amount> {
    let updates = balance_updates(events).into_iter();
    updates
        .filter(|update| update.address_id == address_id)
        .map(|update| free_of(&update))
        .collect()
}

pub(crate) fn free_of(update: &BalanceUpdate) -> Amount {
    update.held.values().fold(update.balance, |left, held| left.saturating_sub(*held))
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
    let adapter = MoneroAdapter::new(node, account.clone(), config, cursors, clock, height)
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

/// wallet2's `check_tx_key`, which every explorer that proves a payment follows: what the outputs
/// of `signed` that `tx_key` opens pay `address`.
pub(crate) fn check_tx_key(signed: &SignedTx, tx_key: &str, address: &str) -> u64 {
    let transaction = Transaction::<NotPruned>::read(&mut signed.raw.as_bytes())
        .expect("the signed bytes decode");
    let Transaction::V2 { prefix, proofs: Some(proofs) } = transaction else {
        panic!("a signed transaction carries RingCT proofs");
    };
    let address = MoneroAddress::from_str(Network::Mainnet, address).expect("an address");
    let point = |point: Point| {
        let compressed = CompressedEdwardsY(point.compress().to_bytes());
        compressed.decompress().expect("a curve point")
    };
    let key = DalekScalar::from_canonical_bytes(bytes32(tx_key)).expect("a reduced key");
    let derivation = (point(address.view()) * key).mul_by_cofactor().compress().to_bytes();
    let hash_to_scalar =
        |parts: &[&[u8]]| DalekScalar::from_bytes_mod_order(keccak256(parts.concat()));

    let mut received = 0;
    for (place, output) in prefix.outputs.iter().enumerate() {
        let place_byte = u8::try_from(place).expect("a varint of one byte");
        let shared = hash_to_scalar(&[&derivation, &[place_byte]]);
        let tag = keccak256([b"view_tag".as_slice(), &derivation, &[place_byte]].concat())[0];
        let own_key = (EdwardsPoint::mul_base(&shared) + point(address.spend())).compress();
        if output.view_tag != Some(tag) || output.key.to_bytes() != own_key.to_bytes() {
            continue;
        }
        let EncryptedAmount::Compact { amount } = &proofs.base.encrypted_amounts[place] else {
            panic!("every amount since 2019 is encrypted in eight bytes");
        };
        let pad = keccak256([b"amount".as_slice(), shared.as_bytes()].concat());
        let amount = u64::from_le_bytes(array::from_fn(|at| amount[at] ^ pad[at]));
        let mask = hash_to_scalar(&[b"commitment_mask", shared.as_bytes()]);
        let mask = Scalar::read(&mut mask.as_bytes().as_slice()).expect("a reduced mask");
        let commitment = Commitment::new(mask, amount).commit().compress();
        assert_eq!(
            commitment, proofs.base.commitments[place],
            "the amount is the one committed to"
        );
        received += amount;
    }
    received
}
