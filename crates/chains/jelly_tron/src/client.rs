use std::collections::HashMap;
use std::sync::Arc;

use jelly_core::{Amount, Clock, CustomToken, EndpointLabel, Token, TokenFacts};
use jelly_net::NetError;
use parking_lot::Mutex;
use serde::de::DeserializeOwned;

use crate::abi;
use crate::address;
use crate::cursor::Stream;
use crate::error::TronError;
use crate::fee::{EnergyReading, OriginShare};
use crate::history::{NativeRow, Page, Row};
use crate::node::{Answered, TronNode};
use crate::params::ChainParams;
use crate::route::{MAX_PAGE_ROWS, Order, Request, Wanted};
use crate::rpc::{
    Account, BlockRef, ChainParameters, ConstantCall, Head, NowBlock, Resources, SmartContract,
    TransactionInfo, TransactionRow,
};

/// Every full node still has blocks this old. java-tron's `DbLite` starts a lite node with its last
/// 65,536, a little over two days.
const KEPT_MILLIS: i64 = 86_400_000;

/// So deep, a node a minute behind has the block, and no fork drops it.
const REFERENCE_DEPTH: u64 = 19;

const fn is_kept(mined_millis: i64, head: &Head) -> bool {
    mined_millis >= head.block.timestamp_millis.saturating_sub(KEPT_MILLIS)
}

#[derive(Debug)]
pub(crate) struct Lookup<T> {
    pub(crate) row: T,
    pub(crate) endpoint: EndpointLabel,
    /// Whether an empty row means the transaction is in no block up to the head.
    pub(crate) is_conclusive: bool,
}

#[derive(Debug)]
pub(crate) struct Listing<T> {
    pub(crate) rows: Vec<T>,
    pub(crate) is_last: bool,
}

#[derive(Debug)]
pub(crate) struct TronClient {
    node: Arc<dyn TronNode>,
    /// Never refreshed. A stale share moves only the quoted burn, never the fee limit or the
    /// balance check.
    contracts: Mutex<HashMap<Token, SmartContract>>,
}

impl TronClient {
    pub(crate) fn new(node: Arc<dyn TronNode>) -> Self {
        Self { node, contracts: Mutex::new(HashMap::new()) }
    }

    /// The newest one if none fits the clock, since a wallet with a wrong clock still has balances.
    pub(crate) async fn newest_head(
        &self,
        clock: &dyn Clock,
        left_out: Option<&EndpointLabel>,
    ) -> Result<Head, TronError> {
        let now_millis = clock.now_millis().ok().and_then(|now| i64::try_from(now).ok());
        let wanted =
            now_millis.map_or(Wanted::Anything, |now_millis| Wanted::HeadNear { now_millis });
        self.head(&Request::now_block().wanting(wanted).but(left_out)).await
    }

    /// The block a send names. The head stands in for one its endpoint doesn't have.
    pub(crate) async fn reference_block(&self, head: &Head) -> BlockRef {
        let number = head.block.number.saturating_sub(REFERENCE_DEPTH);
        let read = self.head(&Request::block(number)).await.map(|read| read.block);
        let is_it = |block: &BlockRef| {
            block.number == number && block.timestamp_millis <= head.block.timestamp_millis
        };
        read.ok().filter(is_it).unwrap_or(head.block)
    }

    async fn head(&self, request: &Request) -> Result<Head, TronError> {
        let answer = self.node.call(request).await?;
        let block: NowBlock = answer.decode()?;
        Ok(Head {
            block: block.block_ref(&answer)?,
            endpoint: answer.endpoint().clone(),
            left_out: request.left_out().cloned(),
        })
    }

    pub(crate) async fn chain_parameters(&self) -> Result<ChainParams, TronError> {
        let reported: ChainParameters =
            self.node.call(&Request::chain_parameters()).await?.decode()?;
        Ok(ChainParams::from(&reported))
    }

    pub(crate) async fn account(&self, address: &str) -> Result<Account, TronError> {
        self.node.call(&Request::account(address)).await?.decode()
    }

    pub(crate) async fn resources(&self, address: &str) -> Result<Resources, TronError> {
        self.node.call(&Request::account_resource(address)).await?.decode()
    }

    pub(crate) async fn token_balance(
        &self,
        owner: &address::Body,
        token: Token,
    ) -> Result<Amount, TronError> {
        let request = Request::balance_of(owner, token.contract());
        let (answer, call) = self.constant_call(&request).await?;
        let word = call.first_word().ok_or_else(|| answer.unusable("return word"))?;
        abi::decode_balance(word)
            .map(Amount::from_base_units)
            .ok_or_else(|| answer.unusable("return word"))
    }

    /// The reads are sequential because the endpoint pacer admits only a small burst.
    pub(crate) async fn token_facts(
        &self,
        contract: &address::Body,
    ) -> Result<Option<TokenFacts>, TronError> {
        // Price feeds answer `decimals` too, but only a token has balances.
        let balance_of = Request::balance_of(contract, &contract.to_string());
        if self.token_view(&balance_of, abi::decode_balance).await?.is_none() {
            return Ok(None);
        }
        let decimals = Request::token_view(contract, abi::DECIMALS_SIGNATURE);
        let Some(decimals) = self.token_view(&decimals, abi::decode_decimals).await? else {
            return Ok(None);
        };
        let name = Request::token_view(contract, abi::NAME_SIGNATURE);
        let name = self.token_view(&name, abi::decode_label).await?;
        let symbol = Request::token_view(contract, abi::SYMBOL_SIGNATURE);
        let symbol = self.token_view(&symbol, abi::decode_label).await?;
        Ok(Some(TokenFacts::new(decimals, name.as_deref(), symbol.as_deref())))
    }

    pub(crate) async fn is_scaled_as_added(&self, token: CustomToken) -> Result<bool, TronError> {
        let contract = address::Body::parse("token contract", token.contract())?;
        let request = Request::token_view(&contract, abi::DECIMALS_SIGNATURE);
        let decimals = self.token_view(&request, abi::decode_decimals).await?;
        Ok(decimals == Some(token.decimals()))
    }

    /// `None` when the chain answered that there is nothing to read, which is not a failed read.
    async fn token_view<T>(
        &self,
        request: &Request,
        decode: fn(&str) -> Option<T>,
    ) -> Result<Option<T>, TronError> {
        match self.constant_call(request).await {
            Ok((_, call)) => Ok(call.first_word().and_then(decode)),
            Err(TronError::CallFailed { .. } | TronError::WouldFail) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn measure_transfer(
        &self,
        owner: &address::Body,
        token: Token,
        to: &address::Body,
        amount: Amount,
    ) -> Result<EnergyReading, TronError> {
        let request = Request::measure_transfer(owner, token.contract(), to, amount.base_units());
        let (_, call) = self.constant_call(&request).await?;
        Ok(EnergyReading { needed: call.energy_used(), penalty: call.energy_penalty() })
    }

    async fn constant_call(
        &self,
        request: &Request,
    ) -> Result<(Answered, ConstantCall), TronError> {
        let answer = self.node.call(request).await?;
        let call: ConstantCall = answer.decode()?;
        if let Some(detail) = call.failure() {
            return Err(if call.has_run() {
                TronError::WouldFail
            } else {
                TronError::CallFailed { detail }
            });
        }
        Ok((answer, call))
    }

    pub(crate) async fn origin_share(
        &self,
        caller: &address::Body,
        token: Token,
    ) -> Result<OriginShare, TronError> {
        let contract = self.contract(token).await?;
        let percent = contract.origin_percent();
        let caller = caller.to_string();
        let Some(origin) = contract.origin().filter(|origin| *origin != caller) else {
            return Ok(OriginShare::NONE);
        };
        if percent == 0 {
            return Ok(OriginShare::NONE);
        }
        Ok(OriginShare {
            percent,
            limit: contract.origin_energy_limit(),
            available: self.resources(origin).await?.energy(),
        })
    }

    async fn contract(&self, token: Token) -> Result<SmartContract, TronError> {
        let known = self.contracts.lock().get(&token).cloned();
        if let Some(contract) = known {
            return Ok(contract);
        }
        let contract: SmartContract =
            self.node.call(&Request::contract(token.contract())).await?.decode()?;
        self.contracts.lock().insert(token, contract.clone());
        Ok(contract)
    }

    pub(crate) async fn receipt(
        &self,
        txid: &str,
        mined_millis: i64,
        head: &Head,
    ) -> Result<Lookup<TransactionInfo>, TronError> {
        self.look_up(Request::transaction_info_by_id(txid), Some(mined_millis), head).await
    }

    pub(crate) async fn receipt_everywhere(
        &self,
        txid: &str,
        mined_millis: i64,
        head: &Head,
    ) -> Result<Lookup<TransactionInfo>, TronError> {
        self.look_everywhere(Request::transaction_info_by_id(txid), mined_millis, head).await
    }

    /// Counts the pool too, which tells an in-flight send from a dead one.
    pub(crate) async fn holds_transaction(
        &self,
        txid: &str,
        mined_millis: i64,
        head: &Head,
    ) -> Result<bool, TronError> {
        let request = Request::transaction_by_id(txid);
        let held: Lookup<TransactionRow> =
            self.look_everywhere(request, mined_millis, head).await?;
        Ok(held.row.is_found() || !held.is_conclusive)
    }

    /// A gateway can send two calls to nodes far apart, so finding nothing takes every endpoint.
    /// While the archive is out of reach, the one that reported the head has the last word.
    async fn look_everywhere<T: DeserializeOwned>(
        &self,
        request: Request,
        mined_millis: i64,
        head: &Head,
    ) -> Result<Lookup<T>, TronError> {
        match self.look_up(request.clone(), None, head).await {
            Err(_) if is_kept(mined_millis, head) => {
                self.look_up(request, Some(mined_millis), head).await
            }
            other => other,
        }
    }

    /// Only the endpoint that reported the head is known to have the blocks up to it.
    async fn look_up<T: DeserializeOwned>(
        &self,
        request: Request,
        mined_millis: Option<i64>,
        head: &Head,
    ) -> Result<Lookup<T>, TronError> {
        let is_kept = mined_millis.is_some_and(|mined| is_kept(mined, head));
        let wanted = if is_kept { Wanted::Anything } else { Wanted::Transaction };
        let request = request.wanting(wanted).but(head.left_out.as_ref());
        let answer = self.node.call(&request).await?;
        let endpoint = answer.endpoint().clone();
        let is_conclusive = !is_kept || endpoint == head.endpoint;
        Ok(Lookup { row: answer.decode()?, endpoint, is_conclusive })
    }

    /// Whole blocks of rows.
    ///
    /// A page can cut its last block, so that one is left to the next page. Only a fingerprint gets
    /// past a block that fills a page.
    pub(crate) async fn history<T: DeserializeOwned + Row>(
        &self,
        stream: Stream,
        address: &str,
        order: Order,
    ) -> Result<Listing<T>, TronError> {
        let mut page_rows = MAX_PAGE_ROWS;
        let mut fingerprint: Option<String> = None;
        let mut rows: Vec<T> = Vec::new();
        loop {
            let request =
                Request::history(stream, address, order, page_rows, fingerprint.as_deref());
            let answer = match self.node.call(&request).await {
                Err(TronError::Net(NetError::TooLarge { .. })) if page_rows > 1 => {
                    page_rows = (page_rows / 10).max(1);
                    fingerprint = None;
                    rows.clear();
                    continue;
                }
                answer => answer?,
            };
            let page: Page = answer.decode()?;
            // `TronGrid` gives a fingerprint only if more rows follow.
            if fingerprint.is_some() && page.data.is_empty() {
                return Err(answer.unusable("history row"));
            }
            fingerprint = page.fingerprint().map(str::to_owned);
            let is_last = fingerprint.is_none() || page.data.is_empty();
            rows.extend(page.rows());
            if is_last {
                return Ok(Listing { rows, is_last: true });
            }
            let cut_millis = rows.last().and_then(Row::timestamp_millis);
            if rows.first().is_some_and(|row| row.timestamp_millis() != cut_millis) {
                rows.retain(|row| row.timestamp_millis() != cut_millis);
                return Ok(Listing { rows, is_last: false });
            }
        }
    }

    /// As a full node has it, without its block, fee, or internal transfers.
    pub(crate) async fn transaction(&self, txid: &str) -> Result<NativeRow, TronError> {
        let request = Request::transaction_by_id(txid).wanting(Wanted::Transaction);
        self.node.call(&request).await?.decode()
    }

    pub(crate) async fn broadcast(
        &self,
        signed: &[u8],
        json_body: String,
    ) -> Result<Answered, TronError> {
        let preferred = Request::broadcast_hex(signed);
        let fallback = Request::broadcast_json(json_body);
        self.node.broadcast(&preferred, &fallback).await
    }
}
