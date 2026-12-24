use std::sync::Arc;

use alloy::eips::BlockNumberOrTag;
use alloy::primitives::{Address, B256, Bytes, U256};
use jelly_core::{ChainId, TokenFacts};

use crate::abi::{self, MULTICALL3};
use crate::error::EvmError;
use crate::fee;
use crate::method::Method;
use crate::node::{Answered, EvmNode, RpcCall};
use crate::rpc::{
    BlockTag, CallObject, FeeHistory, KnownTx, Landing, LogEntry, LogFilter, Receipt,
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
            Self::Native { owner } => RpcCall::new(Method::GetBalance, &(owner, BlockTag::Latest)),
            Self::Token { owner, token } => RpcCall::new(
                Method::Call,
                &(
                    CallObject::read(token.address(), abi::balance_of_calldata(owner)),
                    BlockTag::Latest,
                ),
            ),
            Self::Nonce { owner } => {
                RpcCall::new(Method::GetTransactionCount, &(owner, BlockTag::Latest))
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

/// One node answers the whole batch, so its nonces and receipts describe the same chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recheck {
    pub(crate) at_block: u64,
    pub(crate) nonces: Vec<(Address, u64)>,
    pub(crate) sightings: Vec<Sighting>,
}

impl Recheck {
    pub(crate) fn nonce_of(&self, owner: Address) -> Option<u64> {
        self.nonces.iter().find(|(known, _)| *known == owner).map(|(_, nonce)| *nonce)
    }

    pub(crate) fn sighting(&self, txid: B256) -> Option<Sighting> {
        self.sightings.iter().find(|sighting| sighting.txid == txid).copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sighting {
    pub(crate) txid: B256,
    pub(crate) has_receipt: bool,
    pub(crate) place: Place,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Place {
    Nowhere,
    Mempool,
    Block(Landing),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Preflight {
    pub(crate) nonce: u64,
    /// Counts what the balances already reflect. Read only on request.
    pub(crate) mined_nonce: Option<u64>,
    pub(crate) native_balance_wei: u128,
    pub(crate) token: Option<TokenHolding>,
    pub(crate) fees: Option<FeeHistory>,
}

#[derive(Debug)]
pub(crate) struct EvmClient {
    node: Arc<dyn EvmNode>,
    chain: ChainId,
}

impl EvmClient {
    pub(crate) const fn new(node: Arc<dyn EvmNode>, chain: ChainId) -> Self {
        Self { node, chain }
    }

    pub(crate) async fn block_number(&self) -> Result<u64, EvmError> {
        let call = RpcCall::height(FIRST_SYNCED_BLOCK);
        height_at(&self.node.call(&call).await?, 0)
    }

    pub(crate) async fn estimate_gas(&self, object: &CallObject) -> Result<u64, EvmError> {
        let call = RpcCall::new(Method::EstimateGas, &(object, BlockTag::Latest));
        units::to_u64("gas estimate", self.node.call(&call).await?.decode(Method::EstimateGas)?)
    }

    /// Also the newest block the answering node had, because some nodes answer a window that ends
    /// past it with the logs they have. A node that hasn't reached `least` is passed over.
    pub(crate) async fn logs(
        &self,
        filter: &LogFilter,
        least: u64,
    ) -> Result<(Vec<LogEntry>, u64), EvmError> {
        let calls = [RpcCall::height(least), RpcCall::new(Method::GetLogs, &(filter,))];
        let answered = self.node.batch(&calls).await?;
        answered.check_count(Method::GetLogs, calls.len())?;
        let height = height_at(&answered, 0)?;
        Ok((answered.decode_at(1, Method::GetLogs)?, height))
    }

    /// Which of `txids` are in no block, according to a node that has reached `least`.
    pub(crate) async fn unmined(&self, txids: &[B256], least: u64) -> Result<Vec<B256>, EvmError> {
        let mut calls = vec![RpcCall::height(least)];
        calls
            .extend(txids.iter().map(|txid| RpcCall::new(Method::GetTransactionReceipt, &(txid,))));
        let answered = self.node.batch(&calls).await?;
        answered.check_count(Method::GetTransactionReceipt, calls.len())?;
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

    /// `None` for both a pending and an evicted transaction, and where the node answered with
    /// another transaction's receipt.
    pub(crate) async fn receipts(&self, txids: &[B256]) -> Result<Vec<Option<Receipt>>, EvmError> {
        if txids.is_empty() {
            return Ok(Vec::new());
        }
        let calls: Vec<RpcCall> = txids
            .iter()
            .map(|txid| RpcCall::new(Method::GetTransactionReceipt, &(txid,)))
            .collect();
        let answered = self.node.batch(&calls).await?;
        answered.check_count(Method::GetTransactionReceipt, txids.len())?;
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
        answered.check_count(Method::GetTransactionCount, calls.len())?;
        let mut nonces = Vec::with_capacity(owners.len());
        for (position, owner) in owners.iter().enumerate() {
            let nonce: U256 = answered.decode_at(position, Method::GetTransactionCount)?;
            nonces.push((*owner, units::to_u64("account nonce", nonce)?));
        }
        let mut sightings = Vec::with_capacity(txids.len());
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
            sightings.push(Sighting {
                txid: *txid,
                has_receipt: receipt.is_some_and(|receipt| receipt.landing().is_some()),
                place: match known {
                    None => Place::Nowhere,
                    Some(KnownTx { block_number: None, .. }) => Place::Mempool,
                    Some(KnownTx { block_number: Some(height), block_hash, .. }) => {
                        Place::Block(Landing { height, block_hash })
                    }
                },
            });
        }
        Ok(Recheck { at_block, nonces, sightings })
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
        let call = RpcCall::new(
            Method::Call,
            &(
                CallObject::read(MULTICALL3, abi::aggregate3_calldata(calls.to_vec())),
                BlockTag::Latest,
            ),
        );
        let rows = self.aggregated(&self.node.call(&call).await?, calls.len())?;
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

    /// Reads the answer to an aggregate of `asked` calls that its batch asked first.
    fn aggregated(
        &self,
        answered: &Answered,
        asked: usize,
    ) -> Result<Vec<abi::Call3Result>, EvmError> {
        let returned: Bytes = answered.decode(Method::Call)?;
        if returned.is_empty() {
            return Err(EvmError::NoContract { address: MULTICALL3, chain: self.chain });
        }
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
        batch.push(RpcCall::new(
            Method::Call,
            &(CallObject::read(MULTICALL3, abi::aggregate3_calldata(calls)), BlockTag::Latest),
        ));
        batch.extend(nonces);
        batch.push(RpcCall::height(FIRST_SYNCED_BLOCK));
        let answered = self.node.batch(&batch).await?;
        answered.check_count(Method::Call, batch.len())?;
        let height = height_at(&answered, batch.len() - 1)?;
        let mut balances = self.aggregated(&answered, aggregated)?.into_iter();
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
        answered.check_count(Method::GetBalance, calls.len())?;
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
    pub(crate) async fn preflight(
        &self,
        owner: Address,
        token: Option<TokenMeta>,
        fee_history_blocks: Option<u64>,
        should_count_mined: bool,
    ) -> Result<Preflight, EvmError> {
        let native_read = BalanceRead::Native { owner };
        let token_read = token.map(|token| (token, BalanceRead::Token { owner, token }));
        let mut calls = vec![
            RpcCall::new(Method::GetTransactionCount, &(owner, BlockTag::Pending)),
            native_read.call(),
        ];
        if let Some((_, read)) = token_read {
            calls.push(read.call());
        }
        if let Some(blocks) = fee_history_blocks {
            calls.push(fee_history_call(blocks));
        }
        let mined_read = BalanceRead::Nonce { owner };
        if should_count_mined {
            calls.push(mined_read.call());
        }

        let answered = self.node.batch(&calls).await?;
        answered.check_count(Method::GetTransactionCount, calls.len())?;
        let nonce: U256 = answered.decode_at(0, Method::GetTransactionCount)?;
        let native = native_read.decode(&answered, 1)?;
        let mut next = 2;
        let holding = match token_read {
            Some((token, read)) => {
                let balance = read.decode(&answered, next)?;
                next += 1;
                Some(TokenHolding { token, balance: units::to_u128("token balance", balance)? })
            }
            None => None,
        };
        let history =
            fee_history_blocks.map(|_| answered.decode_at(next, Method::FeeHistory)).transpose()?;
        let mined_nonce = should_count_mined
            .then(|| units::to_u64("nonce", mined_read.decode(&answered, calls.len() - 1)?))
            .transpose()?;
        Ok(Preflight {
            nonce: units::to_u64("nonce", nonce)?,
            mined_nonce,
            native_balance_wei: units::to_u128("native balance", native)?,
            token: holding,
            fees: history,
        })
    }

    pub(crate) async fn l1_fee_upper_bound(
        &self,
        unsigned_tx_size: usize,
    ) -> Result<u128, EvmError> {
        let calldata = abi::l1_fee_upper_bound_calldata(unsigned_tx_size);
        let call = RpcCall::new(
            Method::Call,
            &(CallObject::read(abi::GAS_PRICE_ORACLE, calldata), BlockTag::Latest),
        );
        let returned: Bytes = self.node.call(&call).await?.decode(Method::Call)?;
        if returned.is_empty() {
            return Err(EvmError::NoContract { address: abi::GAS_PRICE_ORACLE, chain: self.chain });
        }
        units::to_u128("L1 data fee", abi::decode_l1_fee(returned.as_ref())?)
    }

    pub(crate) async fn send_raw(&self, raw: &[u8]) -> Result<B256, EvmError> {
        let call = RpcCall::new(Method::SendRawTransaction, &(Bytes::copy_from_slice(raw),));
        self.node.broadcast(&call).await?.decode(Method::SendRawTransaction)
    }
}

fn fee_history_call(blocks: u64) -> RpcCall {
    RpcCall::new(
        Method::FeeHistory,
        &(U256::from(blocks.max(1)), BlockTag::Latest, fee::REWARD_PERCENTILES),
    )
}

fn height_at(answered: &Answered, index: usize) -> Result<u64, EvmError> {
    units::to_u64("block height", answered.decode_at(index, Method::BlockNumber)?)
}
