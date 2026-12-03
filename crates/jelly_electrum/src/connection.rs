use bitcoin::consensus::encode::serialize_hex;
use bitcoin::{BlockHash, ScriptBuf, Transaction, Txid, block};
use jelly_core::EndpointLabel;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::sync::Mutex as AsyncMutex;

use crate::chain::ElectrumChain;
use crate::connector::SocketSource;
use crate::error::ElectrumError;
use crate::fee::{EstimationMode, FeeReading, HistogramBucket, MempoolInfo, read_btc_per_kvb};
use crate::header::header_from_hex;
use crate::history::HistoryEntry;
use crate::method::Method;
use crate::reject::classify_rejection;
use crate::rpc_socket::RpcSocket;
use crate::script_hash::ElectrumScriptHash;
use crate::tx::{ServedTx, tx_from_bytes};
use crate::unspent::Unspent;
use crate::version::ProtocolVersion;

const TARGET: &str = "jelly::electrum::connection";

/// `ElectrumX` and Fulcrum answer a broadcast with an upgrade warning instead of the txid when the
/// client name parses as Electrum below 3.3.4.
///
/// Fulcrum parses the text after the first slash, so the name has no slash and no leading digit.
const CLIENT_NAME: &str = "jelly";
/// Blockstream's electrs closes the socket on a larger batch.
const MAX_BATCH: usize = 20;
/// `ElectrumX`'s error past its `MAX_SEND`. aiorpcx counts a whole batch against that
/// limit, so every element past the running total gets it.
const OVERSIZED_ANSWER: &str = "response too large";

pub(crate) struct Connection {
    socket: RpcSocket,
    version: ServerVersion,
    chain: ElectrumChain,
    registration: AsyncMutex<Option<Registration>>,
}

struct ServerVersion {
    software: String,
    protocol: ProtocolVersion,
}

struct Registration {
    scripts: Vec<ScriptBuf>,
    seen: u64,
}

impl Connection {
    /// The protocol requires `server.version` as the first call and allows it once.
    pub(crate) async fn open(
        sockets: &dyn SocketSource,
        chain: ElectrumChain,
    ) -> Result<Self, ElectrumError> {
        let socket = RpcSocket::open(sockets.open().await?, sockets.endpoint().clone());
        let version = negotiate(&socket).await?;
        Ok(Self { socket, version, chain, registration: AsyncMutex::new(None) })
    }

    fn endpoint(&self) -> &EndpointLabel {
        self.socket.endpoint()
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

    /// The protocol has no plain tip read, so this also subscribes the socket to header
    /// pushes. The header is decoded only to refuse a malformed one.
    pub(crate) async fn tip_height(&self) -> Result<u32, ElectrumError> {
        let wire: TipWire = self.call(Method::HeadersSubscribe, &[(); 0]).await?;
        self.header(Method::HeadersSubscribe, &wire.hex)?;
        Ok(wire.height)
    }

    /// Waits without the lock so concurrent callers all wake on the next push.
    pub(crate) async fn watch(&self, scripts: &[ScriptBuf]) -> Result<(), ElectrumError> {
        let seen = {
            let mut registration = self.registration.lock().await;
            let Some(registered) = registration.as_mut() else {
                self.tip_height().await?;
                self.register_scripts(scripts).await?;
                let seen = *self.socket.notices().borrow();
                *registration = Some(Registration { scripts: scripts.to_vec(), seen });
                return Ok(());
            };
            if registered.scripts != scripts {
                self.register_scripts(scripts).await?;
                registered.scripts = scripts.to_vec();
            }
            registered.seen
        };
        let mut notices = self.socket.notices();
        if notices.wait_for(|count| *count != seen).await.is_err() {
            return Err(ElectrumError::closed(self.endpoint()));
        }
        if let Some(registered) = self.registration.lock().await.as_mut() {
            registered.seen = *notices.borrow();
        }
        if self.is_live() { Ok(()) } else { Err(ElectrumError::closed(self.endpoint())) }
    }

    /// The statuses go unread because the protocol's status hash isn't our history digest.
    /// A refusal is fine, since the header subscription still wakes the watch every block.
    async fn register_scripts(&self, scripts: &[ScriptBuf]) -> Result<(), ElectrumError> {
        let statuses: Result<Vec<Option<String>>, ElectrumError> =
            self.call_many(Method::ScripthashSubscribe, &script_hashes(scripts)).await;
        match statuses {
            Ok(_) => Ok(()),
            Err(ElectrumError::Rpc { endpoint, code, message, .. }) => {
                tracing::debug!(
                    target: TARGET,
                    endpoint = %endpoint,
                    code,
                    message,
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
            self.call::<_, ServerFeatures>(Method::ServerFeatures, &[(); 0]),
            self.block_headers(&heights)
        );
        let advertised = match features {
            Ok(features) => features.genesis_hash,
            Err(error) => {
                tracing::debug!(
                    target: TARGET,
                    endpoint = %self.endpoint(),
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
                self.endpoint(),
                Method::ServerFeatures,
                "the advertised genesis is not the one block zero hashes to",
            ));
        }
        for (proof, found) in self.chain.proofs().zip(served_hashes) {
            if found != proof.hash {
                return Err(ElectrumError::WrongChain {
                    endpoint: self.endpoint().clone(),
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
        let hexes: Vec<String> = self.call_many(Method::BlockHeader, &params).await?;
        let headers = hexes
            .iter()
            .map(|text| self.header(Method::BlockHeader, text))
            .collect::<Result<Vec<_>, _>>()?;
        self.check_linkage(heights, &headers)?;
        Ok(headers)
    }

    pub(crate) async fn histories(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Vec<HistoryEntry>>, ElectrumError> {
        self.call_many(Method::GetHistory, &script_hashes(scripts)).await
    }

    pub(crate) async fn unspents(
        &self,
        scripts: &[ScriptBuf],
    ) -> Result<Vec<Vec<Unspent>>, ElectrumError> {
        self.call_many(Method::ListUnspent, &script_hashes(scripts)).await
    }

    pub(crate) async fn txs(&self, txids: &[Txid]) -> Result<Vec<ServedTx>, ElectrumError> {
        let params: Vec<(Txid,)> = txids.iter().map(|txid| (*txid,)).collect();
        let hexes: Vec<String> = self.call_many(Method::GetTransaction, &params).await?;
        let mut txs = Vec::with_capacity(hexes.len());
        for (text, wanted) in hexes.iter().zip(txids) {
            let served = self.decode_tx(text)?;
            if served.tx.compute_txid() != *wanted {
                return Err(ElectrumError::protocol(
                    self.endpoint(),
                    Method::GetTransaction,
                    "the server answered with a different transaction",
                ));
            }
            txs.push(served);
        }
        Ok(txs)
    }

    pub(crate) async fn broadcast(&self, tx: &Transaction) -> Result<Txid, ElectrumError> {
        let answered: String = match self.call(Method::Broadcast, &(serialize_hex(tx),)).await {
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
                self.endpoint(),
                Method::Broadcast,
                "the answer is not a transaction id",
            )
        })?;
        if reported == tx.compute_txid() {
            return Ok(reported);
        }
        Err(ElectrumError::protocol(
            self.endpoint(),
            Method::Broadcast,
            "the server answered with a different transaction id",
        ))
    }

    /// Servers below protocol 1.6 refuse the whole call over the mode argument.
    pub(crate) async fn estimate_fee(
        &self,
        target_blocks: u16,
        mode: EstimationMode,
    ) -> Result<FeeReading, ElectrumError> {
        let raw: Box<RawValue> = if self.protocol() >= ProtocolVersion::V1_6 {
            self.call(Method::EstimateFee, &(target_blocks, mode)).await?
        } else {
            self.call(Method::EstimateFee, &(target_blocks,)).await?
        };
        read_btc_per_kvb(raw.get()).ok_or_else(|| {
            ElectrumError::protocol(
                self.endpoint(),
                Method::EstimateFee,
                "the estimate is not a number this build can read",
            )
        })
    }

    pub(crate) async fn fee_histogram(&self) -> Result<Vec<HistogramBucket>, ElectrumError> {
        self.call(Method::FeeHistogram, &[(); 0]).await
    }

    pub(crate) async fn mempool_info(&self) -> Result<MempoolInfo, ElectrumError> {
        if self.protocol() < ProtocolVersion::V1_6 {
            return Err(ElectrumError::MethodUnavailable {
                endpoint: self.endpoint().clone(),
                method: Method::MempoolInfo,
                since: ProtocolVersion::V1_6,
                negotiated: self.protocol(),
            });
        }
        self.call(Method::MempoolInfo, &[(); 0]).await
    }

    fn header(&self, method: Method, text: &str) -> Result<block::Header, ElectrumError> {
        header_from_hex(text, self.chain.is_merge_mined).ok_or_else(|| {
            ElectrumError::protocol(
                self.endpoint(),
                method,
                "a header is not eighty bytes of hex and the chain's own framing",
            )
        })
    }

    fn decode_tx(&self, text: &str) -> Result<ServedTx, ElectrumError> {
        let bytes = hex::decode(text.trim()).map_err(|_| {
            ElectrumError::protocol(
                self.endpoint(),
                Method::GetTransaction,
                "a transaction is not hex",
            )
        })?;
        tx_from_bytes(&bytes).ok_or_else(|| {
            ElectrumError::protocol(
                self.endpoint(),
                Method::GetTransaction,
                "a transaction does not decode",
            )
        })
    }

    fn check_linkage(
        &self,
        heights: &[u32],
        headers: &[block::Header],
    ) -> Result<(), ElectrumError> {
        for ([lower, height], [parent, header]) in
            heights.array_windows().zip(headers.array_windows())
        {
            if lower.checked_add(1) == Some(*height) && header.prev_blockhash != parent.block_hash()
            {
                return Err(ElectrumError::protocol(
                    self.endpoint(),
                    Method::BlockHeader,
                    "two consecutive headers do not chain",
                ));
            }
        }
        Ok(())
    }

    async fn call<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: Method,
        params: &P,
    ) -> Result<T, ElectrumError> {
        let raw = self.socket.request(method, params).await?;
        decode(self.endpoint(), method, &raw)
    }

    async fn call_many<P: Serialize + Sync, T: DeserializeOwned>(
        &self,
        method: Method,
        params: &[P],
    ) -> Result<Vec<T>, ElectrumError> {
        let mut results = Vec::with_capacity(params.len());
        let mut batches: Vec<&[P]> = params.chunks(MAX_BATCH).rev().collect();
        while let Some(batch) = batches.pop() {
            match self.socket.batch(method, batch).await {
                Ok(raws) => {
                    for raw in raws {
                        results.push(decode(self.endpoint(), method, &raw)?);
                    }
                }
                Err(ElectrumError::Rpc { ref message, .. })
                    if batch.len() > 1 && message.starts_with(OVERSIZED_ANSWER) =>
                {
                    let (head, tail) = batch.split_at(batch.len().div_ceil(2));
                    batches.push(tail);
                    batches.push(head);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(results)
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

async fn negotiate(socket: &RpcSocket) -> Result<ServerVersion, ElectrumError> {
    let endpoint = socket.endpoint();
    let offered = [ProtocolVersion::MINIMUM.to_string(), ProtocolVersion::MAXIMUM.to_string()];
    let raw = socket.request(Method::ServerVersion, &(CLIENT_NAME, offered)).await?;
    let (software, reported): (String, String) = decode(endpoint, Method::ServerVersion, &raw)?;
    let Some(protocol) = ProtocolVersion::parse(&reported) else {
        return Err(ElectrumError::UnreadableVersion {
            endpoint: endpoint.clone(),
            found: reported,
        });
    };
    if protocol < ProtocolVersion::MINIMUM {
        return Err(ElectrumError::VersionTooOld {
            endpoint: endpoint.clone(),
            found: protocol,
            minimum: ProtocolVersion::MINIMUM,
        });
    }
    if protocol > ProtocolVersion::MAXIMUM {
        return Err(ElectrumError::VersionTooNew {
            endpoint: endpoint.clone(),
            found: protocol,
            maximum: ProtocolVersion::MAXIMUM,
        });
    }
    Ok(ServerVersion { software, protocol })
}

fn decode<T: DeserializeOwned>(
    endpoint: &EndpointLabel,
    method: Method,
    raw: &RawValue,
) -> Result<T, ElectrumError> {
    serde_json::from_str(raw.get()).map_err(|source| {
        // serde's message quotes the answer, so log only the position.
        tracing::debug!(
            target: TARGET,
            endpoint = %endpoint,
            method = method.as_str(),
            line = source.line(),
            column = source.column(),
            "an answer does not parse"
        );
        ElectrumError::protocol(endpoint, method, "the result is not the shape that was asked for")
    })
}

fn script_hashes(scripts: &[ScriptBuf]) -> Vec<(ElectrumScriptHash,)> {
    scripts.iter().map(|script| (ElectrumScriptHash::of(script),)).collect()
}
