use std::collections::BTreeSet;
use std::slice::from_ref;
use std::sync::Arc;

use async_trait::async_trait;
use bitcoin::{OutPoint, Script, Txid};
use jelly_core::{
    ChainError, FeeBump, FeeQuote, FeeRate, FeeSelection, TxDirection, TxId, UnsignedTx,
};

use crate::adapter::UtxoAdapter;
use crate::adapter::child_paying::ChildPaying;
use crate::adapter::holdings::Holdings;
use crate::adapter::market::FeeContext;
use crate::adapter::replacing::Replacing;
use crate::adapter::watched::{Watched, check_signed};
use crate::adapter::{quote, send};
use crate::build::BuiltTx;
use crate::cpfp::Unconfirmed;
use crate::cursor::CursorPending;
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::{BumpMethod, UtxoParams};
use crate::pass::Decoded;
use crate::preview::conflict_warning;
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;
use crate::verify::{Commitment, is_signed};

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

/// Whether the owner of each of `taken`, the wallet or anyone else, signed for it.
///
/// A server can make up a transaction that spends the recipient's output and claim any fee for it.
fn is_descendant_signed(
    remembered: &CursorPending,
    decoded: Option<&Decoded>,
    taken: &[OutPoint],
) -> bool {
    let Some(Decoded { tx, prevouts }) = decoded else {
        // A cursor holds no signature, but the pass that stored a send had checked the wallet's.
        return remembered.direction != TxDirection::Incoming;
    };
    let scripts: Option<Vec<&Script>> = taken
        .iter()
        .map(|outpoint| prevouts.get(*outpoint).map(|txout| txout.script_pubkey.as_script()))
        .collect();
    scripts.is_some_and(|scripts| is_signed(tx, prevouts, &scripts, Commitment::Any))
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
                let unsettled = self.unsettled().await?;
                let decoded = self.state.read().decoded();
                let eviction = unsettled.eviction(original.txid(), |tx, taken| {
                    is_descendant_signed(tx, decoded.get(&tx.txid).map(Arc::as_ref), taken)
                });
                Bumping::Replace(Replacing::resolve(
                    &self.params,
                    &self.watch_set(),
                    original,
                    eviction,
                )?)
            }
            BumpMethod::ChildPaysForParent => {
                let watched = self.watch_set();
                let ancestors = self.unconfirmed_ancestors(&watched, &original).await?;
                Bumping::Child(ChildPaying::resolve(&watched, &original, ancestors)?)
            }
        };
        let fee_context = self.fee_context().await;
        let (floor, sources) = match bumping {
            Bumping::Replace(ref replacing) => {
                (replacing.min_rate(&fee_context)?, replacing.sources())
            }
            Bumping::Child(ref child) => (child.min_rate(), child.sources()),
        };
        let Holdings { free: mut coins, unsettled, tip, .. } = self.holdings(sources).await?;
        let evicted = match bumping {
            Bumping::Replace(ref replacing) => {
                let evicted = &replacing.eviction().signed;
                evicted.len() - 1 + self.claims.built_on(evicted)
            }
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

    async fn quote_bump_at(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, UtxoError> {
        let resolved = self.resolve_bump(txid).await?;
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

    async fn prepare_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, UtxoError> {
        let resolved = self.resolve_bump(txid).await?;
        let rate = resolved.fee_context.bump_rate_of(&self.params, fee, resolved.floor)?;
        let built = resolved.build(&self.params, rate)?;
        let payload = &built.payload;
        let mut unsigned =
            send::unsigned(&self.params, &built, &resolved.fee_context, resolved.evicted)?;
        match resolved.bumping {
            Bumping::Replace(ref replacing) => {
                let owner = payload.unsigned_txid();
                let pending = replacing.pending();
                let evicted = &replacing.eviction().txids;
                let rivals = &resolved.unsettled.conflicts(owner, &pending.spends) - evicted;
                unsigned.preview.warnings.extend(rivals.into_iter().map(conflict_warning));
                // A pass that never sees the original can't settle it as replaced, so
                // the cursor remembers it. The pass lock keeps a pass from overwriting it.
                let pass = self.pass.lock().await;
                let mut stored = self.load_cursors(replacing.sources()).await?;
                for source in replacing.sources() {
                    if let Some(cursor) = stored.get_mut(&source.address_id)
                        && cursor.remember(&pending)
                    {
                        self.store_cursor(source.address_id, cursor).await?;
                    }
                }
                self.state.write().remember([&pending]);
                drop(pass);
                self.claims.take_over(owner, &payload.outpoints(), &pending.spends);
                let spenders = resolved.unsettled.spenders(&pending.spends);
                self.claims.evict(owner, evicted | &spenders);
            }
            Bumping::Child(_) => {
                self.claims.claim(payload.unsigned_txid(), &payload.outpoints())?;
            }
        }
        Ok(unsigned)
    }

    /// Every input's funding paid the wallet, so the last pass knows whether each
    /// ancestor is still pending.
    ///
    /// A padded witness would raise what the child pays for the package.
    async fn unconfirmed_ancestors(
        &self,
        watched: &[Watched],
        original: &Original,
    ) -> Result<Vec<Unconfirmed>, UtxoError> {
        check_signed(watched, original, Commitment::Any)?;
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
            check_signed(watched, &ancestor, Commitment::Any)?;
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
