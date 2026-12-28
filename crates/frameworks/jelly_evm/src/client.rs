use std::sync::Arc;

use alloy::eips::BlockNumberOrTag;
use alloy::primitives::{Address, B256, Bytes, U256};
use jelly_core::TokenFacts;

use crate::abi::{self, MULTICALL3};
use crate::error::EvmError;
use crate::fee;
use crate::ledger::Counts;
use crate::method::Method;
use crate::node::{Answered, EvmNode, RpcCall};
use crate::params::EvmParams;
use crate::rpc::{
    BlockHead, CallObject, FeeHistory, KnownTx, Landing, LogEntry, LogFilter, OperatorFee, Receipt,
};
use crate::token::{TokenHolding, TokenMeta};
use crate::units;

const TARGET: &str = "jelly::evm::client";

/// Geth reports block zero until its first sync is done.
const FIRST_SYNCED_BLOCK: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BalanceRead {
    Native { owner: Address },
    Token { owner: Address, token: TokenMeta },
    Nonce { owner: Address },
}

impl BalanceRead {
    fn call(self) -> RpcCall {
        match self {
            Self::Native { owner } => {
                RpcCall::new(Method::GetBalance, &(owner, BlockNumberOrTag::Latest))
            }
            Self::Token { owner, token } => RpcCall::new(
                Method::Call,
                &(
                    CallObject::read(token.address(), abi::balance_of_calldata(owner)),
                    BlockNumberOrTag::Latest,
                ),
            ),
            Self::Nonce { owner } => {
                RpcCall::new(Method::GetTransactionCount, &(owner, BlockNumberOrTag::Latest))
            }
        }
    }

    fn decode(self, answered: &Answered, index: usize) -> Result<U256, EvmError> {
        match self {
            Self::Native { .. } => answered.decode_at(index, Method::GetBalance),
            Self::Token { .. } => {
                let word: Bytes = answered.decode_at(index, Method::Call)?;
                abi::decode_balance(word.as_ref())
            }
            Self::Nonce { .. } => answered.decode_at(index, Method::GetTransactionCount),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tip {
    pub(crate) height: u64,
    pub(crate) block_secs: u64,
}

/// A gateway can give each call of the batch to a node of its own, so a nonce may come from one
/// that is ahead of those that looked for the transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recheck {
    pub(crate) at_block: u64,
    pub(crate) nonces: Vec<(Address, u64)>,
    /// Leaves out a transaction whose receipt names its block.
    pub(crate) places: Vec<(B256, Place)>,
}

impl Recheck {
    pub(crate) fn nonce_of(&self, owner: Address) -> Option<u64> {
        self.nonces.iter().find(|(known, _)| *known == owner).map(|(_, nonce)| *nonce)
    }

    pub(crate) fn place_of(&self, txid: B256) -> Option<Place> {
        self.places.iter().find(|(known, _)| *known == txid).map(|(_, place)| *place)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    Nowhere,
    Mempool,
    Block(Landing),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Preflight {
    pub(crate) counts: Counts,
    pub(crate) native_balance_wei: u128,
    pub(crate) token: Option<TokenHolding>,
    pub(crate) operator_fee: OperatorFee,
    pub(crate) fees: Option<FeeHistory>,
}

#[derive(Debug)]
pub(crate) struct EvmClient {
    node: Arc<dyn EvmNode>,
    params: &'static EvmParams,
}

impl EvmClient {
    pub(crate) const fn new(node: Arc<dyn EvmNode>, params: &'static EvmParams) -> Self {
        Self { node, params }
    }

    pub(crate) async fn tip(&self) -> Result<Tip, EvmError> {
        let calls = [RpcCall::height(FIRST_SYNCED_BLOCK), RpcCall::block_time()];
        let answered = self.node.batch(&calls).await?;
        let returned: Bytes = answered.decode_at(1, Method::Call)?;
        Ok(Tip {
            height: height_at(&answered, 0)?,
            block_secs: abi::decode_block_time(returned.as_ref()),
        })
    }

    /// Also the answering node's height, because some nodes answer a window that ends past it with
    /// the logs they have.
    pub(crate) async fn logs(
        &self,
        filters: &[LogFilter],
        least: u64,
    ) -> Result<(Vec<LogEntry>, u64), EvmError> {
        let mut calls = vec![RpcCall::height(least)];
        calls.extend(filters.iter().map(|filter| RpcCall::new(Method::GetLogs, &(filter,))));
        let answered = self.node.batch(&calls).await?;
        let height = height_at(&answered, 0)?;
        let mut logs = Vec::new();
        for index in 1..calls.len() {
            logs.extend(answered.decode_at::<Vec<LogEntry>>(index, Method::GetLogs)?);
        }
        Ok((logs, height))
    }

    pub(crate) async fn unmined(&self, txids: &[B256], least: u64) -> Result<Vec<B256>, EvmError> {
        let mut calls = vec![RpcCall::height(least)];
        calls
            .extend(txids.iter().map(|txid| RpcCall::new(Method::GetTransactionReceipt, &(txid,))));
        let answered = self.node.batch(&calls).await?;
        let mut unmined = Vec::new();
        for (index, txid) in (1..).zip(txids) {
            let receipt: Option<Receipt> =
                answered.decode_at(index, Method::GetTransactionReceipt)?;
            if receipt.is_none_or(|receipt| receipt.landing().is_none()) {
                unmined.push(*txid);
            }
        }
        Ok(unmined)
    }

    /// `None` for both a pending and an evicted transaction.
    pub(crate) async fn receipts(&self, txids: &[B256]) -> Result<Vec<Option<Receipt>>, EvmError> {
        if txids.is_empty() {
            return Ok(Vec::new());
        }
        let calls: Vec<RpcCall> = txids
            .iter()
            .map(|txid| RpcCall::new(Method::GetTransactionReceipt, &(txid,)))
            .collect();
        let answered = self.node.batch(&calls).await?;
        txids
            .iter()
            .enumerate()
            .map(|(index, txid)| {
                let receipt: Option<Receipt> =
                    answered.decode_at(index, Method::GetTransactionReceipt)?;
                Ok(receipt.filter(|receipt| {
                    let is_asked_for = receipt.transaction_hash == *txid;
                    if !is_asked_for {
                        tracing::warn!(
                            target: TARGET,
                            endpoint = %answered.endpoint(),
                            "a receipt for a transaction nobody asked about was dropped"
                        );
                    }
                    is_asked_for
                }))
            })
            .collect()
    }

    /// What each transaction minted for its sender, and `None` for one the node doesn't have.
    pub(crate) async fn mints_wei(&self, txids: &[B256]) -> Result<Vec<Option<u128>>, EvmError> {
        let calls: Vec<RpcCall> =
            txids.iter().map(|txid| RpcCall::new(Method::GetTransactionByHash, &(txid,))).collect();
        let answered = self.node.batch(&calls).await?;
        (0..)
            .zip(txids)
            .map(|(index, txid)| {
                let known: Option<KnownTx> =
                    answered.decode_at(index, Method::GetTransactionByHash)?;
                let known = known.filter(|known| known.hash == Some(*txid));
                Ok(known.map(|known| known.mint.unwrap_or(0)))
            })
            .collect()
    }

    /// The time of each block, and `None` for one the node doesn't have.
    pub(crate) async fn block_times(&self, heights: &[u64]) -> Result<Vec<Option<u64>>, EvmError> {
        let calls: Vec<RpcCall> = heights
            .iter()
            .map(|height| {
                let block = BlockNumberOrTag::Number(*height);
                RpcCall::new(Method::GetBlockByNumber, &(block, false))
            })
            .collect();
        let answered = self.node.batch(&calls).await?;
        (0..heights.len())
            .map(|index| {
                let head: Option<BlockHead> =
                    answered.decode_at(index, Method::GetBlockByNumber)?;
                Ok(head.map(|head| head.timestamp))
            })
            .collect()
    }

    /// For a transaction in an old block, whose receipt one node can have pruned and another not.
    pub(crate) async fn old_receipt(&self, txid: B256) -> Result<Receipt, EvmError> {
        let call = RpcCall::new(Method::GetTransactionReceipt, &(txid,)).that_exists();
        let answered = self.node.call(&call).await?;
        let receipt: Receipt = answered.decode(Method::GetTransactionReceipt)?;
        if receipt.transaction_hash == txid && receipt.landing().is_some() {
            return Ok(receipt);
        }
        let detail = "it is not the mined receipt that was asked for";
        Err(EvmError::answer(answered.endpoint(), Method::GetTransactionReceipt, detail))
    }

    pub(crate) async fn recheck(
        &self,
        owners: &[Address],
        at_block: u64,
        txids: &[B256],
    ) -> Result<Recheck, EvmError> {
        let mut calls = Vec::with_capacity(owners.len() + txids.len() * 2);
        for owner in owners {
            calls.push(RpcCall::new(
                Method::GetTransactionCount,
                &(owner, BlockNumberOrTag::Number(at_block)),
            ));
        }
        for txid in txids {
            calls.push(RpcCall::new(Method::GetTransactionReceipt, &(txid,)));
            calls.push(RpcCall::new(Method::GetTransactionByHash, &(txid,)));
        }
        let answered = self.node.batch(&calls).await?;
        let mut nonces = Vec::with_capacity(owners.len());
        for (position, owner) in owners.iter().enumerate() {
            let nonce: U256 = answered.decode_at(position, Method::GetTransactionCount)?;
            nonces.push((*owner, units::to_u64("account nonce", nonce)?));
        }
        let mut places = Vec::with_capacity(txids.len());
        for (index, txid) in txids.iter().enumerate() {
            let at = owners.len() + index * 2;
            let receipt: Option<Receipt> = answered.decode_at(at, Method::GetTransactionReceipt)?;
            let known: Option<KnownTx> =
                answered.decode_at(at + 1, Method::GetTransactionByHash)?;
            let is_foreign = receipt.as_ref().is_some_and(|found| found.transaction_hash != *txid)
                || known.and_then(|found| found.hash).is_some_and(|hash| hash != *txid);
            if is_foreign {
                return Err(EvmError::answer(
                    answered.endpoint(),
                    Method::GetTransactionByHash,
                    "it names another transaction",
                ));
            }
            if receipt.is_some_and(|receipt| receipt.landing().is_some()) {
                continue;
            }
            let place = match known {
                None => Place::Nowhere,
                Some(KnownTx { block_number: None, .. }) => Place::Mempool,
                Some(KnownTx { block_number: Some(height), block_hash, .. }) => {
                    Place::Block(Landing { height, block_hash })
                }
            };
            places.push((*txid, place));
        }
        Ok(Recheck { at_block, nonces, places })
    }

    pub(crate) async fn is_mined(&self, txid: B256) -> Result<bool, EvmError> {
        let found = self.recheck(&[], 0, &[txid]).await?;
        Ok(matches!(found.place_of(txid), None | Some(Place::Block(_))))
    }

    /// Also the height the answering node reports after the reads, which no balance is newer
    /// than. Multicall3's `getBlockNumber` would be exact, but Arbitrum answers it with an L1
    /// height.
    pub(crate) async fn balances(
        &self,
        reads: &[BalanceRead],
    ) -> Result<(Vec<Option<U256>>, u64), EvmError> {
        match self.balances_by_multicall(reads).await {
            Ok(read) => return Ok(read),
            Err(error) => tracing::debug!(
                target: TARGET,
                %error,
                "the aggregate balance read failed, falling back to a json-rpc batch"
            ),
        }
        self.balances_by_batch(reads).await
    }

    /// One call for every question, so a contract that answers some of them is still one answer.
    pub(crate) async fn token_facts(
        &self,
        contract: Address,
    ) -> Result<Option<TokenFacts>, EvmError> {
        let calls = [
            abi::decimals_calldata(),
            abi::balance_of_calldata(MULTICALL3),
            abi::name_calldata(),
            abi::symbol_calldata(),
        ]
        .map(|calldata| abi::call3(contract, calldata));
        let asked = calls.len();
        let answered = self.node.call(&aggregate_call(calls.to_vec())).await?;
        let rows = self.aggregated(&answered, 0, asked)?;
        let [decimals, balance, name, symbol] = rows.as_slice() else {
            unreachable!("one row comes back for each call")
        };
        let is_token = decimals.success
            && balance.success
            && abi::decode_balance(balance.returnData.as_ref()).is_ok();
        let decimals = abi::decode_decimals(decimals.returnData.as_ref()).filter(|_| is_token);
        let label = |row: &abi::Call3Result| {
            row.success.then(|| abi::decode_label(row.returnData.as_ref())).flatten()
        };
        Ok(decimals.map(|decimals| {
            TokenFacts::new(decimals, label(name).as_deref(), label(symbol).as_deref())
        }))
    }

    /// Reads the answer to an aggregate of `asked` calls.
    fn aggregated(
        &self,
        answered: &Answered,
        index: usize,
        asked: usize,
    ) -> Result<Vec<abi::Call3Result>, EvmError> {
        let returned = self.returned(answered, index, MULTICALL3)?;
        let rows = abi::decode_aggregate3(returned.as_ref())?;
        if rows.len() != asked {
            return Err(EvmError::answer(
                answered.endpoint(),
                Method::Call,
                format!("an aggregate of {asked} answered with {}", rows.len()),
            ));
        }
        Ok(rows)
    }

    fn returned(
        &self,
        answered: &Answered,
        index: usize,
        contract: Address,
    ) -> Result<Bytes, EvmError> {
        let returned: Bytes = answered.decode_at(index, Method::Call)?;
        if returned.is_empty() {
            return Err(EvmError::NoContract { address: contract, chain: self.params.chain });
        }
        Ok(returned)
    }

    async fn balances_by_multicall(
        &self,
        reads: &[BalanceRead],
    ) -> Result<(Vec<Option<U256>>, u64), EvmError> {
        let mut calls = Vec::with_capacity(reads.len());
        let mut nonces = Vec::new();
        for read in reads {
            match *read {
                BalanceRead::Native { owner } => {
                    calls.push(abi::call3(MULTICALL3, abi::eth_balance_calldata(owner)));
                }
                BalanceRead::Token { owner, token } => {
                    calls.push(abi::call3(token.address(), abi::balance_of_calldata(owner)));
                }
                BalanceRead::Nonce { .. } => nonces.push(read.call()),
            }
        }
        let aggregated = calls.len();
        let mut batch = Vec::with_capacity(nonces.len() + 2);
        batch.push(aggregate_call(calls));
        batch.extend(nonces);
        batch.push(RpcCall::height(FIRST_SYNCED_BLOCK));
        let answered = self.node.batch(&batch).await?;
        let height = height_at(&answered, batch.len() - 1)?;
        let mut balances = self.aggregated(&answered, 0, aggregated)?.into_iter();
        let mut position = 0;
        let mut rows = Vec::with_capacity(reads.len());
        for read in reads {
            let row = match *read {
                BalanceRead::Native { .. } | BalanceRead::Token { .. } => balances
                    .next()
                    .filter(|row| row.success)
                    .and_then(|row| abi::decode_balance(row.returnData.as_ref()).ok()),
                BalanceRead::Nonce { .. } => {
                    position += 1;
                    read.decode(&answered, position).ok()
                }
            };
            rows.push(row);
        }
        Ok((rows, height))
    }

    async fn balances_by_batch(
        &self,
        reads: &[BalanceRead],
    ) -> Result<(Vec<Option<U256>>, u64), EvmError> {
        let mut calls: Vec<RpcCall> = reads
            .iter()
            .map(|read| match *read {
                BalanceRead::Token { .. } => read.call().or_unknown(),
                BalanceRead::Native { .. } | BalanceRead::Nonce { .. } => read.call(),
            })
            .collect();
        calls.push(RpcCall::height(FIRST_SYNCED_BLOCK));
        let answered = self.node.batch(&calls).await?;
        let rows = reads
            .iter()
            .enumerate()
            .map(|(index, read)| read.decode(&answered, index).ok())
            .collect();
        Ok((rows, height_at(&answered, reads.len())?))
    }

    pub(crate) async fn fee_history(&self, blocks: u64) -> Result<FeeHistory, EvmError> {
        let answered = self.node.call(&fee_history_call(blocks)).await?;
        answered.decode(Method::FeeHistory)
    }

    /// Public endpoints are paced, so the reads share one batch.
    ///
    /// An endpoint that counts fewer than `least_nonce` is behind, or that nonce was wrong.
    pub(crate) async fn preflight(
        &self,
        owner: Address,
        least_nonce: u64,
        token: Option<TokenMeta>,
        fee_history_blocks: Option<u64>,
    ) -> Result<Preflight, EvmError> {
        let native_read = BalanceRead::Native { owner };
        let mut calls = vec![RpcCall::next_nonce(owner, least_nonce), native_read.call()];
        let contract_read = self.contract_read(owner, token);
        let has_contract_read = contract_read.is_some();
        calls.extend(contract_read);
        if let Some(blocks) = fee_history_blocks {
            calls.push(fee_history_call(blocks));
        }
        let mined_read = BalanceRead::Nonce { owner };
        calls.push(mined_read.call());

        let answered = self.node.batch(&calls).await?;
        let pending: U256 = answered.decode_at(0, Method::GetTransactionCount)?;
        let native = native_read.decode(&answered, 1)?;
        let (holding, operator_fee) = self.contract_answer(&answered, 2, owner, token)?;
        let after = 2 + usize::from(has_contract_read);
        let history = fee_history_blocks
            .map(|_| answered.decode_at(after, Method::FeeHistory))
            .transpose()?;
        let mined = mined_read.decode(&answered, calls.len() - 1)?;
        Ok(Preflight {
            counts: Counts {
                pending: units::to_u64("nonce", pending)?,
                mined: units::to_u64("nonce", mined)?,
            },
            native_balance_wei: units::to_u128("native balance", native)?,
            token: holding,
            operator_fee,
            fees: history,
        })
    }

    /// On the OP Stack the token's balance shares a call with the operator fee, because Sentio
    /// refuses a batch of more than five.
    fn contract_read(&self, owner: Address, token: Option<TokenMeta>) -> Option<RpcCall> {
        if !self.params.has_l1_data_fee {
            return token.map(|token| BalanceRead::Token { owner, token }.call());
        }
        let balance =
            token.map(|token| abi::call3(token.address(), abi::balance_of_calldata(owner)));
        Some(aggregate_call(balance.into_iter().chain(abi::operator_fee_calls()).collect()))
    }

    fn contract_answer(
        &self,
        answered: &Answered,
        index: usize,
        owner: Address,
        token: Option<TokenMeta>,
    ) -> Result<(Option<TokenHolding>, OperatorFee), EvmError> {
        let holding = |token, balance| -> Result<_, EvmError> {
            Ok(Some(TokenHolding { token, balance: units::to_u128("token balance", balance)? }))
        };
        match token {
            None if self.params.has_l1_data_fee => {
                let rows = self.aggregated(answered, index, 2).unwrap_or_default();
                Ok((None, abi::decode_operator_fee(&rows)))
            }
            None => Ok((None, OperatorFee::default())),
            Some(token) if self.params.has_l1_data_fee => {
                let rows = self.aggregated(answered, index, 3)?;
                let balance = abi::decode_balance(rows[0].returnData.as_ref())?;
                Ok((holding(token, balance)?, abi::decode_operator_fee(&rows[1..])))
            }
            Some(token) => {
                let balance = BalanceRead::Token { owner, token }.decode(answered, index)?;
                Ok((holding(token, balance)?, OperatorFee::default()))
            }
        }
    }

    /// The gas of a call, and what an OP Stack chain charges to post a transaction of that size.
    pub(crate) async fn estimate(
        &self,
        object: &CallObject,
        unsigned_tx_size: Option<usize>,
    ) -> Result<(u64, u128), EvmError> {
        let estimate = RpcCall::new(Method::EstimateGas, &(object, BlockNumberOrTag::Latest));
        let (answered, data_fee_wei) = match unsigned_tx_size {
            Some(size) => {
                // The estimate goes first, so a revert is what the batch fails as.
                let answered = self.node.batch(&[estimate, l1_fee_call(size)]).await?;
                let data_fee_wei = self.l1_fee_of(&answered, 1)?;
                (answered, data_fee_wei)
            }
            None => (self.node.call(&estimate).await?, 0),
        };
        let gas = units::to_u64("gas estimate", answered.decode(Method::EstimateGas)?)?;
        Ok((gas, data_fee_wei))
    }

    pub(crate) async fn l1_fee_upper_bound(
        &self,
        unsigned_tx_size: usize,
    ) -> Result<u128, EvmError> {
        self.l1_fee_of(&self.node.call(&l1_fee_call(unsigned_tx_size)).await?, 0)
    }

    fn l1_fee_of(&self, answered: &Answered, index: usize) -> Result<u128, EvmError> {
        let returned = self.returned(answered, index, abi::GAS_PRICE_ORACLE)?;
        units::to_u128("L1 data fee", abi::decode_l1_fee(returned.as_ref())?)
    }

    pub(crate) async fn send_raw(&self, raw: &[u8]) -> Result<B256, EvmError> {
        let call = RpcCall::new(Method::SendRawTransaction, &(Bytes::copy_from_slice(raw),));
        self.node.broadcast(&call).await?.decode(Method::SendRawTransaction)
    }
}

fn aggregate_call(calls: Vec<abi::Call3>) -> RpcCall {
    let read = CallObject::read(MULTICALL3, abi::aggregate3_calldata(calls));
    RpcCall::new(Method::Call, &(read, BlockNumberOrTag::Latest))
}

fn l1_fee_call(unsigned_tx_size: usize) -> RpcCall {
    let calldata = abi::l1_fee_upper_bound_calldata(unsigned_tx_size);
    let read = CallObject::read(abi::GAS_PRICE_ORACLE, calldata);
    RpcCall::new(Method::Call, &(read, BlockNumberOrTag::Latest))
}

fn fee_history_call(blocks: u64) -> RpcCall {
    RpcCall::new(
        Method::FeeHistory,
        &(U256::from(blocks.max(1)), BlockNumberOrTag::Latest, fee::REWARD_PERCENTILES),
    )
}

fn height_at(answered: &Answered, index: usize) -> Result<u64, EvmError> {
    units::to_u64("block height", answered.decode_at(index, Method::BlockNumber)?)
}
