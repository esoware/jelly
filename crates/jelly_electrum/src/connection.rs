use std::collections::{BTreeMap, BTreeSet, HashMap};

use bitcoin::consensus::encode::serialize_hex;
use bitcoin::hashes::sha256d;
use bitcoin::{ScriptBuf, Transaction, Txid, block};
use jelly_core::{EndpointLabel, FeeRate};
use jelly_net::{NetError, Sockets};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::join;
use tokio::sync::Mutex as AsyncMutex;

use crate::chain::{BlockProof, ElectrumChain, OldBlocks};
use crate::error::ElectrumError;
use crate::fee::{EstimationMode, FeeReading, HistogramBucket, MempoolInfo, read_btc_per_kvb};
use crate::header::{Tip, has_work, header_from_hex, is_linked};
use crate::history::{HistoryEntry, Listing};
use crate::merkle::{Flaw, root_of};
use crate::method::Method;
use crate::reject::classify_rejection;
use crate::rpc_socket::RpcSocket;
use crate::script_hash::ElectrumScriptHash;
use crate::tx::tx_from_bytes;
use crate::unspent::Unspent;
use crate::version::{ProtocolVersion, ServerVersion};

const TARGET: &str = "jelly::electrum::connection";

pub(crate) struct Connection {
    socket: RpcSocket,
    version: ServerVersion,
    chain: ElectrumChain,
    registration: AsyncMutex<Option<Registration>>,
    read_histories: Mutex<HashMap<ScriptBuf, ReadHistory>>,
}

struct ReadHistory {
    /// The one announced for it. Servers disagree on the order a status covers, so it means nothing
    /// on another connection.
    status: Option<String>,
    entries: Vec<HistoryEntry>,
}

struct Registration {
    scripts: Vec<ScriptBuf>,
    seen: u64,
    /// Nothing before it was announced, so a sync has to cover the gap.
    is_fresh: bool,
}

impl Connection {
    /// The protocol requires `server.version` as the first call and allows it once.
    pub(crate) async fn open(
        sockets: &dyn Sockets,
        chain: ElectrumChain,
        batches_in_flight: usize,
    ) -> Result<Self, ElectrumError> {
        let endpoint = sockets.label().clone();
        let socket = RpcSocket::open(sockets.open().await?, endpoint, batches_in_flight);
        let version = ServerVersion::negotiate(&socket).await?;
        Ok(Self {
            socket,
            version,
            chain,
            registration: AsyncMutex::new(None),
            read_histories: Mutex::default(),
        })
    }

    fn label(&self) -> &EndpointLabel {
        self.socket.label()
    }

    pub(crate) fn software(&self) -> &str {
        &self.version.software
    }

    pub(crate) const fn protocol(&self) -> ProtocolVersion {
        self.version.protocol
    }

    pub(crate) fn is_live(&self) -> bool {
        self.socket.is_live()
    }

    /// Whether the server still reads this socket. An error is an answer too.
    pub(crate) async fn is_answering(&self) -> bool {
        let answer: Result<Box<RawValue>, ElectrumError> =
            self.socket.call(Method::Ping, &[(); 0]).await;
        matches!(answer, Ok(_) | Err(ElectrumError::Rpc { .. }))
    }

    /// The protocol has no plain tip read, so this also subscribes the socket to header
    /// pushes.
    pub(crate) async fn tip(&self) -> Result<Tip, ElectrumError> {
        let wire: TipWire = self.socket.call(Method::HeadersSubscribe, &[(); 0]).await?;
        let header = self.header(Method::HeadersSubscribe, &wire.hex)?;
        Ok(Tip { height: wire.height, unix_seconds: header.time })
    }

    /// Waits without the lock so concurrent callers all wake on the next push, which stays unread
    /// until [`Self::mark_read`].
    pub(crate) async fn wait(&self, scripts: &[ScriptBuf]) -> Result<(), ElectrumError> {
        let seen = {
            let mut registration = self.registration.lock().await;
            let Some(registered) = registration.as_mut() else {
                self.tip().await?;
                self.register_scripts(scripts).await?;
                let seen = *self.socket.notices().borrow();
                *registration =
                    Some(Registration { scripts: scripts.to_vec(), seen, is_fresh: true });
                return Ok(());
            };
            if registered.scripts != scripts {
                self.register_scripts(scripts).await?;
                registered.scripts = scripts.to_vec();
            }
            if registered.is_fresh {
                return Ok(());
            }
            registered.seen
        };
        let mut notices = self.socket.notices();
        let is_closed = notices.wait_for(|count| *count != seen).await.is_err();
        if is_closed || !self.is_live() {
            return Err(ElectrumError::closed(self.label()));
        }
        Ok(())
    }

    pub(crate) async fn mark_read(&self) {
        if let Some(registered) = self.registration.lock().await.as_mut() {
            registered.seen = *self.socket.notices().borrow();
            registered.is_fresh = false;
        }
    }

    /// A refusal is fine, since the header subscription still wakes the watch every block.
    async fn register_scripts(&self, scripts: &[ScriptBuf]) -> Result<(), ElectrumError> {
        match self.statuses(scripts).await {
            Err(error @ ElectrumError::Net(NetError::RateLimited { .. })) => {
                tracing::debug!(
                    target: TARGET,
                    %error,
                    "the script registrations were refused; watching headers only"
                );
                Ok(())
            }
            answered => answered.map(drop),
        }
    }

    /// Asking again is allowed, and answers with the status as it is now.
    async fn statuses(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Option<String>, ElectrumError>>, ElectrumError> {
        self.socket.call_each(Method::ScripthashSubscribe, &script_hashes(scripts)).await
    }

    /// The blocks are the proof. `server.features` names a genesis too, but that is only a claim.
    pub(crate) async fn prove(&self) -> Result<(), ElectrumError> {
        let heights: Vec<u32> = self.chain.proofs().map(|proof| proof.height).collect();
        let headers = self.block_headers(&heights).await?;
        let served_hashes = headers.iter().map(block::Header::block_hash);
        for (proof, found) in self.chain.proofs().zip(served_hashes) {
            if found != proof.hash {
                return Err(ElectrumError::WrongChain {
                    endpoint: self.label().clone(),
                    height: proof.height,
                    expected: Box::new(proof.hash),
                    found: Box::new(found),
                });
            }
        }
        Ok(())
    }

    pub(crate) async fn block_headers(
        &self,
        heights: &[u32],
    ) -> Result<Vec<block::Header>, ElectrumError> {
        let params: Vec<(u32,)> = heights.iter().map(|height| (*height,)).collect();
        let hexes: Vec<String> = self.socket.call_many(Method::BlockHeader, &params).await?;
        hexes.iter().map(|text| self.header(Method::BlockHeader, text)).collect()
    }

    /// The header of the block that holds each of `mined`. `None` where this server can't show that
    /// it does, as for a while after a reorganization.
    pub(crate) async fn inclusions(
        &self,
        mined: &[(Txid, u32)],
        old_blocks: OldBlocks,
    ) -> Result<Vec<Option<block::Header>>, ElectrumError> {
        let distinct: BTreeSet<u32> = mined.iter().map(|(_, height)| *height).collect();
        let heights: Vec<u32> = distinct.into_iter().collect();
        let Some(proof) = self.chain.block_proof else {
            let headers = self.block_headers(&heights).await?;
            let by_height: BTreeMap<u32, block::Header> =
                heights.into_iter().zip(headers).collect();
            return Ok(mined.iter().map(|(_, height)| by_height.get(height).copied()).collect());
        };
        let (headers, branches) = join!(
            self.real_headers(proof, &heights, old_blocks),
            self.socket.call_each::<_, MerkleWire>(Method::GetMerkle, mined)
        );
        let headers = headers?;
        let mut included = Vec::with_capacity(mined.len());
        for (&(txid, height), branch) in mined.iter().zip(branches?) {
            let header = headers[&height];
            let is_included = match branch {
                Ok(branch) if branch.block_height == height => {
                    self.is_included(proof, txid, height, &header, &branch).await?
                }
                Ok(_) | Err(_) => false,
            };
            included.push(is_included.then_some(header));
        }
        Ok(included)
    }

    /// Fails the server over a header that no real block could have.
    async fn real_headers(
        &self,
        proof: BlockProof,
        heights: &[u32],
        old_blocks: OldBlocks,
    ) -> Result<BTreeMap<u32, block::Header>, ElectrumError> {
        let (old, new): (Vec<u32>, Vec<u32>) =
            heights.iter().partition(|height| **height <= proof.height);
        let headers = self.block_headers(&new).await?;
        let refusal = |detail| ElectrumError::protocol(self.label(), Method::BlockHeader, detail);
        if !headers.iter().all(|header| has_work(header, proof.max_target)) {
            return Err(refusal("a header does not show the work its chain asks for"));
        }
        if !is_linked(&new, &headers) {
            return Err(refusal("two consecutive headers do not chain"));
        }
        let mut real: BTreeMap<u32, block::Header> = new.into_iter().zip(headers).collect();

        let params: Vec<(u32, u32)> = old.iter().map(|height| (*height, proof.height)).collect();
        let answers: Vec<Result<OldHeaderWire, ElectrumError>> =
            self.socket.call_each(Method::BlockHeader, &params).await?;
        let mut unproven = Vec::new();
        for (height, answer) in old.into_iter().zip(answers) {
            let Ok(OldHeaderWire::Proven { header, branch }) = answer else {
                unproven.push(height);
                continue;
            };
            let header = self.header(Method::BlockHeader, &header)?;
            let hash = header.block_hash().to_raw_hash();
            if root_of(hash, height, &branch, true) != Ok(proof.root) {
                return Err(refusal("an old header is not of the chain this build knows"));
            }
            real.insert(height, header);
        }
        if !unproven.is_empty() {
            match old_blocks {
                OldBlocks::Proven => {
                    let detail = "it can't prove that an old block is in the chain";
                    return Err(NetError::passed_over(self.label(), detail).into());
                }
                OldBlocks::Trusted => {
                    let headers = self.block_headers(&unproven).await?;
                    real.extend(unproven.into_iter().zip(headers));
                }
            }
        }
        Ok(real)
    }

    async fn is_included(
        &self,
        proof: BlockProof,
        txid: Txid,
        height: u32,
        header: &block::Header,
        branch: &MerkleWire,
    ) -> Result<bool, ElectrumError> {
        let root = header.merkle_root.to_raw_hash();
        let leads_there =
            |can_be_tx| root_of(txid.to_raw_hash(), branch.pos, &branch.merkle, can_be_tx);
        let is_included = match leads_there(!proof.has_short_txs) {
            Err(Flaw::ReadsAsTransaction) => {
                let Some(depth) = self.tree_depth(height, header).await? else {
                    return Ok(false);
                };
                depth == branch.merkle.len() && leads_there(true) == Ok(root)
            }
            read => read == Ok(root),
        };
        if is_included {
            return Ok(true);
        }
        Err(ElectrumError::protocol(
            self.label(),
            Method::GetMerkle,
            "a merkle branch does not lead to its block",
        ))
    }

    /// How deep the block's tree is, by its coinbase. Making up one of those is as hard as a block,
    /// since its first input is all zeros. `None` when the server doesn't say.
    async fn tree_depth(
        &self,
        height: u32,
        header: &block::Header,
    ) -> Result<Option<usize>, ElectrumError> {
        let answer: Result<FirstTxWire, ElectrumError> =
            self.socket.call(Method::TxidFromPosition, &(height, 0, true)).await;
        let first = match answer {
            Ok(first) => first,
            Err(ElectrumError::Rpc { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let root = header.merkle_root.to_raw_hash();
        let is_first =
            self.txs(&[first.tx_hash]).await?.iter().flatten().any(Transaction::is_coinbase)
                && root_of(first.tx_hash.to_raw_hash(), 0, &first.merkle, true) == Ok(root);
        Ok(is_first.then_some(first.merkle.len()))
    }

    /// Leaves out what this server lists as it did before. A busy address's history is megabytes,
    /// and a pass asks twice a minute.
    pub(crate) async fn histories(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<HistoryEntry>, ElectrumError>>, ElectrumError> {
        // Before the histories, so a change in between costs one more read and is never missed.
        let statuses = self.statuses(scripts).await?;
        let known: Vec<Option<Vec<HistoryEntry>>> = {
            let read = self.read_histories.lock();
            let matching = scripts.iter().zip(&statuses).map(|(script, status)| {
                let known = read.get(script)?;
                let is_same = status.as_ref().is_ok_and(|status| *status == known.status);
                is_same.then(|| known.entries.clone())
            });
            matching.collect()
        };
        let asked: Vec<ScriptBuf> = scripts
            .iter()
            .zip(&known)
            .filter(|(_, known)| known.is_none())
            .map(|(script, _)| script.clone())
            .collect();
        let listings: Vec<Result<Listing, ElectrumError>> =
            self.socket.call_each(Method::GetHistory, &script_hashes(&asked)).await?;

        let mut listings = listings.into_iter();
        let mut histories = Vec::with_capacity(scripts.len());
        for ((script, status), known) in scripts.iter().zip(statuses).zip(known) {
            if let Some(history) = known {
                histories.push(Ok(history));
                continue;
            }
            let listing = match listings.next().expect("one answer for each one asked for") {
                Ok(listing) => listing,
                Err(error) => {
                    histories.push(Err(error));
                    continue;
                }
            };
            let own_status = listing.status();
            let entries = self.entries(listing)?;
            if status.is_ok_and(|status| status == own_status) {
                let read = ReadHistory { status: own_status, entries: entries.clone() };
                self.read_histories.lock().insert(script.clone(), read);
            }
            histories.push(Ok(entries));
        }
        Ok(histories)
    }

    /// Registers none of `scripts`, for a caller that asks only once.
    pub(crate) async fn histories_once(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<HistoryEntry>, ElectrumError>>, ElectrumError> {
        let listings: Vec<Result<Listing, ElectrumError>> =
            self.socket.call_each(Method::GetHistory, &script_hashes(scripts)).await?;
        listings
            .into_iter()
            .map(|listing| match listing {
                Ok(listing) => Ok(Ok(self.entries(listing)?)),
                Err(error) => Ok(Err(error)),
            })
            .collect()
    }

    fn entries(&self, listing: Listing) -> Result<Vec<HistoryEntry>, ElectrumError> {
        listing.into_history().ok_or_else(|| {
            let detail = "it lists a transaction twice in one history";
            NetError::passed_over(self.label(), detail).into()
        })
    }

    pub(crate) async fn unspents(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<Unspent>, ElectrumError>>, ElectrumError> {
        self.socket.call_each(Method::ListUnspent, &script_hashes(scripts)).await
    }

    pub(crate) async fn txs(
        &self,
        txids: &[Txid],
    ) -> Result<Vec<Result<Transaction, ElectrumError>>, ElectrumError> {
        let params: Vec<(Txid,)> = txids.iter().map(|txid| (*txid,)).collect();
        let hexes: Vec<Result<String, ElectrumError>> =
            self.socket.call_each(Method::GetTransaction, &params).await?;
        let mut txs = Vec::with_capacity(hexes.len());
        for (text, wanted) in hexes.into_iter().zip(txids) {
            let tx = text.and_then(|text| self.decode_tx(&text));
            if tx.as_ref().is_ok_and(|tx| tx.compute_txid() != *wanted) {
                return Err(ElectrumError::protocol(
                    self.label(),
                    Method::GetTransaction,
                    "the server answered with a different transaction",
                ));
            }
            txs.push(tx);
        }
        Ok(txs)
    }

    pub(crate) async fn broadcast(&self, tx: &Transaction) -> Result<Txid, ElectrumError> {
        let answered: String =
            match self.socket.call(Method::Broadcast, &(serialize_hex(tx),)).await {
                Ok(answered) => answered,
                Err(ElectrumError::Rpc { endpoint, message, .. }) => {
                    return Err(ElectrumError::Rejected {
                        endpoint,
                        rejection: classify_rejection(&message),
                    });
                }
                Err(other) => return Err(other),
            };
        let reported = answered.trim().parse::<Txid>().map_err(|_| {
            ElectrumError::protocol(
                self.label(),
                Method::Broadcast,
                "the answer is not a transaction id",
            )
        })?;
        if reported == tx.compute_txid() {
            return Ok(reported);
        }
        Err(ElectrumError::protocol(
            self.label(),
            Method::Broadcast,
            "the server answered with a different transaction id",
        ))
    }

    /// Servers below protocol 1.6 refuse the whole call over the mode argument.
    pub(crate) async fn estimate_fee(
        &self,
        target_blocks: u16,
        mode: EstimationMode,
    ) -> Result<Option<FeeRate>, ElectrumError> {
        let answer: Result<Box<RawValue>, ElectrumError> =
            if self.protocol() >= ProtocolVersion::V1_6 {
                self.socket.call(Method::EstimateFee, &(target_blocks, mode)).await
            } else {
                self.socket.call(Method::EstimateFee, &(target_blocks,)).await
            };
        let raw = match answer {
            // The protocol's word for no estimate is -1, but electrs sends an error.
            Err(ElectrumError::Rpc { .. }) => return Ok(None),
            answer => answer?,
        };
        read_btc_per_kvb(raw.get()).map(FeeReading::rate).ok_or_else(|| {
            ElectrumError::protocol(
                self.label(),
                Method::EstimateFee,
                "the estimate is not a number this build can read",
            )
        })
    }

    pub(crate) async fn fee_histogram(&self) -> Result<Vec<HistogramBucket>, ElectrumError> {
        self.socket.call(Method::FeeHistogram, &[(); 0]).await
    }

    pub(crate) async fn mempool_info(&self) -> Result<MempoolInfo, ElectrumError> {
        if self.protocol() >= ProtocolVersion::V1_6 {
            return self.socket.call(Method::MempoolInfo, &[(); 0]).await;
        }
        let raw: Box<RawValue> = self.socket.call(Method::RelayFee, &[(); 0]).await?;
        let relay_fee = read_btc_per_kvb(raw.get()).ok_or_else(|| {
            ElectrumError::protocol(
                self.label(),
                Method::RelayFee,
                "the relay fee is not a number this build can read",
            )
        })?;
        Ok(MempoolInfo {
            mempool_min_fee: None,
            min_relay_tx_fee: relay_fee.rate(),
            incremental_relay_fee: None,
        })
    }

    fn header(&self, method: Method, text: &str) -> Result<block::Header, ElectrumError> {
        header_from_hex(text, self.chain.is_merge_mined).ok_or_else(|| {
            ElectrumError::protocol(
                self.label(),
                method,
                "a header is not eighty bytes of hex and the chain's own framing",
            )
        })
    }

    fn decode_tx(&self, text: &str) -> Result<Transaction, ElectrumError> {
        let bytes = hex::decode(text.trim()).map_err(|_| {
            ElectrumError::protocol(
                self.label(),
                Method::GetTransaction,
                "a transaction is not hex",
            )
        })?;
        tx_from_bytes(&bytes).ok_or_else(|| {
            ElectrumError::protocol(
                self.label(),
                Method::GetTransaction,
                "a transaction does not decode",
            )
        })
    }
}

#[derive(Debug, Deserialize)]
struct MerkleWire {
    block_height: u32,
    pos: u32,
    merkle: Vec<sha256d::Hash>,
}

/// With a `cp_height`. A server that doesn't know it can also ignore it.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OldHeaderWire {
    Proven { header: String, branch: Vec<sha256d::Hash> },
    Bare(serde::de::IgnoredAny),
}

#[derive(Debug, Deserialize)]
struct FirstTxWire {
    tx_hash: Txid,
    merkle: Vec<sha256d::Hash>,
}

#[derive(Debug, Deserialize)]
struct TipWire {
    height: u32,
    hex: String,
}

fn script_hashes(scripts: &[ScriptBuf]) -> Vec<(ElectrumScriptHash,)> {
    scripts.iter().map(|script| (ElectrumScriptHash::of(script),)).collect()
}
