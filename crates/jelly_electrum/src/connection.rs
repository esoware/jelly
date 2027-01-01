use std::collections::HashMap;
use std::time::Duration;

use bitcoin::consensus::encode::serialize_hex;
use bitcoin::{Transaction, Txid, block};
use jelly_core::{EndpointLabel, FeeRate};
use jelly_net::{NetError, WsSockets};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{Interval, MissedTickBehavior, interval};

use crate::chain::ElectrumChain;
use crate::error::ElectrumError;
use crate::fee::{EstimationMode, FeeReading, HistogramBucket, MempoolInfo, read_btc_per_kvb};
use crate::header::{Tip, header_from_hex, is_linked};
use crate::history::{HistoryEntry, ListedTx, history_of, status_of};
use crate::method::Method;
use crate::reject::classify_rejection;
use crate::rpc_socket::RpcSocket;
use crate::script_hash::ElectrumScriptHash;
use crate::tx::tx_from_bytes;
use crate::unspent::Unspent;
use crate::version::{ProtocolVersion, ServerVersion};

const TARGET: &str = "jelly::electrum::connection";

/// Each wake is a whole sync, so a server that pushes without end can't set the pace.
const WATCH_FLOOR: Duration = Duration::from_secs(2);

pub(crate) struct Connection {
    socket: RpcSocket,
    version: ServerVersion,
    chain: ElectrumChain,
    registration: AsyncMutex<Option<Registration>>,
    histories: AsyncMutex<HashMap<ElectrumScriptHash, ReadHistory>>,
}

struct ReadHistory {
    /// Servers disagree on the order it covers, so it means nothing on another connection.
    status: Option<String>,
    entries: Vec<HistoryEntry>,
}

struct Registration {
    hashes: Vec<ElectrumScriptHash>,
    seen: u64,
    wakes: Interval,
}

impl Connection {
    /// The protocol requires `server.version` as the first call and allows it once.
    pub(crate) async fn open(
        sockets: &dyn WsSockets,
        chain: ElectrumChain,
    ) -> Result<Self, ElectrumError> {
        let socket = RpcSocket::open(sockets.open().await?, sockets.label().clone());
        let version = ServerVersion::negotiate(&socket).await?;
        let histories = AsyncMutex::default();
        Ok(Self { socket, version, chain, registration: AsyncMutex::new(None), histories })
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

    pub(crate) fn send_one_batch_at_a_time(&self) {
        self.socket.send_one_batch_at_a_time();
    }

    pub(crate) async fn ping(&self) -> Result<(), ElectrumError> {
        self.socket.call(Method::Ping, &[(); 0]).await
    }

    /// The protocol has no plain tip read, so this also subscribes the socket to header
    /// pushes.
    pub(crate) async fn tip(&self) -> Result<Tip, ElectrumError> {
        let wire: TipWire = self.socket.call(Method::HeadersSubscribe, &[(); 0]).await?;
        let header = self.header(Method::HeadersSubscribe, &wire.hex)?;
        Ok(Tip { height: wire.height, unix_seconds: header.time })
    }

    /// Waits without the lock so concurrent callers all wake on the next push.
    pub(crate) async fn watch(&self, hashes: &[ElectrumScriptHash]) -> Result<(), ElectrumError> {
        let seen = {
            let mut registration = self.registration.lock().await;
            let Some(registered) = registration.as_mut() else {
                self.tip().await?;
                self.register_scripts(hashes).await?;
                let seen = *self.socket.notices().borrow();
                let mut wakes = interval(WATCH_FLOOR);
                wakes.set_missed_tick_behavior(MissedTickBehavior::Delay);
                *registration = Some(Registration { hashes: hashes.to_vec(), seen, wakes });
                return Ok(());
            };
            if registered.hashes != hashes {
                self.register_scripts(hashes).await?;
                registered.hashes = hashes.to_vec();
            }
            registered.seen
        };
        let mut notices = self.socket.notices();
        if notices.wait_for(|count| *count != seen).await.is_err() {
            return Err(ElectrumError::closed(self.label()));
        }
        if let Some(registered) = self.registration.lock().await.as_mut() {
            registered.wakes.tick().await;
            registered.seen = *notices.borrow();
        }
        if self.is_live() { Ok(()) } else { Err(ElectrumError::closed(self.label())) }
    }

    /// A refusal is fine, since the header subscription still wakes the watch every block.
    async fn register_scripts(&self, hashes: &[ElectrumScriptHash]) -> Result<(), ElectrumError> {
        match self.statuses(hashes).await {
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
        hashes: &[ElectrumScriptHash],
    ) -> Result<Vec<Result<Option<String>, ElectrumError>>, ElectrumError> {
        self.socket.call_each(Method::ScripthashSubscribe, hashes).await
    }

    /// The headers are the proof. `server.features` names a genesis too, but that is only a claim.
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
        let answers = self.socket.call_each(Method::BlockHeader, heights).await?;
        let hexes: Vec<String> = answers.into_iter().collect::<Result<_, _>>()?;
        let headers = hexes
            .iter()
            .map(|text| self.header(Method::BlockHeader, text))
            .collect::<Result<Vec<_>, _>>()?;
        if !is_linked(heights, &headers) {
            return Err(ElectrumError::protocol(
                self.label(),
                Method::BlockHeader,
                "two consecutive headers do not chain",
            ));
        }
        Ok(headers)
    }

    /// Asks only for what changed. A busy address's history is megabytes, and a pass asks twice a
    /// minute.
    pub(crate) async fn histories(
        &self,
        hashes: &[ElectrumScriptHash],
    ) -> Result<Vec<Result<Vec<HistoryEntry>, ElectrumError>>, ElectrumError> {
        let mut known = self.histories.lock().await;
        // Asking also subscribes an address before its history is read. Only a watch that registers
        // afresh has the caller read again, so nothing else covers an address added later.
        let can_skip_statuses = known.is_empty()
            && self
                .registration
                .lock()
                .await
                .as_ref()
                .is_none_or(|registered| registered.hashes == hashes);
        if !can_skip_statuses {
            for (hash, status) in hashes.iter().zip(self.statuses(hashes).await?) {
                if known.get(hash).is_some_and(|read| !status.is_ok_and(|now| now == read.status)) {
                    known.remove(hash);
                }
            }
        }
        let changed: Vec<ElectrumScriptHash> =
            hashes.iter().filter(|hash| !known.contains_key(*hash)).copied().collect();
        let answers: Vec<Result<Vec<ListedTx>, ElectrumError>> =
            self.socket.call_each(Method::GetHistory, &changed).await?;
        let mut answers = answers.into_iter();
        let histories = hashes.iter().map(|hash| {
            if let Some(read) = known.get(hash) {
                return Ok(read.entries.clone());
            }
            let listed = answers.next().expect("one answer for each changed script")?;
            let entries = history_of(&listed);
            let read = ReadHistory { status: status_of(&listed), entries: entries.clone() };
            known.insert(*hash, read);
            Ok(entries)
        });
        Ok(histories.collect())
    }

    pub(crate) async fn unspents(
        &self,
        hashes: &[ElectrumScriptHash],
    ) -> Result<Vec<Result<Vec<Unspent>, ElectrumError>>, ElectrumError> {
        self.socket.call_each(Method::ListUnspent, hashes).await
    }

    pub(crate) async fn txs(
        &self,
        txids: &[Txid],
    ) -> Result<Vec<Result<Transaction, ElectrumError>>, ElectrumError> {
        let hexes: Vec<Result<String, ElectrumError>> =
            self.socket.call_each(Method::GetTransaction, txids).await?;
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
        // The protocol's word for no estimate is -1, but electrs sends an error.
        if matches!(answer, Err(ElectrumError::Rpc { .. })) {
            return Ok(None);
        }
        let raw = answer?;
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
struct TipWire {
    height: u32,
    hex: String,
}
