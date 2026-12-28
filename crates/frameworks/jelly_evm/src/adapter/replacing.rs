use async_trait::async_trait;
use jelly_core::{
    Amount, AssetId, ChainError, FeeBump, FeeQuote, FeeSelection, ReplacedTx, SendAmount, TxCancel,
    TxId, UnsignedTx,
};

use super::draft::Draft;
use super::{EvmAdapter, txid_of};
use crate::error::EvmError;
use crate::fee::Overrides;
use crate::ledger::Tracked;
use crate::send::Purpose;
use crate::token::TokenTable;
use crate::watched;

#[derive(Debug)]
struct Replacing {
    from_address_id: i64,
    original: Tracked,
}

impl EvmAdapter {
    fn replacing(&self, txid: &TxId) -> Result<Replacing, EvmError> {
        let id = txid_of(txid)?;
        let not_ours = || EvmError::NotOurs { txid: txid.value().to_owned() };
        let ledger = self.ledger.lock();
        let original =
            ledger.entry(id).filter(|entry| entry.is_sent()).cloned().ok_or_else(not_ours)?;
        let is_nonce_used = ledger.has_landed(original.intent().from, original.nonce());
        drop(ledger);
        if original.landing.is_some() {
            return Err(EvmError::AlreadyConfirmed { txid: txid.value().to_owned() });
        }
        if is_nonce_used {
            return Err(EvmError::NonceUsed { nonce: original.nonce() });
        }
        let from_address_id =
            watched::address_of(&self.watch_set(), original.intent().from).ok_or_else(not_ours)?;
        Ok(Replacing { from_address_id, original })
    }
}

impl Replacing {
    fn price(&self, fee: &FeeSelection) -> Result<Overrides, EvmError> {
        Ok(Overrides { nonce: Some(self.original.nonce()), ..Overrides::price_of(fee)? })
    }

    fn speed_up(self, tokens: &TokenTable, fee: &FeeSelection) -> Result<Draft, EvmError> {
        // Version 0.5.0 could send one. Rebuilt from its parts, it would pay the recipient.
        if matches!(self.original.intent().asset, AssetId::Token(_))
            && self.original.payload.calldata().is_some()
        {
            return Err(EvmError::OldTokenCall);
        }
        let price = self.price(fee)?;
        let paid = self.original.intent().amount;
        let is_send_max = self.original.intent().is_send_max;
        Ok(Draft {
            from_address_id: self.from_address_id,
            to: Ok(self.original.intent().to),
            asset: self.original.intent().asset,
            token: tokens.of_sent(self.original.intent().asset)?,
            amount: if is_send_max { SendAmount::Max } else { SendAmount::Exact { value: paid } },
            at_most: is_send_max.then_some(paid),
            overrides: Overrides { calldata: self.original.payload.calldata(), ..price },
            purpose: Purpose::SpeedUp,
            original_gas_limit: Some(self.original.payload.tx().gas_limit),
        })
    }

    /// Gas is estimated, not assumed to be 21000, because on Arbitrum even an empty
    /// transfer pays its L1 cost in gas.
    fn cancel(self, native: AssetId, fee: &FeeSelection) -> Result<Draft, EvmError> {
        Ok(Draft {
            from_address_id: self.from_address_id,
            to: Ok(self.original.intent().from),
            asset: native,
            token: None,
            amount: SendAmount::Exact { value: Amount::ZERO },
            at_most: None,
            overrides: self.price(fee)?,
            purpose: Purpose::Cancel,
            original_gas_limit: Some(self.original.payload.tx().gas_limit),
        })
    }
}

#[async_trait]
impl FeeBump for EvmAdapter {
    async fn quote_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        let draft = self.replacing(txid)?.speed_up(&self.tokens, fee)?;
        Ok(self.resolve(&draft).await?.quote()?)
    }

    async fn build_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        let draft = self.replacing(txid)?.speed_up(&self.tokens, fee)?;
        let replaces = Some(ReplacedTx { txid: txid.clone(), is_canceled: false });
        Ok(UnsignedTx { replaces, ..self.prepare(&draft).await? })
    }
}

#[async_trait]
impl TxCancel for EvmAdapter {
    async fn quote_cancel(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        let draft = self.replacing(txid)?.cancel(self.params.native(), fee)?;
        Ok(self.resolve(&draft).await?.quote()?)
    }

    async fn build_cancel(
        &self,
        txid: &TxId,
        fee: &FeeSelection,
    ) -> Result<UnsignedTx, ChainError> {
        let draft = self.replacing(txid)?.cancel(self.params.native(), fee)?;
        let replaces = Some(ReplacedTx { txid: txid.clone(), is_canceled: true });
        Ok(UnsignedTx { replaces, ..self.prepare(&draft).await? })
    }
}
