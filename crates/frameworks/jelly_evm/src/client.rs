use std::sync::Arc;

use alloy::eips::BlockNumberOrTag;
use alloy::primitives::{Address, B256, Bytes, U256};
use alloy::sol_types::SolCall;
use jelly_core::{EndpointLabel, FailureKind, TokenFacts};
use jelly_net::NetError;

use crate::abi::IGasPriceOracle::getL1FeeUpperBoundCall;
use crate::abi::{self, Call3, Call3Result, GAS_PRICE_ORACLE, IERC20, IMulticall3, MULTICALL3};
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
    fn call(self, block: BlockNumberOrTag) -> RpcCall {
        match self {
            Self::Native { owner } => RpcCall::new(Method::GetBalance, &(owner, block)),
            Self::Token { owner, token } => {
                RpcCall::contract(token.address(), &IERC20::balanceOfCall { owner }, block)
            }
            Self::Nonce { owner } => RpcCall::new(Method::GetTransactionCount, &(owner, block)),
        }
    }

    fn decode(self, answered: &Answered, index: usize) -> Result<U256, EvmError> {
        match self {
            Self::Native { .. } => answered.decode_at(index, Method::GetBalance),
            Self::Token { .. } => {
                let word: Bytes = answered.decode_at(index, Method::Call)?;
                abi::decode::<IERC20::balanceOfCall>(word.as_ref())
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
pub(crate) struct Found {
    pub(crate) at_block: u64,
    pub(crate) nonces: Vec<(Address, u64)>,
    /// One for each transaction asked about.
    pub(crate) places: Vec<Place>,
}

impl Found {
    pub(crate) fn nonce_of(&self, owner: Address) -> Option<u64> {
        self.nonces.iter().find(|(known, _)| *known == owner).map(|(_, nonce)| *nonce)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    /// No node said.
    Unknown,
    Nowhere,
    Mempool,
    /// Without a receipt, which nodes forget sooner.
    Block(Landing),
    Mined(Box<Receipt>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Preflight {
    pub(crate) counts: Counts,
    pub(crate) native_balance_wei: u128,
    pub(crate) token: Option<TokenHolding>,
    /// The contract of a token the user added answers other decimals than it was added with.
    pub(crate) is_rescaled: bool,
    pub(crate) operator_fee: OperatorFee,
    pub(crate) fees: Option<FeeHistory>,
}

struct ContractAnswer {
    holding: Option<TokenHolding>,
    is_rescaled: bool,
    operator_fee: OperatorFee,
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

    /// From a node that has the block `least`. `None` for both a pending and an evicted transaction.
    pub(crate) async fn receipts(
        &self,
        txids: &[B256],
        least: u64,
    ) -> Result<Vec<Option<Receipt>>, EvmError> {
        if txids.is_empty() {
            return Ok(Vec::new());
        }
        let mut calls = vec![RpcCall::height(least)];
        calls
            .extend(txids.iter().map(|txid| RpcCall::new(Method::GetTransactionReceipt, &(txid,))));
        let answered = self.node.batch(&calls).await?;
        (1..)
            .zip(txids)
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

    /// The code at each address as of the block `at`, or of the newest one, and who said so.
    /// Another endpoint than `but` where there is one that may be asked.
    pub(crate) async fn codes(
        &self,
        owners: &[Address],
        at: Option<u64>,
        but: Option<&EndpointLabel>,
    ) -> Result<(Vec<Bytes>, EndpointLabel), EvmError> {
        let mut calls = vec![RpcCall::height(at.unwrap_or_default()).but(but)];
        calls.extend(
            owners.iter().map(|owner| RpcCall::new(Method::GetCode, &(owner, block_of(at)))),
        );
        let answered = self.node.batch(&calls).await?;
        let codes = (1..=owners.len())
            .map(|index| answered.decode_at(index, Method::GetCode))
            .collect::<Result<_, _>>()?;
        Ok((codes, answered.endpoint().clone()))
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

    /// Reads the nonces as of the block `at`.
    pub(crate) async fn find(
        &self,
        owners: &[Address],
        at_block: u64,
        txids: &[B256],
    ) -> Result<Found, EvmError> {
        let mut calls: Vec<RpcCall> = owners
            .iter()
            .map(|owner| BalanceRead::Nonce { owner: *owner }.call(block_of(Some(at_block))))
            .collect();
        for txid in txids {
            calls.push(RpcCall::new(Method::GetTransactionReceipt, &(txid,)));
            calls.push(RpcCall::new(Method::GetTransactionByHash, &(txid,)));
        }
        let answered = self.node.batch(&calls).await?;
        let mut nonces = Vec::with_capacity(owners.len());
        for (index, owner) in owners.iter().enumerate() {
            let nonce = BalanceRead::Nonce { owner: *owner }.decode(&answered, index)?;
            nonces.push((*owner, units::to_u64("account nonce", nonce)?));
        }
        let mut places = Vec::with_capacity(txids.len());
        for (index, txid) in (owners.len()..).step_by(2).zip(txids) {
            let receipt: Option<Receipt> =
                answered.decode_at(index, Method::GetTransactionReceipt)?;
            let known: Option<KnownTx> =
                answered.decode_at(index + 1, Method::GetTransactionByHash)?;
            let is_foreign = receipt.as_ref().is_some_and(|found| found.transaction_hash != *txid)
                || known.and_then(|found| found.hash).is_some_and(|hash| hash != *txid);
            if is_foreign {
                return Err(EvmError::answer(
                    answered.endpoint(),
                    Method::GetTransactionByHash,
                    "it names another transaction",
                ));
            }
            let mined = receipt.filter(|receipt| receipt.landing().is_some());
            places.push(match (mined, known) {
                (Some(receipt), _) => Place::Mined(Box::new(receipt)),
                (None, None) => Place::Nowhere,
                (None, Some(KnownTx { block_number: None, .. })) => Place::Mempool,
                (None, Some(KnownTx { block_number: Some(height), block_hash, .. })) => {
                    Place::Block(Landing { height, block_hash })
                }
            });
        }
        Ok(Found { at_block, nonces, places })
    }

    pub(crate) async fn is_mined(&self, txid: B256) -> Result<bool, EvmError> {
        let found = self.find(&[], 0, &[txid]).await?;
        Ok(matches!(found.places.as_slice(), [Place::Block(_) | Place::Mined(_)]))
    }

    /// At the block `at`, or at the newest one of the node that answers.
    ///
    /// Also the height no balance is newer than. For the newest block, the node reports it after
    /// the reads. Multicall3's `getBlockNumber` would be exact, but Arbitrum answers it with an L1
    /// height.
    pub(crate) async fn balances(
        &self,
        reads: &[BalanceRead],
        at: Option<u64>,
    ) -> Result<(Vec<Option<U256>>, u64), EvmError> {
        match self.balances_by_multicall(reads, at).await {
            Err(error) if has_refused_the_aggregate(&error) => tracing::debug!(
                target: TARGET,
                %error,
                "the aggregate balance read failed, falling back to a json-rpc batch"
            ),
            read => return read,
        }
        self.balances_by_batch(reads, at).await
    }

    /// One call for every question, so a contract that answers some of them is still one answer.
    pub(crate) async fn token_facts(
        &self,
        contract: Address,
    ) -> Result<Option<TokenFacts>, EvmError> {
        let calls = vec![
            abi::call3(contract, &IERC20::decimalsCall {}),
            abi::call3(contract, &IERC20::balanceOfCall { owner: MULTICALL3 }),
            abi::call3(contract, &IERC20::nameCall {}),
            abi::call3(contract, &IERC20::symbolCall {}),
        ];
        let asked = calls.len();
        let answered = self.node.call(&aggregate_call(calls, BlockNumberOrTag::Latest)).await?;
        let rows = self.aggregated(&answered, 0, asked)?;
        let [decimals, balance, name, symbol] = rows.as_slice() else {
            unreachable!("one row comes back for each call")
        };
        let is_token = decimals.success
            && balance.success
            && abi::decode::<IERC20::balanceOfCall>(balance.returnData.as_ref()).is_ok();
        let decimals = abi::decode_decimals(decimals.returnData.as_ref()).filter(|_| is_token);
        let label = |row: &Call3Result| {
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
    ) -> Result<Vec<Call3Result>, EvmError> {
        let rows = self.returned::<IMulticall3::aggregate3Call>(answered, index, MULTICALL3)?;
        if rows.len() != asked {
            return Err(EvmError::answer(
                answered.endpoint(),
                Method::Call,
                format!("an aggregate of {asked} answered with {}", rows.len()),
            ));
        }
        Ok(rows)
    }

    fn returned<C: SolCall>(
        &self,
        answered: &Answered,
        index: usize,
        contract: Address,
    ) -> Result<C::Return, EvmError> {
        let returned: Bytes = answered.decode_at(index, Method::Call)?;
        if returned.is_empty() {
            return Err(EvmError::NoContract { address: contract, chain: self.params.chain });
        }
        abi::decode::<C>(returned.as_ref())
    }

    async fn balances_by_multicall(
        &self,
        reads: &[BalanceRead],
        at: Option<u64>,
    ) -> Result<(Vec<Option<U256>>, u64), EvmError> {
        let mut calls = Vec::with_capacity(reads.len());
        let mut nonces = Vec::new();
        for read in reads {
            match *read {
                BalanceRead::Native { owner } => {
                    calls.push(abi::call3(
                        MULTICALL3,
                        &IMulticall3::getEthBalanceCall { addr: owner },
                    ));
                }
                BalanceRead::Token { owner, token } => {
                    calls.push(abi::call3(token.address(), &IERC20::balanceOfCall { owner }));
                }
                BalanceRead::Nonce { .. } => nonces.push(read.call(block_of(at))),
            }
        }
        let aggregated = calls.len();
        let mut batch = vec![aggregate_call(calls, block_of(at))];
        batch.extend(nonces);
        let (answered, height) = self.read_at(batch, at).await?;
        let mut balances = self.aggregated(&answered, 0, aggregated)?.into_iter();
        let mut position = 0;
        let mut rows = Vec::with_capacity(reads.len());
        for read in reads {
            let row = match *read {
                BalanceRead::Native { .. } | BalanceRead::Token { .. } => {
                    balances.next().filter(|row| row.success).and_then(|row| {
                        abi::decode::<IERC20::balanceOfCall>(row.returnData.as_ref()).ok()
                    })
                }
                BalanceRead::Nonce { .. } => {
                    position += 1;
                    read.decode(&answered, position).ok()
                }
            };
            if row.is_none() && matches!(read, BalanceRead::Native { .. }) {
                let detail = "the aggregate ran out before a coin balance";
                return Err(EvmError::answer(answered.endpoint(), Method::Call, detail));
            }
            rows.push(row);
        }
        Ok((rows, height))
    }

    async fn balances_by_batch(
        &self,
        reads: &[BalanceRead],
        at: Option<u64>,
    ) -> Result<(Vec<Option<U256>>, u64), EvmError> {
        let calls = reads
            .iter()
            .map(|read| match *read {
                BalanceRead::Token { .. } => read.call(block_of(at)).or_unknown(),
                BalanceRead::Native { .. } | BalanceRead::Nonce { .. } => read.call(block_of(at)),
            })
            .collect();
        let (answered, height) = self.read_at(calls, at).await?;
        let rows = reads
            .iter()
            .enumerate()
            .map(|(index, read)| read.decode(&answered, index).ok())
            .collect();
        Ok((rows, height))
    }

    /// The height goes last. After reads of the newest block it bounds them, and beside reads of a
    /// block by number it is only there to pass over a node that is behind.
    async fn read_at(
        &self,
        mut calls: Vec<RpcCall>,
        at: Option<u64>,
    ) -> Result<(Answered, u64), EvmError> {
        let last = calls.len();
        calls.push(RpcCall::height(at.unwrap_or(FIRST_SYNCED_BLOCK)));
        let answered = self.node.batch(&calls).await?;
        let height = height_at(&answered, last)?;
        Ok((answered, at.unwrap_or(height)))
    }

    pub(crate) async fn fee_history(&self, blocks: u64) -> Result<FeeHistory, EvmError> {
        let answered = self.node.call(&fee_history_call(blocks)).await?;
        answered.decode(Method::FeeHistory)
    }

    /// Only for a figure that can do without it.
    pub(crate) async fn base_fee(&self) -> Option<u128> {
        let history = self.fee_history(self.params.fee_history_blocks).await;
        history
            .and_then(|history| history.predicted_base_fee())
            .inspect_err(|error| tracing::debug!(target: TARGET, %error, "no base fee was read"))
            .ok()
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
        let mut calls = vec![
            RpcCall::next_nonce(owner, least_nonce),
            native_read.call(BlockNumberOrTag::Latest),
        ];
        let contract_read = self.contract_read(owner, token);
        let has_contract_read = contract_read.is_some();
        calls.extend(contract_read);
        if let Some(blocks) = fee_history_blocks {
            calls.push(fee_history_call(blocks));
        }
        let mined_read = BalanceRead::Nonce { owner };
        calls.push(mined_read.call(BlockNumberOrTag::Latest));

        let answered = self.node.batch(&calls).await?;
        let pending: U256 = answered.decode_at(0, Method::GetTransactionCount)?;
        let native = native_read.decode(&answered, 1)?;
        let ContractAnswer { holding, is_rescaled, operator_fee } =
            self.contract_answer(&answered, 2, owner, token)?;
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
            is_rescaled,
            operator_fee,
            fees: history,
        })
    }

    /// Reads that share a call do so because Sentio refuses a batch of more than five.
    fn contract_read(&self, owner: Address, token: Option<TokenMeta>) -> Option<RpcCall> {
        if !self.params.has_l1_data_fee && !token.is_some_and(TokenMeta::is_custom) {
            return token
                .map(|token| BalanceRead::Token { owner, token }.call(BlockNumberOrTag::Latest));
        }
        let mut calls = Vec::with_capacity(4);
        if let Some(token) = token {
            calls.push(abi::call3(token.address(), &IERC20::balanceOfCall { owner }));
            if token.is_custom() {
                calls.push(abi::call3(token.address(), &IERC20::decimalsCall {}));
            }
        }
        if self.params.has_l1_data_fee {
            calls.extend(abi::operator_fee_calls());
        }
        Some(aggregate_call(calls, BlockNumberOrTag::Latest))
    }

    fn contract_answer(
        &self,
        answered: &Answered,
        index: usize,
        owner: Address,
        token: Option<TokenMeta>,
    ) -> Result<ContractAnswer, EvmError> {
        let has_operator_fee = self.params.has_l1_data_fee;
        let Some(token) = token else {
            let rows =
                if has_operator_fee { self.aggregated(answered, index, 2) } else { Ok(Vec::new()) };
            let operator_fee = abi::decode_operator_fee(&rows.unwrap_or_default());
            return Ok(ContractAnswer { holding: None, is_rescaled: false, operator_fee });
        };
        let holding = |balance| -> Result<_, EvmError> {
            Ok(Some(TokenHolding { token, balance: units::to_u128("token balance", balance)? }))
        };
        if !has_operator_fee && !token.is_custom() {
            let balance = BalanceRead::Token { owner, token }.decode(answered, index)?;
            return Ok(ContractAnswer {
                holding: holding(balance)?,
                is_rescaled: false,
                operator_fee: OperatorFee::default(),
            });
        }
        let after = 1 + usize::from(token.is_custom());
        let asked = after + if has_operator_fee { 2 } else { 0 };
        let rows = self.aggregated(answered, index, asked)?;
        let balance = abi::decode::<IERC20::balanceOfCall>(rows[0].returnData.as_ref())?;
        let is_as_added = |row: &Call3Result| {
            row.success && abi::decode_decimals(row.returnData.as_ref()) == Some(token.decimals())
        };
        let is_rescaled = token.is_custom() && !is_as_added(&rows[1]);
        Ok(ContractAnswer {
            holding: holding(balance)?,
            is_rescaled,
            operator_fee: abi::decode_operator_fee(&rows[after..]),
        })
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
        let fee_wei = self.returned::<getL1FeeUpperBoundCall>(answered, index, GAS_PRICE_ORACLE)?;
        units::to_u128("L1 data fee", fee_wei)
    }

    pub(crate) async fn send_raw(&self, raw: &[u8]) -> Result<B256, EvmError> {
        let call = RpcCall::new(Method::SendRawTransaction, &(Bytes::copy_from_slice(raw),));
        self.node.broadcast(&call).await?.decode(Method::SendRawTransaction)
    }
}

fn block_of(at: Option<u64>) -> BlockNumberOrTag {
    at.map_or(BlockNumberOrTag::Latest, BlockNumberOrTag::Number)
}

/// Plain reads may get past what a host refused, but not past hosts that can't be reached.
fn has_refused_the_aggregate(error: &EvmError) -> bool {
    if let EvmError::Net(NetError::AllFailed { attempts, .. }) = error {
        return attempts.iter().any(|attempt| attempt.kind == FailureKind::Protocol);
    }
    !matches!(error, EvmError::Net(_))
}

fn aggregate_call(calls: Vec<Call3>, block: BlockNumberOrTag) -> RpcCall {
    RpcCall::contract(MULTICALL3, &IMulticall3::aggregate3Call { calls }, block)
}

fn l1_fee_call(unsigned_tx_size: usize) -> RpcCall {
    let call = getL1FeeUpperBoundCall { unsignedTxSize: U256::from(unsigned_tx_size) };
    RpcCall::contract(GAS_PRICE_ORACLE, &call, BlockNumberOrTag::Latest)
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
