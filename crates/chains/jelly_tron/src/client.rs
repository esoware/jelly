use std::collections::HashMap;
use std::sync::Arc;

use jelly_core::{Amount, Clock, CustomToken, Deadline, EndpointLabel, Token, TokenFacts};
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
use crate::route::{Request, Wanted};
use crate::rpc::{
    Account, BlockRef, ChainParameters, ConstantCall, Head, NowBlock, Resources, SmartContract,
    TransactionInfo, TransactionRow,
};

const TARGET: &str = "jelly::tron::client";

/// Every full node still has blocks this old. java-tron's `DbLite` starts a lite node with its last
/// 65,536, a little over two days.
const KEPT_MILLIS: i64 = 86_400_000;

/// A node this far behind has stopped. A block comes every three seconds.
const STALE_HEAD_MILLIS: i64 = 120_000;

const REFERENCE_DEPTH: u64 = 19;

/// A head this far behind the local clock leaves half the default window.
const MAX_HEAD_AGE_MILLIS: i64 = 300_000;
const MAX_HEAD_LEAD_MILLIS: i64 = 300_000;

/// Stops an indexer whose fingerprints never run out. 1000 rows is far more than one
/// account sends in a block.
const PARENT_PAGES: u32 = 5;

const fn is_kept(mined_millis: i64, head: &Head) -> bool {
    mined_millis >= head.block.timestamp_millis.saturating_sub(KEPT_MILLIS)
}

#[derive(Debug)]
pub(crate) struct Lookup<T> {
    pub(crate) row: T,
    /// Whether an empty row means the transaction is in no block up to the head.
    pub(crate) is_conclusive: bool,
    pub(crate) endpoint: EndpointLabel,
}

/// The transaction an internal transfer ran in.
#[derive(Debug, Clone)]
pub(crate) enum Parent {
    /// As the sender's history lists it, which is the row the sender's native stream reads.
    Listed(NativeRow),
    /// As a full node holds it, with no block, fee, or internal transfers.
    Unlisted(NativeRow),
}

#[derive(Debug)]
pub(crate) struct Stretch<T> {
    pub(crate) rows: Vec<T>,
    /// The time of the next row, or `None` after the newest one.
    pub(crate) next_millis: Option<i64>,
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

    /// The best head there is, since a wallet with a wrong clock still has balances to show.
    pub(crate) async fn newest_head(&self, now_millis: Option<i64>) -> Result<Head, TronError> {
        let request = Request::now_block();
        self.head(&match now_millis {
            None => request,
            Some(now_millis) => request.wanting(Wanted::Head {
                oldest_millis: now_millis.saturating_sub(STALE_HEAD_MILLIS),
                newest_millis: now_millis.saturating_add(MAX_HEAD_LEAD_MILLIS),
            }),
        })
        .await
    }

    /// A head that isn't close to `now_millis` is one no send can be built on, or one that keeps a
    /// send alive for up to the day java-tron allows.
    pub(crate) async fn head_near(&self, now_millis: i64) -> Result<Head, TronError> {
        let head = self.newest_head(Some(now_millis)).await?;
        let head_millis = head.block.timestamp_millis;
        if head_millis < now_millis.saturating_sub(MAX_HEAD_AGE_MILLIS) {
            return Err(TronError::HeadTooOld);
        }
        if head_millis > now_millis.saturating_add(MAX_HEAD_LEAD_MILLIS) {
            return Err(TronError::HeadTooNew);
        }
        Ok(head)
    }

    /// Deep enough that an endpoint about a minute behind has it and no fork drops it. The head
    /// itself, if its endpoint doesn't answer with that block.
    pub(crate) async fn reference_block(&self, head: &Head) -> BlockRef {
        let Some(number) = head.block.number.checked_sub(REFERENCE_DEPTH) else {
            return head.block;
        };
        let read = self.head(&Request::block(number).at(head)).await;
        read.ok()
            .map(|read| read.block)
            .filter(|block| block.number == number)
            .unwrap_or(head.block)
    }

    async fn head(&self, request: &Request) -> Result<Head, TronError> {
        let answer = self.node.call(request).await?;
        let block: NowBlock = answer.decode()?;
        Ok(Head { block: block.block_ref(&answer)?, endpoint: answer.endpoint().clone() })
    }

    pub(crate) async fn chain_parameters(&self) -> Result<ChainParams, TronError> {
        let reported: ChainParameters =
            self.node.call(&Request::chain_parameters()).await?.decode()?;
        Ok(ChainParams::from(&reported))
    }

    pub(crate) async fn account(&self, address: &str, head: &Head) -> Result<Account, TronError> {
        self.account_and_endpoint(address, head).await.map(|(account, _)| account)
    }

    pub(crate) async fn account_and_endpoint(
        &self,
        address: &str,
        head: &Head,
    ) -> Result<(Account, EndpointLabel), TronError> {
        let answer = self.node.call(&Request::account(address).at(head)).await?;
        Ok((answer.decode()?, answer.endpoint().clone()))
    }

    /// `None` where nobody but `first` may be asked.
    pub(crate) async fn account_from_another(
        &self,
        address: &str,
        first: &EndpointLabel,
    ) -> Result<Option<Account>, TronError> {
        let answer = self.node.call(&Request::account(address).but(first)).await?;
        if answer.endpoint() == first {
            return Ok(None);
        }
        answer.decode().map(Some)
    }

    pub(crate) async fn resources(
        &self,
        address: &str,
        head: &Head,
    ) -> Result<Resources, TronError> {
        self.node.call(&Request::account_resource(address).at(head)).await?.decode()
    }

    pub(crate) async fn token_balance(
        &self,
        owner: &address::Body,
        token: Token,
        head: &Head,
    ) -> Result<Amount, TronError> {
        let request = Request::balance_of(owner, token.contract()).at(head);
        let called = self.constant_call(&request).await;
        if matches!(called, Err(TronError::WouldFail)) {
            return Err(TronError::CallFailed { detail: String::from("balanceOf reverted") });
        }
        let (answer, call) = called?;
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
        let (_, call) = self.constant_call(&request).await?;
        Ok(call.first_word().and_then(abi::decode_decimals) == Some(token.decimals()))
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
        head: &Head,
    ) -> Result<EnergyReading, TronError> {
        let request =
            Request::measure_transfer(owner, token.contract(), to, amount.base_units()).at(head);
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
            tracing::debug!(target: TARGET, detail, "a contract call failed");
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
        head: &Head,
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
            available: self.resources(origin, head).await?.energy(),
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

    /// Without `mined_millis`, asks every endpoint before finding nothing.
    pub(crate) async fn receipt(
        &self,
        txid: &str,
        mined_millis: Option<i64>,
        head: &Head,
    ) -> Result<Lookup<TransactionInfo>, TronError> {
        self.look_up(Request::transaction_info_by_id(txid), mined_millis, head).await
    }

    pub(crate) async fn receipt_from_another(
        &self,
        txid: &str,
        mined_millis: i64,
        head: &Head,
        first: &EndpointLabel,
    ) -> Result<Lookup<TransactionInfo>, TronError> {
        let request = Request::transaction_info_by_id(txid).but(first);
        self.look_up(request, Some(mined_millis), head).await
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
        let answer = self.node.call(&request.wanting(wanted).at(head)).await?;
        let is_conclusive = !is_kept || *answer.endpoint() == head.endpoint;
        let endpoint = answer.endpoint().clone();
        Ok(Lookup { row: answer.decode()?, is_conclusive, endpoint })
    }

    /// The rows from `from_millis` on, oldest first, in whole blocks.
    pub(crate) async fn history<T: DeserializeOwned + Row>(
        &self,
        stream: Stream,
        address: &str,
        from_millis: Option<i64>,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<Stretch<T>, TronError> {
        let mut page_rows = stream.page_rows();
        let mut rows: Vec<T> = Vec::new();
        let mut fingerprint: Option<String> = None;
        loop {
            let request =
                Request::history(stream, address, from_millis, page_rows, fingerprint.as_deref());
            let answer = match self.node.call(&request).await {
                Err(TronError::Net(NetError::TooLarge { .. })) if page_rows > 1 => {
                    page_rows = (page_rows / 10).max(1);
                    rows.clear();
                    fingerprint = None;
                    continue;
                }
                answer => answer?,
            };
            let page: Page<T> = answer.decode()?;
            let next = page.fingerprint().map(str::to_owned);
            let is_repeat = next.is_some() && next == fingerprint;
            // `TronGrid` gives no fingerprint on a page that ends the list, even on a full one.
            if !rows.is_empty() && (is_repeat || (next.is_none() && page.data.is_empty())) {
                return Err(answer.unusable("row after the last page"));
            }
            rows.extend(page.data);
            rows.retain(|row| row.timestamp_millis().is_none_or(|at| Some(at) >= from_millis));
            if next.is_none() || is_repeat {
                return Ok(Stretch { rows, next_millis: None });
            }
            // A page can end within a block, which the next one starts with.
            let next_millis = rows.iter().rev().find_map(Row::timestamp_millis);
            if rows.iter().find_map(Row::timestamp_millis) != next_millis {
                let whole = rows.iter().position(|row| row.timestamp_millis() == next_millis);
                rows.truncate(whole.unwrap_or_default());
                return Ok(Stretch { rows, next_millis });
            }
            // Only a fingerprint gets past a block that fills a page.
            if deadline.is_expired(clock) {
                return Err(TronError::OutOfTime);
            }
            fingerprint = next;
        }
    }

    /// The newest page, less a block it may cut.
    pub(crate) async fn newest_history<T: DeserializeOwned + Row>(
        &self,
        stream: Stream,
        address: &str,
    ) -> Result<Vec<T>, TronError> {
        let request = Request::newest_history(stream, address);
        let Page { data: mut rows, .. }: Page<T> = self.node.call(&request).await?.decode()?;
        let oldest_millis = rows.last().and_then(Row::timestamp_millis);
        rows.retain(|row| row.timestamp_millis() != oldest_millis);
        Ok(rows)
    }

    pub(crate) async fn parent(
        &self,
        txid: &str,
        timestamp_millis: i64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<Parent, TronError> {
        let request = Request::transaction_by_id(txid).wanting(Wanted::Transaction);
        let answer = self.node.call(&request).await?;
        let held: NativeRow = answer.decode()?;
        let sender = held.sender().ok_or_else(|| answer.unusable("transaction sender"))?;
        let mut fingerprint = None;
        let mut pages_read: u32 = 0;
        loop {
            let request = Request::sent_at(&sender, timestamp_millis, fingerprint.as_deref());
            let answer = self.node.call(&request).await?;
            let page: Page<NativeRow> = answer.decode()?;
            pages_read += 1;
            let next = page.fingerprint().map(str::to_owned);
            let has_ended = page.data.is_empty() || next.is_none() || next == fingerprint;
            if let Some(row) = page.data.into_iter().find(|row| row.txid() == txid) {
                return Ok(Parent::Listed(row));
            }
            if has_ended || pages_read >= PARENT_PAGES {
                return Ok(Parent::Unlisted(held));
            }
            if deadline.is_expired(clock) {
                return Err(TronError::OutOfTime);
            }
            fingerprint = next;
        }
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
