use std::collections::HashMap;
use std::sync::Arc;

use jelly_core::{Amount, Clock, Deadline, Token, TokenFacts};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;

use crate::abi;
use crate::address;
use crate::cursor::Stream;
use crate::error::TronError;
use crate::fee::{EnergyReading, OriginShare};
use crate::history::{NativeRow, Page, Row as _};
use crate::node::{Answered, TronNode};
use crate::params::ChainParams;
use crate::route::Request;
use crate::rpc::{
    Account, BlockRef, ChainParameters, ConstantCall, NowBlock, Resources, SmartContract,
    TransactionInfo, TransactionRow,
};

/// Stops an indexer whose fingerprints never run out. 1000 rows is far more than one
/// account sends in a block.
const PARENT_PAGES: u32 = 5;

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

    pub(crate) async fn now_block(&self) -> Result<BlockRef, TronError> {
        let answer = self.node.call(&Request::now_block()).await?;
        let block: NowBlock = answer.decode()?;
        block.block_ref(&answer)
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

    /// `None` when the chain answered that there is nothing to read, which is not a failed read.
    async fn token_view<T>(
        &self,
        request: &Request,
        decode: fn(&str) -> Option<T>,
    ) -> Result<Option<T>, TronError> {
        match self.constant_call(request).await {
            Ok((_, call)) => Ok(call.first_word().and_then(decode)),
            Err(TronError::CallFailed { .. }) => Ok(None),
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
            return Err(TronError::CallFailed { detail });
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

    pub(crate) async fn transaction_info(&self, txid: &str) -> Result<TransactionInfo, TronError> {
        self.node.call(&Request::transaction_info_by_id(txid)).await?.decode()
    }

    /// Counts the pool too, which tells an in-flight send from a dead one.
    pub(crate) async fn holds_transaction(&self, txid: &str) -> Result<bool, TronError> {
        let row: TransactionRow =
            self.node.call(&Request::transaction_by_id(txid)).await?.decode()?;
        Ok(row.is_found())
    }

    pub(crate) async fn history<T: DeserializeOwned>(
        &self,
        stream: Stream,
        address: &str,
        fingerprint: Option<&str>,
    ) -> Result<Page<T>, TronError> {
        let request = Request::history(stream, address, fingerprint);
        self.node.call(&request).await?.decode()
    }

    /// The indexer row of the transaction an internal transfer ran in.
    ///
    /// Read from the sender's history, so it matches the row the sender's native stream lists.
    pub(crate) async fn parent(
        &self,
        txid: &str,
        timestamp_millis: i64,
        deadline: Deadline,
        clock: &dyn Clock,
    ) -> Result<Option<NativeRow>, TronError> {
        let answer = self.node.call(&Request::transaction_by_id(txid)).await?;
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
                return Ok(Some(row));
            }
            if has_ended || pages_read >= PARENT_PAGES {
                return Ok(None);
            }
            if deadline.is_expired(clock) {
                return Err(answer.unusable("parent transaction"));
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
