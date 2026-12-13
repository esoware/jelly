use std::collections::BTreeSet;

use async_trait::async_trait;
use bitcoin::Txid;
use jelly_core::{ChainError, FeeBump, FeeQuote, FeeRate, FeeSelection, TxId, UnsignedTx};

use crate::adapter::UtxoAdapter;
use crate::adapter::child_paying::ChildPaying;
use crate::adapter::market::FeeContext;
use crate::adapter::replacing::Replacing;
use crate::adapter::{quote, send};
use crate::build::BuiltTx;
use crate::cpfp::Unconfirmed;
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::{BumpMethod, UtxoParams};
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

    const fn evicted(&self) -> usize {
        match self.bumping {
            Bumping::Replace(ref replacing) => replacing.evicted(),
            Bumping::Child(_) => 0,
        }
    }
}

impl UtxoAdapter {
    /// A transaction no pass has seen counts as unconfirmed, so this never refuses a
    /// bump that could work.
    async fn pending_original(&self, txid: &TxId) -> Result<Original, UtxoError> {
        self.ensure_readable()?;
        let parsed = txid.value().parse::<Txid>().map_err(|_| UtxoError::NotATxid)?;
        if self.state.read().confirmations(&parsed) > 0 {
            return Err(UtxoError::AlreadyConfirmed { txid: parsed });
        }
        self.client.original(parsed).await
    }

    async fn resolve_bump(&self, txid: &TxId) -> Result<ResolvedBump, UtxoError> {
        let method =
            self.params.bump_method.ok_or(UtxoError::NoBumpMethod { chain: self.params.chain })?;
        let original = self.pending_original(txid).await?;
        let bumping = match method {
            BumpMethod::Replace => {
                let descendants = self.state.read().descendants(original.txid())?;
                Bumping::Replace(Replacing::resolve(
                    &self.params,
                    &self.watch_set(),
                    original,
                    descendants,
                )?)
            }
            BumpMethod::ChildPaysForParent => {
                let ancestors = self.unconfirmed_ancestors(&original).await?;
                Bumping::Child(ChildPaying::resolve(&self.watch_set(), &original, ancestors)?)
            }
        };
        let fee_context = self.fee_context().await;
        let (floor, sources) = match bumping {
            Bumping::Replace(ref replacing) => {
                (replacing.min_rate(&fee_context)?, replacing.sources())
            }
            Bumping::Child(ref child) => (child.min_rate(), child.sources()),
        };
        let (coins, known_tip) = self.snapshot(sources).await?;
        let tip_height = send::tip_height(&self.client, known_tip).await?;
        Ok(ResolvedBump { bumping, coins, fee_context, tip_height, floor })
    }

    async fn quote_bump_at(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, UtxoError> {
        let resolved = self.resolve_bump(txid).await?;
        let rate = resolved.fee_context.bump_rate_of(&self.params, fee, resolved.floor)?;
        let built = resolved.build(&self.params, rate)?;
        let levels = quote::level_fees(&self.params, &resolved.fee_context, |level_rate| {
            Ok(resolved.build(&self.params, level_rate.max(resolved.floor))?.selection.fee)
        });
        Ok(FeeQuote {
            fee: built.selection.fee,
            custom: Some(quote::custom(rate)),
            max_amount: None,
            levels,
        })
    }

    async fn prepare_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, UtxoError> {
        let resolved = self.resolve_bump(txid).await?;
        let rate = resolved.fee_context.bump_rate_of(&self.params, fee, resolved.floor)?;
        let built = resolved.build(&self.params, rate)?;
        let payload = &built.payload;
        match resolved.bumping {
            Bumping::Replace(ref replacing) => {
                // A pass that never sees the original can't settle it as replaced, so
                // the cursor remembers it. The pass lock keeps a pass from overwriting it.
                let pass = self.pass.lock().await;
                let pending = replacing.pending();
                let mut stored = self.load_cursors(replacing.sources()).await?;
                for source in replacing.sources() {
                    if let Some(cursor) = stored.get_mut(&source.address_id)
                        && cursor.remember(&pending)
                    {
                        self.store_cursor(source.address_id, cursor).await?;
                    }
                }
                drop(pass);
                self.claims.take_over(
                    payload.unsigned_txid(),
                    &payload.outpoints(),
                    &pending.spends,
                );
            }
            Bumping::Child(_) => {
                self.claims.claim(payload.unsigned_txid(), &payload.outpoints())?;
            }
        }
        send::unsigned(&self.params, &built, &resolved.fee_context, resolved.evicted())
    }

    /// Every input's funding paid the wallet, so the last pass knows whether each
    /// ancestor is still pending.
    async fn unconfirmed_ancestors(
        &self,
        original: &Original,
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
            let ancestor = self.client.original(txid).await?;
            waiting.extend(ancestor.spends().iter().map(|spent| spent.txid));
            found.push(Unconfirmed::from(&ancestor));
        }
        Ok(found)
    }
}

#[async_trait]
impl FeeBump for UtxoAdapter {
    async fn quote_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        self.quote_bump_at(txid, fee)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }

    async fn build_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        self.prepare_bump(txid, fee)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }
}
