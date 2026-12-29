use std::collections::BTreeSet;
use std::slice::from_ref;

use async_trait::async_trait;
use bitcoin::{Script, Txid};
use jelly_core::{
    ChainError, FeeBump, FeeQuote, FeeRate, FeeSelection, HeldSend, TxCancel, TxId, UnsignedTx,
};

use crate::adapter::UtxoAdapter;
use crate::adapter::child_paying::ChildPaying;
use crate::adapter::holdings::Holdings;
use crate::adapter::market::FeeContext;
use crate::adapter::replacing::Replacing;
use crate::adapter::watched::Watched;
use crate::adapter::{quote, send};
use crate::build::BuiltTx;
use crate::cpfp::Unconfirmed;
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::{BumpMethod, UtxoParams};
use crate::preview::conflict_warning;
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;

/// `DEFAULT_ANCESTOR_LIMIT` in Bitcoin Core and Litecoin Core, less one for the child.
const MAX_PACKAGE: usize = 24;

enum Bumping {
    Replace(Replacing),
    Child(ChildPaying),
}

struct ResolvedBump {
    bumping: Bumping,
    coins: Vec<Utxo>,
    fee_context: FeeContext,
    tip_height: u32,
    floor: FeeRate,
    evicted: usize,
    unsettled: Unsettled,
}

impl ResolvedBump {
    fn build(&self, params: &UtxoParams, rate: FeeRate) -> Result<BuiltTx, UtxoError> {
        match self.bumping {
            Bumping::Replace(ref replacing) => {
                replacing.build(params, &self.fee_context, &self.coins, self.tip_height, rate)
            }
            Bumping::Child(ref child) => {
                child.build(params, &self.fee_context, &self.coins, self.tip_height, rate)
            }
        }
    }
}

impl UtxoAdapter {
    /// A transaction no pass has seen counts as unconfirmed, so this never refuses a
    /// bump that could work.
    async fn pending_original(
        &self,
        txid: &TxId,
        watched: &[Watched],
    ) -> Result<Original, UtxoError> {
        self.ensure_readable()?;
        let parsed = txid.value().parse::<Txid>().map_err(|_| UtxoError::NotATxid)?;
        if self.state.read().confirmations(&parsed) > 0 {
            return Err(UtxoError::AlreadyConfirmed { txid: parsed });
        }
        self.original(parsed, watched).await
    }

    /// By the wallet's own copy, if it sent it.
    async fn original(&self, txid: Txid, watched: &[Watched]) -> Result<Original, UtxoError> {
        if let Some(held) = self.sends.find(&self.params.txid(txid)).filter(HeldSend::is_sent) {
            return held.payment.original();
        }
        let original = self.client.original(txid).await?;
        let is_own =
            |script: &Script| watched.iter().any(|entry| entry.script.script_pubkey() == script);
        if !original.is_signed(is_own) {
            return Err(UtxoError::UnsignedOriginal { txid });
        }
        Ok(original)
    }

    async fn resolve_bump(&self, txid: &TxId, is_cancel: bool) -> Result<ResolvedBump, UtxoError> {
        let method =
            self.params.bump_method.ok_or(UtxoError::NoBumpMethod { chain: self.params.chain })?;
        let watched = self.watch_set();
        let original = self.pending_original(txid, &watched).await?;
        let ancestors = self.unconfirmed_ancestors(&original, &watched).await;
        let bumping = match method {
            BumpMethod::Replace => {
                let eviction = self.unsettled().eviction(original.txid())?;
                Bumping::Replace(Replacing::resolve(
                    &self.params,
                    &watched,
                    original,
                    eviction,
                    ancestors.unwrap_or_default(),
                    is_cancel,
                )?)
            }
            BumpMethod::ChildPaysForParent => {
                Bumping::Child(ChildPaying::resolve(&watched, &original, ancestors?)?)
            }
        };
        let fee_context = self.fee_context().await;
        let (floor, sources) = match bumping {
            Bumping::Replace(ref replacing) => {
                (replacing.min_level_rate(&self.params, &fee_context)?, replacing.sources())
            }
            Bumping::Child(ref child) => (child.min_rate(), child.sources()),
        };
        let Holdings { free: mut coins, unsettled, tip, .. } = self.holdings(sources);
        let evicted = match bumping {
            Bumping::Replace(ref replacing) => replacing.evicted().len() - 1,
            Bumping::Child(ref child) => {
                // No pass has listed the change of a send just made.
                let change = child.change();
                if !self.state.read().is_listed(&change.outpoint().txid)
                    && unsettled.spenders(&[change.outpoint()]).is_empty()
                {
                    coins.extend(self.claims.spendable(from_ref(change)));
                }
                0
            }
        };
        let tip_height = send::tip_height(&self.client, tip).await?;
        Ok(ResolvedBump { bumping, coins, fee_context, tip_height, floor, evicted, unsettled })
    }

    async fn quote_bump_at(
        &self,
        txid: &TxId,
        fee: &FeeSelection,
        is_cancel: bool,
    ) -> Result<FeeQuote, UtxoError> {
        let resolved = self.resolve_bump(txid, is_cancel).await?;
        let rate = resolved.fee_context.bump_rate_of(&self.params, fee, resolved.floor)?;
        let built = resolved.build(&self.params, rate)?;
        let levels = quote::level_fees(&self.params, &resolved.fee_context, |level_rate| {
            Ok(resolved.build(&self.params, level_rate.max(resolved.floor))?.payload.fee())
        });
        Ok(FeeQuote {
            fee: built.payload.fee(),
            custom: Some(quote::custom(rate)),
            max_amount: None,
            levels,
        })
    }

    async fn prepare_bump(
        &self,
        txid: &TxId,
        fee: &FeeSelection,
        is_cancel: bool,
    ) -> Result<UnsignedTx, UtxoError> {
        let resolved = self.resolve_bump(txid, is_cancel).await?;
        let rate = resolved.fee_context.bump_rate_of(&self.params, fee, resolved.floor)?;
        let built = resolved.build(&self.params, rate)?;
        let payload = &built.payload;
        let mut unsigned = self.unsigned(&built, &resolved.fee_context, resolved.evicted)?;
        match resolved.bumping {
            Bumping::Replace(ref replacing) => {
                let owner = payload.unsigned_txid();
                let sent = replacing.sent(&self.params);
                let spends = sent.spends();
                let rivals = &resolved.unsettled.conflicts(owner, &spends) - replacing.evicted();
                unsigned.preview.warnings.extend(rivals.into_iter().map(conflict_warning));
                // A pass that never sees the original can't settle it as replaced.
                if !resolved.unsettled.contains(&sent.txid()) {
                    let sources = replacing.sources().iter().map(|source| source.address_id);
                    let signed = sent.signed();
                    let adopted = self.sends.adopt(sources.collect(), sent, signed).await;
                    adopted.map_err(UtxoError::Cursor)?;
                }
                self.claims.take_over(owner, &payload.outpoints(), &spends);
                let spenders = resolved.unsettled.spenders(&spends);
                self.claims.evict(owner, replacing.evicted() | &spenders);
            }
            Bumping::Child(_) => {
                self.claims.claim(payload.unsigned_txid(), &payload.outpoints())?;
            }
        }
        Ok(unsigned)
    }

    /// Every input's funding paid the wallet, so the last pass knows whether each
    /// ancestor is still pending.
    async fn unconfirmed_ancestors(
        &self,
        original: &Original,
        watched: &[Watched],
    ) -> Result<Vec<Unconfirmed>, UtxoError> {
        let mut found = Vec::new();
        let mut seen = BTreeSet::from([original.txid()]);
        let mut waiting: Vec<Txid> = original.spends().iter().map(|spent| spent.txid).collect();
        while let Some(txid) = waiting.pop() {
            if !seen.insert(txid) || !self.state.read().is_pending(&txid) {
                continue;
            }
            if found.len() >= MAX_PACKAGE - 1 {
                return Err(UtxoError::AncestorLimit { txid: original.txid() });
            }
            let ancestor = self.original(txid, watched).await?;
            waiting.extend(ancestor.spends().iter().map(|spent| spent.txid));
            found.push(Unconfirmed::from(&ancestor));
        }
        Ok(found)
    }
}

#[async_trait]
impl FeeBump for UtxoAdapter {
    async fn quote_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        self.quote_bump_at(txid, fee, false)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }

    async fn build_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        self.prepare_bump(txid, fee, false)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }
}

#[async_trait]
impl TxCancel for UtxoAdapter {
    async fn quote_cancel(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        self.quote_bump_at(txid, fee, true)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }

    async fn build_cancel(
        &self,
        txid: &TxId,
        fee: &FeeSelection,
    ) -> Result<UnsignedTx, ChainError> {
        self.prepare_bump(txid, fee, true)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }
}
