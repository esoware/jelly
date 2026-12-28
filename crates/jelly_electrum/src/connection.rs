use bitcoin::consensus::encode::serialize_hex;
use bitcoin::{BlockHash, ScriptBuf, Transaction, Txid, block};
use jelly_core::{EndpointLabel, FeeRate};
use jelly_net::{NetError, WsSockets};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio::sync::Mutex as AsyncMutex;

use crate::chain::ElectrumChain;
use crate::error::ElectrumError;
use crate::fee::{EstimationMode, FeeReading, HistogramBucket, MempoolInfo, read_btc_per_kvb};
use crate::header::{Tip, header_from_hex, is_linked};
use crate::history::{HistoryEntry, without_repeats};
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
        sockets: &dyn WsSockets,
        chain: ElectrumChain,
    ) -> Result<Self, ElectrumError> {
        let socket = RpcSocket::open(sockets.open().await?, sockets.label().clone());
        let version = ServerVersion::negotiate(&socket).await?;
        Ok(Self { socket, version, chain, registration: AsyncMutex::new(None) })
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

    /// The statuses go unread because the protocol's status hash isn't our history digest.
    /// A refusal is fine, since the header subscription still wakes the watch every block.
    async fn register_scripts(&self, scripts: &[ScriptBuf]) -> Result<(), ElectrumError> {
        let statuses: Result<Vec<Option<String>>, ElectrumError> =
            self.socket.call_many(Method::ScripthashSubscribe, &script_hashes(scripts)).await;
        match statuses {
            Ok(_) => Ok(()),
            Err(
                error @ (ElectrumError::Rpc { .. }
                | ElectrumError::Net(NetError::RateLimited { .. })),
            ) => {
                tracing::debug!(
                    target: TARGET,
                    %error,
                    "a script registration was refused; watching headers only"
                );
                Ok(())
            }
            Err(other) => Err(other),
        }
    }

    /// The headers are the proof, since `server.features` is only a claim. A server whose
    /// block zero contradicts its own claim looks like a proxy stitching two backends
    /// together, so it fails too.
    pub(crate) async fn prove(&self) -> Result<(), ElectrumError> {
        let heights: Vec<u32> = self.chain.proofs().map(|proof| proof.height).collect();
        let (features, headers) = tokio::join!(
            self.socket.call::<_, ServerFeatures>(Method::ServerFeatures, &[(); 0]),
            self.block_headers(&heights)
        );
        let advertised = match features {
            Ok(features) => features.genesis_hash,
            Err(error) => {
                tracing::debug!(
                    target: TARGET,
                    endpoint = %self.label(),
                    %error,
                    "the server does not answer server.features"
                );
                None
            }
        };
        let served_hashes: Vec<BlockHash> =
            headers?.iter().map(block::Header::block_hash).collect();
        if let Some(claim) = advertised
            && !claim.trim().eq_ignore_ascii_case(&served_hashes[0].to_string())
        {
            return Err(ElectrumError::protocol(
                self.label(),
                Method::ServerFeatures,
                "the advertised genesis is not the one block zero hashes to",
            ));
        }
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

    pub(crate) async fn histories(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Result<Vec<HistoryEntry>, ElectrumError>>, ElectrumError> {
        let histories: Vec<Result<Vec<HistoryEntry>, ElectrumError>> =
            self.socket.call_each(Method::GetHistory, &script_hashes(scripts)).await?;
        histories
            .into_iter()
            .map(|listed| match listed.map(without_repeats) {
                Ok(Some(history)) => Ok(Ok(history)),
                Ok(None) => {
                    let detail = "it lists a transaction twice in one history";
                    Err(NetError::passed_over(self.label(), detail).into())
                }
                Err(error) => Ok(Err(error)),
            })
            .collect()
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
struct ServerFeatures {
    /// A string, so a claim that isn't a hash contradicts block zero instead of failing
    /// the call and going unchecked.
    genesis_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TipWire {
    height: u32,
    hex: String,
}

fn script_hashes(scripts: &[ScriptBuf]) -> Vec<(ElectrumScriptHash,)> {
    scripts.iter().map(|script| (ElectrumScriptHash::of(script),)).collect()
}
