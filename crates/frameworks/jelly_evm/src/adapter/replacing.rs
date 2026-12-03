use alloy::primitives::Bytes;
use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainError, FeeBump, FeeQuote, FeeSelection, SendAmount, TxCancel, TxId,
    UnsignedTx,
};

use super::draft::Draft;
use super::{EvmAdapter, txid_of};
use crate::error::EvmError;
use crate::fee::Overrides;
use crate::watched;

#[derive(Debug)]
struct Replacing {
    from_address_id: i64,
    from: String,
    to: String,
    asset: AssetId,
    amount: Amount,
    nonce: u64,
    calldata: Option<Bytes>,
}

impl EvmAdapter {
    fn replacing(&self, txid: &TxId) -> Result<Replacing, EvmError> {
        let id = txid_of(txid)?;
        let not_ours = || EvmError::NotOurs { txid: txid.value().to_owned() };
        let entry = self
            .ledger
            .lock()
            .entry(id)
            .filter(|held| held.is_sent())
            .cloned()
            .ok_or_else(not_ours)?;
        if entry.landing.is_some() {
            return Err(EvmError::AlreadyConfirmed { txid: txid.value().to_owned() });
        }
        let from_address_id =
            watched::address_of(&self.watch_set(), entry.from).ok_or_else(not_ours)?;
        Ok(Replacing {
            from_address_id,
            from: entry.from.to_string(),
            to: entry.to.to_string(),
            asset: entry.asset,
            amount: entry.amount,
            nonce: entry.nonce,
            calldata: entry.calldata,
        })
    }
}

impl Replacing {
    fn price(&self, fee: &FeeSelection) -> Result<Overrides, EvmError> {
        Ok(Overrides { nonce: Some(self.nonce), ..Overrides::price_of(fee)? })
    }

    fn speed_up<'a>(&'a self, fee: &FeeSelection) -> Result<Draft<'a>, EvmError> {
        Ok(Draft {
            from_address_id: self.from_address_id,
            to: &self.to,
            asset: self.asset,
            amount: SendAmount::Exact { value: self.amount },
            overrides: Overrides { calldata: self.calldata.clone(), ..self.price(fee)? },
            is_cancel: false,
        })
    }

    /// Gas is estimated, not assumed to be 21000, because on Arbitrum even an empty
    /// transfer pays its L1 cost in gas.
    fn cancel<'a>(&'a self, native: AssetId, fee: &FeeSelection) -> Result<Draft<'a>, EvmError> {
        Ok(Draft {
            from_address_id: self.from_address_id,
            to: &self.from,
            asset: native,
            amount: SendAmount::Exact { value: Amount::ZERO },
            overrides: self.price(fee)?,
            is_cancel: true,
        })
    }
}

#[async_trait]
impl FeeBump for EvmAdapter {
    async fn quote_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        let replacing = self.replacing(txid)?;
        Ok(self.resolve(&replacing.speed_up(fee)?).await?.quote()?)
    }

    async fn build_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        let replacing = self.replacing(txid)?;
        Ok(self.prepare(&replacing.speed_up(fee)?).await?)
    }
}

#[async_trait]
impl TxCancel for EvmAdapter {
    async fn quote_cancel(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        let replacing = self.replacing(txid)?;
        Ok(self.resolve(&replacing.cancel(self.params.native(), fee)?).await?.quote()?)
    }

    async fn build_cancel(
        &self,
        txid: &TxId,
        fee: &FeeSelection,
    ) -> Result<UnsignedTx, ChainError> {
        let replacing = self.replacing(txid)?;
        Ok(self.prepare(&replacing.cancel(self.params.native(), fee)?).await?)
    }
}
