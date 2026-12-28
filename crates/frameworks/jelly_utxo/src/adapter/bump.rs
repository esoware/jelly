use std::collections::BTreeSet;
use std::slice::from_ref;
use std::sync::Arc;

use async_trait::async_trait;
use bitcoin::{OutPoint, Script, Txid};
use jelly_core::{
    Amount, ChainError, FeeBump, FeeQuote, FeeRate, FeeSelection, TxCancel, TxId, UnsignedTx,
};

use crate::adapter::UtxoAdapter;
use crate::adapter::child_paying::ChildPaying;
use crate::adapter::holdings::Holdings;
use crate::adapter::market::{FeeContext, MAX_MARKET_RATE};
use crate::adapter::replacing::{Purpose, Replacing};
use crate::adapter::watched::{Watched, check_signed};
use crate::adapter::{quote, send};
use crate::build::BuiltTx;
use crate::cpfp::{Unconfirmed, Waiting, shortfall};
use crate::cursor::CursorPending;
use crate::error::UtxoError;
use crate::original::Original;
use crate::params::{BumpMethod, FeeMarket, UtxoParams};
use crate::pass::Decoded;
use crate::preview::{conflict_warning, given_up_warning};
use crate::unsettled::Unsettled;
use crate::utxo::Utxo;
use crate::verify::{Commitment, is_signed};

/// About a quarter of a DOGE for an ordinary payment, where the ceiling is 100.
const MAX_FLAT_MULTIPLE: u64 = 100;

/// `DEFAULT_ANCESTOR_LIMIT` in Bitcoin Core and Litecoin Core, less one for the child.
const MAX_PACKAGE: usize = 24;

enum Bumping {
    Replace(Replacing),
    Child(ChildPaying),
}

struct ResolvedBump {
    txid: Txid,
    bumping: Bumping,
    /// What a replacement waits for. A child pays for its own.
    ancestors: Option<Vec<Unconfirmed>>,
    coins: Vec<Utxo>,
    fee_context: FeeContext,
    tip_height: u32,
    /// The least that outbids all it evicts. A custom rate can be as low as the node takes.
    floor: FeeRate,
    /// The original's rate and a useful step more, for a child zero.
    stepped: FeeRate,
    evicted: usize,
    unsettled: Unsettled,
}

#[derive(Debug, Clone, Copy)]
struct BumpRate {
    paid: FeeRate,
    /// What the user chose. `paid` can be far more, to outbid what the bump evicts.
    chosen: FeeRate,
}

impl ResolvedBump {
    /// A recipient who works with a server can claim any fee for what spends the original, so past
    /// the most a market asks for, the user has to say so.
    fn at_level(&self, params: &UtxoParams, level_rate: FeeRate) -> Result<BumpRate, UtxoError> {
        let floor = self.floor.max(self.stepped);
        let most = match params.fee_market {
            FeeMarket::Auction(_) => MAX_MARKET_RATE,
            FeeMarket::Flat => FeeRate::from_sat_per_kwu(
                level_rate.sat_per_kwu().saturating_mul(MAX_FLAT_MULTIPLE),
            ),
        };
        if floor > most {
            let unit = params.fee_rate_unit;
            return Err(UtxoError::AboveFeeLevels { txid: self.txid, floor, unit });
        }
        let chosen = level_rate.max(self.stepped);
        Ok(BumpRate { paid: chosen.max(self.floor), chosen })
    }

    fn rate_of(&self, params: &UtxoParams, fee: &FeeSelection) -> Result<BumpRate, UtxoError> {
        let rate = self.fee_context.rate_of(params, fee)?;
        if matches!(fee, FeeSelection::Level { .. }) {
            self.at_level(params, rate)
        } else {
            Ok(BumpRate { paid: rate, chosen: rate })
        }
    }

    fn build(
        &self,
        params: &UtxoParams,
        BumpRate { paid: rate, chosen }: BumpRate,
    ) -> Result<(BuiltTx, Waiting), UtxoError> {
        let Self { ref fee_context, ref coins, tip_height, .. } = *self;
        match self.bumping {
            Bumping::Replace(ref replacing) => {
                let ancestors = self.ancestors.as_deref();
                let lift = ancestors.map_or(Amount::ZERO, |known| shortfall(known, chosen));
                let build =
                    |lift| replacing.build(params, fee_context, coins, tip_height, rate, lift);
                let (built, lift) = match build(lift) {
                    // Half a bump is better than none.
                    Err(UtxoError::InsufficientFunds { .. }) if !lift.is_zero() => {
                        (build(Amount::ZERO)?, Amount::ZERO)
                    }
                    built => (built?, lift),
                };
                let waiting = Waiting::of(&built.payload, ancestors, chosen, lift);
                Ok((built, waiting))
            }
            Bumping::Child(ref child) => {
                let built = child.build(params, fee_context, coins, tip_height, rate)?;
                Ok((built, Waiting::Nothing))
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
        return remembered.is_checked && !remembered.is_from_strangers();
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
        self.original(parsed).await
    }

    /// The wallet's own copy, if it sent it.
    async fn original(&self, txid: Txid) -> Result<Original, UtxoError> {
        match self.sends.find(&self.params.txid(txid)) {
            Some(held) if held.is_sent() => {
                let Decoded { ref tx, ref prevouts } = *held.payment.decoded;
                Original::new(tx.clone(), prevouts.clone())
            }
            Some(_) | None => self.client.original(txid).await,
        }
    }

    async fn resolve_bump(&self, txid: &TxId, purpose: Purpose) -> Result<ResolvedBump, UtxoError> {
        let method = self
            .params
            .bump_method
            .filter(|_| purpose == Purpose::SpeedUp || self.params.can_replace())
            .ok_or(UtxoError::NoBumpMethod { chain: self.params.chain })?;
        let original = self.pending_original(txid).await?;
        let txid = original.txid();
        let unsettled = self.unsettled();
        // A child builds on the original itself.
        let builds_on = match method {
            BumpMethod::Replace { .. } => original.spends(),
            BumpMethod::ChildPaysForParent => vec![OutPoint { txid, vout: 0 }],
        };
        if let Some(parent) = self.unseen_parent(&unsettled, &builds_on) {
            return Err(UtxoError::UnseenParent { parent });
        }
        let (bumping, ancestors, evicted, stepped) = match method {
            BumpMethod::Replace { level_step } => {
                let decoded = self.decoded();
                let eviction = unsettled.eviction(original.txid(), |tx, taken| {
                    is_descendant_signed(tx, decoded.get(&tx.txid).map(Arc::as_ref), taken)
                });
                let evicted = eviction.signed.len() - 1;
                let stepped =
                    original.rate().sat_per_kwu().saturating_add(level_step.sat_per_kwu());
                let ancestors = self.ancestors(&unsettled, &original.spends());
                let watched = self.watch_set();
                let replacing =
                    Replacing::resolve(&self.params, &watched, original, eviction, purpose)?;
                let stepped = FeeRate::from_sat_per_kwu(stepped);
                (Bumping::Replace(replacing), ancestors, evicted, stepped)
            }
            BumpMethod::ChildPaysForParent => {
                let watched = self.watch_set();
                let ancestors = self.unconfirmed_ancestors(&watched, &original).await?;
                let child = ChildPaying::resolve(&watched, &original, ancestors)?;
                (Bumping::Child(child), None, 0, FeeRate::ZERO)
            }
        };
        let fee_context = self.fee_context().await;
        let (floor, sources) = match bumping {
            Bumping::Replace(ref replacing) => {
                (replacing.min_rate(&fee_context)?, replacing.sources())
            }
            Bumping::Child(ref child) => (child.min_rate(), child.sources()),
        };
        let Holdings { free: mut coins, unsettled, tip, .. } = self.holdings(sources);
        if let Bumping::Child(ref child) = bumping {
            // No pass has listed the change of a send just made.
            let change = child.change();
            if !self.state.read().is_listed(&change.outpoint().txid)
                && unsettled.spenders(&[change.outpoint()]).is_empty()
            {
                coins.extend(self.claims.spendable(from_ref(change)));
            }
        }
        let tip_height = send::tip_height(&self.client, tip).await?;
        Ok(ResolvedBump {
            txid,
            bumping,
            ancestors,
            coins,
            fee_context,
            tip_height,
            floor,
            stepped,
            evicted,
            unsettled,
        })
    }

    async fn quote_bump_at(
        &self,
        txid: &TxId,
        purpose: Purpose,
        fee: &FeeSelection,
    ) -> Result<FeeQuote, UtxoError> {
        let resolved = self.resolve_bump(txid, purpose).await?;
        let rate = resolved.rate_of(&self.params, fee)?;
        let (built, _) = resolved.build(&self.params, rate)?;
        let levels = quote::level_fees(&self.params, &resolved.fee_context, |level_rate| {
            let (built, _) =
                resolved.build(&self.params, resolved.at_level(&self.params, level_rate)?)?;
            Ok(built.payload.fee())
        });
        Ok(FeeQuote {
            fee: built.payload.fee(),
            custom: Some(quote::custom(rate.paid)),
            max_amount: None,
            levels,
        })
    }

    async fn prepare_bump(
        &self,
        txid: &TxId,
        purpose: Purpose,
        fee: &FeeSelection,
    ) -> Result<UnsignedTx, UtxoError> {
        let mut resolved = self.resolve_bump(txid, purpose).await?;
        resolved.tip_height =
            send::lock_height(&self.params, &self.client, resolved.tip_height).await;
        let rate = resolved.rate_of(&self.params, fee)?;
        let (built, waiting) = resolved.build(&self.params, rate)?;
        let payload = &built.payload;
        let mut unsigned =
            send::unsigned(&self.params, &built, &resolved.fee_context, resolved.evicted, waiting)?;
        let (owner, outpoints) = (payload.unsigned_txid(), payload.outpoints());
        let conflicts = resolved.unsettled.conflicts(owner, &outpoints);
        let (given_up, mut rivals): (BTreeSet<Txid>, BTreeSet<Txid>) =
            conflicts.into_iter().partition(|txid| resolved.unsettled.is_given_up(txid));
        match resolved.bumping {
            Bumping::Replace(ref replacing) => {
                let original = replacing.original();
                let spends = original.spends();
                let evicted = &replacing.eviction().txids;
                rivals.retain(|txid| !evicted.contains(txid));
                unsigned.preview.warnings.extend(rivals.into_iter().map(conflict_warning));
                // Without this, no pass could settle an original that none has seen.
                if resolved.unsettled.get(&original.txid()).is_none_or(|known| !known.is_checked) {
                    let sources = replacing.sources().iter().map(|source| source.address_id);
                    let sent = replacing.sent(&self.params);
                    let signed = sent.signed();
                    self.sends.adopt(sources.collect(), sent, signed).await?;
                }
                self.claims.take_over(owner, &outpoints, &spends);
                let spenders = resolved.unsettled.spenders(&spends);
                self.claims.evict(owner, evicted | &spenders);
            }
            Bumping::Child(_) => {
                self.claims.claim(owner, &outpoints)?;
            }
        }
        unsigned.preview.warnings.extend(given_up_warning(&given_up));
        Ok(unsigned)
    }

    /// The pending transactions that `spends` waits for, or `None` when this session hasn't read one
    /// of them. A padded witness would raise what a bump pays for them, so an unsigned one is
    /// unknown too.
    pub(super) fn ancestors(
        &self,
        unsettled: &Unsettled,
        spends: &[OutPoint],
    ) -> Option<Vec<Unconfirmed>> {
        let decoded = self.decoded();
        unsettled
            .ancestors(spends)
            .into_iter()
            .map(|tx| {
                let read = decoded.get(&tx.txid)?;
                // Bitcoin Cash has no bump, and a warning needs no exact size.
                let is_exact = self.params.has_fork_id
                    || is_descendant_signed(tx, Some(read.as_ref()), &tx.spends);
                is_exact.then_some(Unconfirmed {
                    txid: tx.txid,
                    fee: tx.fee?,
                    weight: read.tx.weight(),
                })
            })
            .collect()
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
            let ancestor = self.original(txid).await?;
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
        self.quote_bump_at(txid, Purpose::SpeedUp, fee)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }

    async fn build_bump(&self, txid: &TxId, fee: &FeeSelection) -> Result<UnsignedTx, ChainError> {
        self.prepare_bump(txid, Purpose::SpeedUp, fee)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }
}

#[async_trait]
impl TxCancel for UtxoAdapter {
    async fn quote_cancel(&self, txid: &TxId, fee: &FeeSelection) -> Result<FeeQuote, ChainError> {
        self.quote_bump_at(txid, Purpose::Cancel, fee)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }

    async fn build_cancel(
        &self,
        txid: &TxId,
        fee: &FeeSelection,
    ) -> Result<UnsignedTx, ChainError> {
        self.prepare_bump(txid, Purpose::Cancel, fee)
            .await
            .map_err(|error| error.into_chain_error(self.params.chain))
    }
}
