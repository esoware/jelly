//! A bounce or a jetton excess arrives in a later transaction than its send, and rewrites
//! the send's record instead of showing as a receipt.
//!
//! The walk reads newest first, so [`Returns`] holds sends awaiting a return and returns
//! read before their send.
//!
//! The Gram an address gains or loses is what its records add up to:
//!
//! - Gram that carries a jetton out is the fee of that send, less what comes back of it.
//! - Gram a relayer brings pays for the request it delivers, and only the rest is income.
//! - Gram that arrives with a jetton is income from whoever sent both, unless it only paid for
//!   the notice.

use std::mem::take;

use jelly_core::{
    Amount, AssetId, Token, TxDirection, TxId, TxOutcome, TxRecord, TxRetraction, clean_reference,
};
use serde::{Deserialize, Serialize};
use tonlib_core::types::TonAddress;

use crate::address::non_bounceable;
use crate::config::CHAIN;
use crate::error::TonError;
use crate::jetton::{
    BURN, BURN_NOTIFICATION, Body, INTERNAL_TRANSFER, TRANSFER, read_body, read_comment,
};
use crate::message::FORWARD_NANOGRAM;
use crate::tx::{Inbound, Outbound, Tx};

/// A bounce or an excess lands seconds after its send.
const RETURN_WINDOW_SECONDS: u32 = 3600;

#[derive(Debug)]
pub(crate) struct JettonWallet {
    pub(crate) token: Token,
    pub(crate) address: TonAddress,
}

/// Part of the stored history cursor, so the field names are a disk format.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Returns {
    sends: Vec<Sent>,
    orphans: Vec<Orphan>,
    /// No send this old claims a return yet, since a nearer one may still be unread.
    #[serde(skip)]
    unread_lt: u64,
}

impl Returns {
    /// Call before a walk of the wallet's history, and [`Reader::claim`] after it.
    pub(crate) const fn hold(&mut self) {
        self.unread_lt = u64::MAX;
    }

    /// Only the jetton wallet's own history shows a refusal by the recipient's wallet, and it can
    /// be read long after the send.
    pub(crate) fn drop_jetton_sends(&mut self, is_final: impl Fn(Token, u64, u32) -> bool) {
        self.sends.retain(|sent| match sent.asset {
            AssetId::Token(token) => {
                !is_final(token, sent.lt, sent.utime.saturating_add(RETURN_WINDOW_SECONDS))
            }
            AssetId::Native(_) => true,
        });
    }
}

#[derive(Debug, Default)]
pub(crate) struct Reading {
    pub(crate) records: Vec<TxRecord>,
    /// Transactions that are no Gram movement of their own, though a read that knew fewer
    /// jettons or not yet the send may have stored one.
    pub(crate) retractions: Vec<TxRetraction>,
}

/// Kept for the whole return window, even once every part came back, so a reread return
/// isn't counted as new.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sent {
    txid: String,
    lt: u64,
    utime: u32,
    height: u64,
    asset: AssetId,
    direction: TxDirection,
    outcome: TxOutcome,
    amount: Amount,
    fee_nanogram: u64,
    counterparty: Option<String>,
    /// The comment it carries, empty for none.
    #[serde(default)]
    reference: Option<String>,
    awaits: Vec<Await>,
    /// Those past the first of each part. Every contract on a jetton's way can return what it
    /// didn't spend, under one query id.
    #[serde(default)]
    excesses: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Await {
    part: Part,
    returned_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Part {
    Bounce { to: String, value_nanogram: u64 },
    Jetton { query_id: u64, amount: Amount },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Orphan {
    back: Back,
    lt: u64,
    utime: u32,
    height: u64,
    txid: String,
    from: String,
    value_nanogram: u64,
    fee_nanogram: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Back {
    Excess {
        query_id: u64,
    },
    /// The sender's own jetton wallet refused the transfer or burn.
    JettonBounce {
        query_id: u64,
    },
    /// The recipient's jetton wallet refused the `internal_transfer`, or the master the
    /// `burn_notification`, or the sender's own jetton wallet failed without a bounce. The
    /// sender's jetton wallet keeps the Gram it carried.
    RecipientBounce {
        query_id: u64,
    },
    Bounce,
}

impl Back {
    const fn is_wallet_return(self) -> bool {
        match self {
            Self::Excess { .. } | Self::JettonBounce { .. } | Self::Bounce => true,
            Self::RecipientBounce { .. } => false,
        }
    }
}

impl Orphan {
    const fn refund_nanogram(&self) -> u64 {
        self.value_nanogram.saturating_sub(self.fee_nanogram)
    }

    /// What this returns of `part`, if it is one of its returns.
    fn returned_of(&self, part: &Await) -> Option<Returned> {
        let is_first = part.returned_by.is_none();
        match (self.back, &part.part) {
            (Back::Excess { query_id }, Part::Jetton { query_id: sent, .. })
                if query_id == *sent =>
            {
                Some(Returned { amount: Amount::ZERO, value_nanogram: 0 })
            }
            (
                Back::JettonBounce { query_id } | Back::RecipientBounce { query_id },
                Part::Jetton { query_id: sent, amount },
            ) if is_first && query_id == *sent => {
                Some(Returned { amount: *amount, value_nanogram: 0 })
            }
            (Back::Bounce, Part::Bounce { to, value_nanogram })
                if is_first && *to == self.from && *value_nanogram >= self.value_nanogram =>
            {
                Some(Returned {
                    amount: Amount::from(*value_nanogram),
                    value_nanogram: *value_nanogram,
                })
            }
            (
                Back::Excess { .. }
                | Back::JettonBounce { .. }
                | Back::RecipientBounce { .. }
                | Back::Bounce,
                Part::Jetton { .. } | Part::Bounce { .. },
            ) => None,
        }
    }
}

struct Returned {
    amount: Amount,
    /// The Gram among it. What doesn't come back of it is a cost.
    value_nanogram: u64,
}

impl Sent {
    /// Many wallets give every transfer the same query id, so an excess larger than the Gram still
    /// out belongs to another send.
    fn absorbs(&self, orphan: &Orphan) -> bool {
        let is_within_fee = match orphan.back {
            Back::Excess { .. } => orphan.refund_nanogram() <= self.fee_nanogram,
            Back::JettonBounce { .. } | Back::RecipientBounce { .. } | Back::Bounce => true,
        };
        is_within_fee
            && orphan.utime <= self.utime.saturating_add(RETURN_WINDOW_SECONDS)
            && self.awaits.iter().any(|part| orphan.returned_of(part).is_some())
    }

    fn has_absorbed(&self, txid: &str) -> bool {
        self.excesses.iter().any(|excess| excess == txid)
            || self.awaits.iter().any(|part| part.returned_by.as_deref() == Some(txid))
    }

    fn absorb(&mut self, orphan: &Orphan) -> Result<(), TonError> {
        let Self { awaits, amount, fee_nanogram, outcome, excesses, .. } = self;
        let (part, returned) = awaits
            .iter_mut()
            .filter_map(|part| orphan.returned_of(part).map(|returned| (part, returned)))
            .min_by_key(|(part, _)| part.returned_by.is_some())
            .expect("a send absorbs only a return it claims");
        *amount = amount.saturating_sub(returned.amount);
        let lost_nanogram = orphan.fee_nanogram.saturating_sub(orphan.value_nanogram);
        let charged_nanogram = add_u64(*fee_nanogram, returned.value_nanogram)?;
        *fee_nanogram =
            add_u64(charged_nanogram.saturating_sub(orphan.refund_nanogram()), lost_nanogram)?;
        if part.returned_by.is_some() {
            excesses.push(orphan.txid.clone());
        } else {
            part.returned_by = Some(orphan.txid.clone());
        }
        let is_bounce = !matches!(orphan.back, Back::Excess { .. });
        if is_bounce && amount.is_zero() {
            *outcome = TxOutcome::Failed;
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
struct Movement {
    amount: u128,
    fee_nanogram: u64,
    /// `None` for a burn, which pays nobody.
    targets: Vec<Option<TonAddress>>,
    /// One for each target.
    comments: Vec<Option<String>>,
    awaits: Vec<Await>,
}

impl Movement {
    const fn target(&self) -> Option<&TonAddress> {
        match self.targets.as_slice() {
            [target] => target.as_ref(),
            _ => None,
        }
    }

    fn comment(&self) -> Option<String> {
        match self.comments.as_slice() {
            [comment] => comment.clone(),
            _ => None,
        }
    }
}

struct Withdrawal {
    token: Token,
    query_id: u64,
    amount: u128,
    target: Option<TonAddress>,
    comment: Option<String>,
}

fn add_u64(left: u64, right: u64) -> Result<u64, TonError> {
    left.checked_add(right).ok_or(TonError::Protocol)
}

#[derive(Debug)]
pub(crate) struct Reader<'a> {
    pub(crate) address_id: i64,
    pub(crate) owner: &'a TonAddress,
    pub(crate) jetton_wallets: &'a [JettonWallet],
    pub(crate) tip: u64,
    pub(crate) sync_utime: u32,
}

impl Reader<'_> {
    fn token_at(&self, address: &TonAddress) -> Option<Token> {
        self.jetton_wallets
            .iter()
            .find(|wallet| wallet.address == *address)
            .map(|wallet| wallet.token)
    }

    fn retraction(&self, txid: &str) -> TxRetraction {
        TxRetraction { address_id: self.address_id, txid: TxId::new(CHAIN, txid) }
    }

    pub(crate) fn wallet_tx(&self, tx: &Tx, returns: &mut Returns) -> Result<Reading, TonError> {
        let mut reading =
            Reading { records: self.expire(tx.utime, returns)?, ..Reading::default() };
        match tx.inbound {
            Inbound::External => {
                let movements = self.movements(tx)?;
                self.send(tx, movements, returns, &mut reading)?;
            }
            // An earlier release recorded one.
            Inbound::Internal { value_nanogram: 0, is_bounced: false, .. }
                if tx.outbound.is_empty() =>
            {
                reading.retractions.push(self.retraction(&tx.txid));
            }
            Inbound::Internal { ref from, value_nanogram, is_bounced, ref body }
                if tx.outbound.is_empty() && !tx.phases.is_bounced =>
            {
                let back = match (is_bounced, read_body(body)) {
                    (true, Body::Bounced { op: TRANSFER | BURN, query_id })
                        if self.token_at(from).is_some() =>
                    {
                        Some(Back::JettonBounce { query_id })
                    }
                    (true, _) => Some(Back::Bounce),
                    // The jetton wallet's own history records the jettons.
                    (false, Body::Notification { query_id, sender })
                        if self.token_at(from).is_some() =>
                    {
                        // An undeployed wallet pays no fee to receive it.
                        let dust_nanogram = tx.fee_nanogram.max(u64::from(FORWARD_NANOGRAM));
                        if value_nanogram <= dust_nanogram {
                            reading.retractions.push(self.retraction(&tx.txid));
                            return Ok(reading);
                        }
                        if sender != *self.owner {
                            let sender = (sender != TonAddress::NULL).then_some(&sender);
                            reading.records.push(self.gram(
                                tx,
                                TxDirection::Incoming,
                                u128::from(value_nanogram),
                                tx.fee_nanogram,
                                sender,
                            ));
                            return Ok(reading);
                        }
                        Some(Back::Excess { query_id })
                    }
                    (false, Body::Excesses { query_id }) => Some(Back::Excess { query_id }),
                    (false, _) => None,
                };
                match back {
                    Some(back) => {
                        let orphan = Orphan {
                            back,
                            lt: tx.lt,
                            utime: tx.utime,
                            height: self.tip,
                            txid: tx.txid.clone(),
                            from: from.to_hex(),
                            value_nanogram,
                            fee_nanogram: tx.fee_nanogram,
                        };
                        self.receive(orphan, returns, &mut reading)?;
                    }
                    None => reading.records.push(self.native(tx)?),
                }
            }
            Inbound::Internal { ref from, value_nanogram, .. }
                if !tx.phases.is_bounced
                    && tx.outbound.iter().any(|message| self.withdrawal(message).is_some()) =>
            {
                self.relayed(tx, from, value_nanogram, returns, &mut reading)?;
            }
            Inbound::Internal { .. } | Inbound::None => reading.records.push(self.native(tx)?),
        }
        Ok(reading)
    }

    pub(crate) fn jetton_tx(
        &self,
        tx: &Tx,
        wallet: &JettonWallet,
        returns: &mut Returns,
    ) -> Result<Reading, TonError> {
        let mut reading = Reading::default();
        let Inbound::Internal { ref from, is_bounced, ref body, .. } = tx.inbound else {
            return Ok(reading);
        };
        let mut refused_query_id = None;
        match (is_bounced, read_body(body)) {
            (false, Body::InternalTransfer { amount, from: sender, comment })
                if amount > 0 && !tx.phases.is_aborted =>
            {
                let direction = if sender == *self.owner {
                    TxDirection::SelfTransfer
                } else {
                    TxDirection::Incoming
                };
                let mut record = TxRecord::builder(
                    AssetId::Token(wallet.token),
                    self.address_id,
                    TxId::new(CHAIN, &tx.txid),
                    direction,
                    Amount::from_base_units(amount),
                )
                .confirmed_near(self.tip, Some(i64::from(tx.utime)), self.tip);
                // A mint names no sender.
                if sender != TonAddress::NULL {
                    record = record.counterparty(non_bounceable(&sender));
                }
                if let Some(comment) = comment {
                    record = record.reference(&comment);
                }
                reading.records.push(record.build());
            }
            (true, Body::Bounced { op: INTERNAL_TRANSFER | BURN_NOTIFICATION, query_id }) => {
                refused_query_id = Some(query_id);
            }
            // Not every wallet contract returns a transfer it could not carry out. A stranger can
            // send it one that fails too, with the query id of the owner's.
            (false, Body::Transfer { query_id, .. } | Body::Burn { query_id, .. })
                if from == self.owner && tx.phases.is_aborted && !tx.phases.is_bounced =>
            {
                refused_query_id = Some(query_id);
            }
            (true | false, _) => {}
        }
        if let Some(query_id) = refused_query_id {
            let orphan = Orphan {
                back: Back::RecipientBounce { query_id },
                lt: tx.lt,
                utime: tx.utime,
                height: self.tip,
                txid: tx.txid.clone(),
                from: from.to_hex(),
                value_nanogram: 0,
                fee_nanogram: 0,
            };
            self.receive(orphan, returns, &mut reading)?;
        }
        Ok(reading)
    }

    pub(crate) fn claim(&self, returns: &mut Returns, unread_lt: u64) -> Result<Reading, TonError> {
        let mut reading = Reading::default();
        returns.unread_lt = unread_lt;
        for orphan in take(&mut returns.orphans) {
            self.receive(orphan, returns, &mut reading)?;
        }
        Ok(reading)
    }

    /// Call after a complete walk. A wallet return that no send claimed is a receipt after all.
    pub(crate) fn settle(&self, returns: &mut Returns) -> Result<Vec<TxRecord>, TonError> {
        let now = self.sync_utime;
        let records = returns
            .orphans
            .extract_if(.., |orphan| orphan.back.is_wallet_return())
            .map(|orphan| self.receipt(&orphan))
            .collect::<Result<Vec<_>, _>>()?;
        returns.orphans.retain(|orphan| orphan.utime.saturating_add(RETURN_WINDOW_SECONDS) >= now);
        returns.sends.retain(|sent| {
            matches!(sent.asset, AssetId::Token(_))
                || sent.utime.saturating_add(RETURN_WINDOW_SECONDS) >= now
        });
        Ok(records)
    }

    /// A wallet return more than a window newer than `utime` has no unread send left, so it
    /// settles as a receipt now.
    pub(crate) fn expire(
        &self,
        utime: u32,
        returns: &mut Returns,
    ) -> Result<Vec<TxRecord>, TonError> {
        let horizon = utime.saturating_add(RETURN_WINDOW_SECONDS);
        returns
            .orphans
            .extract_if(.., |orphan| orphan.back.is_wallet_return() && orphan.utime > horizon)
            .map(|orphan| self.receipt(&orphan))
            .collect()
    }

    fn receive(
        &self,
        orphan: Orphan,
        returns: &mut Returns,
        reading: &mut Reading,
    ) -> Result<(), TonError> {
        if returns.orphans.iter().any(|known| known.txid == orphan.txid) {
            return Ok(());
        }
        let is_claimed = returns.sends.iter().any(|sent| sent.has_absorbed(&orphan.txid));
        if !is_claimed {
            let unread_lt = returns.unread_lt;
            let claimant = returns
                .sends
                .iter_mut()
                .filter(|sent| sent.lt > unread_lt && sent.lt < orphan.lt && sent.absorbs(&orphan))
                .max_by_key(|sent| sent.lt);
            let Some(sent) = claimant else {
                returns.orphans.push(orphan);
                return Ok(());
            };
            sent.absorb(&orphan)?;
            reading.records.push(self.sent_record(sent));
        }
        if orphan.back.is_wallet_return() {
            reading.retractions.push(self.retraction(&orphan.txid));
        }
        Ok(())
    }

    fn send(
        &self,
        tx: &Tx,
        movements: Vec<(AssetId, Movement)>,
        returns: &mut Returns,
        reading: &mut Reading,
    ) -> Result<(), TonError> {
        let known: Vec<TxRecord> = returns
            .sends
            .iter()
            .filter(|sent| sent.txid == tx.txid)
            .map(|sent| self.sent_record(sent))
            .collect();
        if !known.is_empty() {
            reading.records.extend(known);
            return Ok(());
        }
        let is_failed = tx.phases.is_aborted || tx.phases.is_skipped;
        if movements.iter().all(|(asset, _)| *asset != AssetId::Native(CHAIN)) {
            reading.retractions.push(self.retraction(&tx.txid));
        }
        for (asset, movement) in movements {
            let target = movement.target().cloned();
            let mut sent = Sent {
                txid: tx.txid.clone(),
                lt: tx.lt,
                utime: tx.utime,
                height: self.tip,
                asset,
                direction: if target.as_ref() == Some(self.owner) {
                    TxDirection::SelfTransfer
                } else {
                    TxDirection::Outgoing
                },
                outcome: if is_failed { TxOutcome::Failed } else { TxOutcome::Success },
                amount: Amount::from_base_units(movement.amount),
                fee_nanogram: movement.fee_nanogram,
                counterparty: target.as_ref().map(non_bounceable),
                reference: movement.comment(),
                awaits: if is_failed { Vec::new() } else { movement.awaits },
                excesses: Vec::new(),
            };
            let mut index = 0;
            while let Some(orphan) = returns.orphans.get(index) {
                if orphan.lt > sent.lt && sent.absorbs(orphan) {
                    let orphan = returns.orphans.remove(index);
                    sent.absorb(&orphan)?;
                    if orphan.back.is_wallet_return() {
                        reading.retractions.push(self.retraction(&orphan.txid));
                    }
                } else {
                    index += 1;
                }
            }
            reading.records.push(self.sent_record(&sent));
            if !sent.awaits.is_empty()
                && (matches!(asset, AssetId::Token(_))
                    || sent.utime.saturating_add(RETURN_WINDOW_SECONDS) >= self.sync_utime)
            {
                returns.sends.push(sent);
            }
        }
        Ok(())
    }

    /// Such as a V5R1 wallet's `internal_signed` request.
    fn relayed(
        &self,
        tx: &Tx,
        relayer: &TonAddress,
        value_nanogram: u64,
        returns: &mut Returns,
        reading: &mut Reading,
    ) -> Result<(), TonError> {
        let mut left_nanogram = value_nanogram;
        let mut movements = self.movements(tx)?;
        for (_, movement) in &mut movements {
            let paid_nanogram = left_nanogram.min(movement.fee_nanogram);
            left_nanogram -= paid_nanogram;
            movement.fee_nanogram -= paid_nanogram;
        }
        let native = movements.extract_if(.., |(asset, _)| *asset == AssetId::Native(CHAIN)).next();
        self.send(tx, movements, returns, reading)?;
        let gram = match native {
            Some((_, movement)) => {
                let target = movement.target();
                let left = u128::from(left_nanogram);
                let (direction, amount, counterparty, comment) = if movement.amount >= left {
                    (TxDirection::Outgoing, movement.amount - left, target, movement.comment())
                } else {
                    (TxDirection::Incoming, left - movement.amount, Some(relayer), None)
                };
                let mut record =
                    self.gram(tx, direction, amount, movement.fee_nanogram, counterparty);
                record.reference = comment.as_deref().map(clean_reference);
                record
            }
            None if left_nanogram > 0 => {
                self.gram(tx, TxDirection::Incoming, u128::from(left_nanogram), 0, Some(relayer))
            }
            None => return Ok(()),
        };
        reading.retractions.retain(|retraction| retraction.txid != gram.txid);
        reading.records.push(gram);
        Ok(())
    }

    fn withdrawal(&self, message: &Outbound) -> Option<Withdrawal> {
        let (query_id, amount, target, comment) = match read_body(&message.body) {
            Body::Transfer { query_id, amount, destination, comment } => {
                (query_id, amount, Some(destination), comment)
            }
            Body::Burn { query_id, amount } => (query_id, amount, None, Some(String::new())),
            Body::InternalTransfer { .. }
            | Body::Notification { .. }
            | Body::Excesses { .. }
            | Body::Bounced { .. }
            | Body::Other => return None,
        };
        let token = self.token_at(&message.to).filter(|_| amount > 0)?;
        Some(Withdrawal { token, query_id, amount, target, comment })
    }

    fn movements(&self, tx: &Tx) -> Result<Vec<(AssetId, Movement)>, TonError> {
        let mut native = Movement::default();
        let mut jettons: Vec<(Token, Movement)> = Vec::new();
        for message in &tx.outbound {
            if let Some(Withdrawal { token, query_id, amount, target, comment }) =
                self.withdrawal(message)
            {
                let index =
                    jettons.iter().position(|(known, _)| *known == token).unwrap_or_else(|| {
                        jettons.push((token, Movement::default()));
                        jettons.len() - 1
                    });
                let (_, movement) = &mut jettons[index];
                movement.amount = movement.amount.checked_add(amount).ok_or(TonError::Protocol)?;
                movement.fee_nanogram = add_u64(
                    movement.fee_nanogram,
                    add_u64(message.value_nanogram, message.fee_nanogram)?,
                )?;
                movement.targets.push(target);
                movement.comments.push(comment);
                movement.awaits.push(Await {
                    part: Part::Jetton { query_id, amount: Amount::from_base_units(amount) },
                    returned_by: None,
                });
            } else {
                native.amount += u128::from(message.value_nanogram);
                native.fee_nanogram = add_u64(native.fee_nanogram, message.fee_nanogram)?;
                native.targets.push(Some(message.to.clone()));
                native.comments.push(read_comment(&mut message.body.parser()));
                if message.is_bounceable {
                    native.awaits.push(Await {
                        part: Part::Bounce {
                            to: message.to.to_hex(),
                            value_nanogram: message.value_nanogram,
                        },
                        returned_by: None,
                    });
                }
            }
        }
        let mut movements: Vec<(AssetId, Movement)> = Vec::new();
        if !native.targets.is_empty() || jettons.is_empty() {
            native.fee_nanogram = add_u64(native.fee_nanogram, tx.fee_nanogram)?;
            movements.push((AssetId::Native(CHAIN), native));
        } else {
            let (_, first) = &mut jettons[0];
            first.fee_nanogram = add_u64(first.fee_nanogram, tx.fee_nanogram)?;
        }
        movements
            .extend(jettons.into_iter().map(|(token, movement)| (AssetId::Token(token), movement)));
        Ok(movements)
    }

    fn sent_record(&self, sent: &Sent) -> TxRecord {
        let mut record = TxRecord::builder(
            sent.asset,
            self.address_id,
            TxId::new(CHAIN, &sent.txid),
            sent.direction,
            sent.amount,
        )
        .fee(Amount::from(sent.fee_nanogram))
        .outcome(sent.outcome)
        .confirmed_near(sent.height, Some(i64::from(sent.utime)), self.tip);
        if let Some(counterparty) = &sent.counterparty {
            record = record.counterparty(counterparty);
        }
        if let Some(reference) = &sent.reference {
            record = record.reference(reference);
        }
        record.build()
    }

    fn receipt(&self, orphan: &Orphan) -> Result<TxRecord, TonError> {
        let from = TonAddress::from_hex_str(&orphan.from).map_err(|_| TonError::Protocol)?;
        let direction =
            if from == *self.owner { TxDirection::SelfTransfer } else { TxDirection::Incoming };
        Ok(TxRecord::builder(
            AssetId::Native(CHAIN),
            self.address_id,
            TxId::new(CHAIN, &orphan.txid),
            direction,
            Amount::from(orphan.value_nanogram),
        )
        .fee(Amount::from(orphan.fee_nanogram))
        .counterparty(non_bounceable(&from))
        .confirmed_near(orphan.height, Some(i64::from(orphan.utime)), self.tip)
        .build())
    }

    fn native(&self, tx: &Tx) -> Result<TxRecord, TonError> {
        let (incoming_nanogram, payer) = match tx.inbound {
            Inbound::Internal { ref from, value_nanogram, .. } => (value_nanogram, Some(from)),
            Inbound::External | Inbound::None => (0, None),
        };
        let mut outgoing_nanogram = 0;
        let mut fee_nanogram = tx.fee_nanogram;
        for message in &tx.outbound {
            outgoing_nanogram = add_u64(outgoing_nanogram, message.value_nanogram)?;
            fee_nanogram = add_u64(fee_nanogram, message.fee_nanogram)?;
        }
        if tx.phases.is_bounced {
            // The bounce returned the inbound value less its fees, so the account paid only
            // the rest.
            let fee_nanogram =
                add_u64(fee_nanogram, outgoing_nanogram)?.saturating_sub(incoming_nanogram);
            let mut record = self.gram(tx, TxDirection::Incoming, 0, fee_nanogram, payer);
            record.outcome = TxOutcome::Failed;
            return Ok(record);
        }
        let is_outgoing = outgoing_nanogram > incoming_nanogram;
        let (counterparty, body) = match (is_outgoing, tx.outbound.as_slice(), &tx.inbound) {
            (true, [only], _) => (Some(&only.to), Some(&only.body)),
            (true, _, _) => (None, None),
            (false, _, Inbound::Internal { body, .. }) => (payer, Some(body)),
            (false, _, Inbound::External | Inbound::None) => (payer, None),
        };
        let direction = if is_outgoing { TxDirection::Outgoing } else { TxDirection::Incoming };
        let amount_nanogram = u128::from(outgoing_nanogram.abs_diff(incoming_nanogram));
        let mut record = self.gram(tx, direction, amount_nanogram, fee_nanogram, counterparty);
        if let Some(comment) = body.and_then(|body| read_comment(&mut body.parser())) {
            record.reference = Some(clean_reference(&comment));
        }
        Ok(record)
    }

    fn gram(
        &self,
        tx: &Tx,
        direction: TxDirection,
        nanogram: u128,
        fee_nanogram: u64,
        counterparty: Option<&TonAddress>,
    ) -> TxRecord {
        let is_own = counterparty == Some(self.owner);
        let mut record = TxRecord::builder(
            AssetId::Native(CHAIN),
            self.address_id,
            TxId::new(CHAIN, &tx.txid),
            if is_own { TxDirection::SelfTransfer } else { direction },
            Amount::from_base_units(nanogram),
        )
        .fee(Amount::from(fee_nanogram))
        // The provider doesn't say which block, so the tip at detection stands in.
        .confirmed_near(self.tip, Some(i64::from(tx.utime)), self.tip);
        if let Some(counterparty) = counterparty {
            record = record.counterparty(non_bounceable(counterparty));
        }
        record.build()
    }
}

#[cfg(test)]
mod tests {
    use std::slice::from_ref;

    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use jelly_core::{CustomToken, TokenId, test_util::assert_reads_any};
    use serde_json::{Value, json};
    use tonlib_core::cell::{ArcCell, Cell, CellBuilder};
    use tonlib_core::tlb_types::block::msg_address::MsgAddress;
    use tonlib_core::tlb_types::primitives::either::{EitherRef, EitherRefLayout};
    use tonlib_core::tlb_types::tep::jetton::{
        JettonInternalTransferMessage, JettonTransferMessage,
    };
    use tonlib_core::tlb_types::tlb::TLB as _;

    use super::*;
    use crate::client::base64_bytes;
    use crate::fixtures::{address, changed_cells, rows};
    use crate::message::comment_body;
    use crate::tx::{AccountTx, Phases};
    use crate::{boc, client::Position};

    const NATIVE: AssetId = AssetId::Native(CHAIN);
    const USDT: AssetId = AssetId::Token(Token::Listed(TokenId::UsdtJetton));

    /// A V5R1 send of four messages that all bounced. Fees 807689, forwarding 4 * 44446, and
    /// the 349443 sent, less the 104 the returns brought in above their own fees.
    const BOUNCED_SEND_FEE_NANOGRAM: u128 = 1_334_812;

    fn usdt(wallet: &str) -> [JettonWallet; 1] {
        [JettonWallet { token: TokenId::UsdtJetton.into(), address: address(wallet) }]
    }

    fn reader<'a>(owner: &'a TonAddress, jetton_wallets: &'a [JettonWallet]) -> Reader<'a> {
        Reader { address_id: 1, owner, jetton_wallets, tip: 100, sync_utime: 0 }
    }

    fn walk(reader: &Reader<'_>, returns: &mut Returns, rows: &[AccountTx]) -> Vec<TxRecord> {
        let mut records = Vec::new();
        for row in rows {
            let tx = row.read(reader.owner).unwrap();
            records.extend(reader.wallet_tx(&tx, returns).unwrap().records);
        }
        records
    }

    fn fee(record: &TxRecord) -> u128 {
        record.fee.map(Amount::base_units).unwrap()
    }

    fn moved(records: &[TxRecord], asset: AssetId) -> Vec<(TxDirection, u128)> {
        records
            .iter()
            .filter(|record| record.asset == asset)
            .map(|record| (record.direction, record.amount.base_units()))
            .collect()
    }

    fn one(records: Vec<TxRecord>) -> TxRecord {
        let [record] = records.try_into().unwrap();
        record
    }

    #[test]
    fn real_mainnet_history_decodes_from_cells_not_provider_summaries() {
        let owner = address("UQDv2YSmlrlLH3hLNOVxC8FcQf4F9eGNs4vb2zKma4txo6i3");
        let reader = reader(&owner, &[]);
        let rows = rows(include_str!("../tests/fixtures/history.json"));
        let first = rows[0].read(&owner).unwrap();
        let record = one(reader.wallet_tx(&first, &mut Returns::default()).unwrap().records);
        assert_eq!(
            record.txid.value(),
            "8c1e3433389d4957936307a62d43953f07372ea4d962f13579b036e359d61dec"
        );
        assert_eq!(record.amount.base_units(), 1_490_072_745);
        assert_eq!(fee(&record), 3_828_848);
        assert_eq!(record.direction, TxDirection::Outgoing);
        assert_eq!(record.outcome, TxOutcome::Success);
        assert_eq!(record.confirmations, 1);
        assert_eq!(first.previous, rows[1].transaction_id);
        let second = rows[1].read(&owner).unwrap();
        let self_transfer =
            one(reader.wallet_tx(&second, &mut Returns::default()).unwrap().records);
        assert_eq!(self_transfer.direction, TxDirection::SelfTransfer);
        assert_eq!(self_transfer.amount.base_units(), 300_000_000);
    }

    #[test]
    fn a_real_telegram_wallets_payments_and_key_change_are_read() {
        // Newest first: a receipt, a jetton's notice, a relayed send, the key change, a relayed
        // send that deployed the wallet, and the receipt before it.
        let owner = address("UQD4d2pzr-W4jzh1wOd52HrsH7rRagzkSUPC3_jCgMxmKz_L");
        let rows = rows(include_str!("../tests/fixtures/telegram_wallet.json"));
        let records = walk(&reader(&owner, &[]), &mut Returns::default(), &rows);
        // Each relayed send costs what it paid out, less the Gram its relayer attached.
        assert_eq!(
            moved(&records, NATIVE),
            [
                (TxDirection::Incoming, 60_000_000),
                (TxDirection::Incoming, 1),
                (TxDirection::Outgoing, 109_361_330 - 322_605),
                (TxDirection::Outgoing, 0),
                (TxDirection::Outgoing, 100_000_000 - 322_603),
                (TxDirection::Incoming, 210_000_000),
            ]
        );
        assert!(records.iter().all(|record| record.outcome == TxOutcome::Success));
    }

    #[test]
    fn a_bounced_incoming_transfer_reads_as_a_failed_receipt_of_nothing() {
        // On mainnet, a bounceable 86492 nanogram reached an undeployed account, which skipped
        // compute and bounced 19825 back, keeping nothing.
        let row: AccountTx =
            serde_json::from_str(include_str!("../tests/fixtures/bounced.json")).unwrap();
        let owner = address("EQB61bsO2ekfVGrBkk8o8HWqoQkdbht3q2B9VywE4dnv-5Ko");
        let reader = reader(&owner, &[]);
        let tx = row.read(&owner).unwrap();
        let record = one(reader.wallet_tx(&tx, &mut Returns::default()).unwrap().records);
        assert_eq!(
            (record.outcome, record.amount.base_units()),
            (TxOutcome::Failed, 0),
            "expected the bounced deposit to be a failed transfer that credited nothing, but it \
             is a {:?} {:?} of {} nanogram, the bounce fees passed off as a receipt",
            record.outcome,
            record.direction,
            record.amount.base_units()
        );
    }

    #[test]
    fn a_send_whose_only_message_was_skipped_is_a_failed_send_of_nothing() {
        // Mainnet sends of Gram and of USDT that the wallet accepted. Neither was aborted, and the
        // one action of each was skipped.
        for (row, owner, txid, fee_nanogram) in [
            (
                include_str!("../tests/fixtures/skipped_gram.json"),
                "UQD70btWHfH1rH9t0rp_QdNM5ZUt1eLG74KsvM4iXjmckRuf",
                "df50dd7d73235dbae633cb52fc56b58d41d2cb5cbfc79ea0424f3ba457bb3d1f",
                2_713_210,
            ),
            (
                include_str!("../tests/fixtures/skipped_usdt.json"),
                "UQCZtnMuh6LDmnglxhRDX9f4xJSZy8FZRJ4D8mhow9VpqlxW",
                "f2210d1542f44d9c52193adf421a6aa8f2eca23959f08c74330eb7ecff023b0e",
                2_255_794,
            ),
        ] {
            let row: AccountTx = serde_json::from_str(row).unwrap();
            let owner = address(owner);
            let record = one(walk(&reader(&owner, &[]), &mut Returns::default(), from_ref(&row)));
            assert_eq!(record.txid.value(), txid);
            assert_eq!(
                (record.asset, record.direction, record.outcome),
                (NATIVE, TxDirection::Outgoing, TxOutcome::Failed)
            );
            assert_eq!((record.amount, fee(&record)), (Amount::ZERO, fee_nanogram));
        }
    }

    #[test]
    fn an_external_send_of_a_zero_value_message_reads_as_a_success() {
        // A mainnet V5R1 send whose one internal message carries no value.
        let row: AccountTx =
            serde_json::from_str(include_str!("../tests/fixtures/zero_value.json")).unwrap();
        let owner = address("EQCapl10YPW2yGLt62420qxAZUBOxceNaj4PB-EUA8TzpXWj");
        let reader = reader(&owner, &[]);
        let tx = row.read(&owner).unwrap();
        let record = one(reader.wallet_tx(&tx, &mut Returns::default()).unwrap().records);
        assert_eq!(
            record.outcome,
            TxOutcome::Success,
            "expected the delivered zero-value transfer to be a success, but it is {:?}, so its \
             fee of {:?} nanogram is dropped from every total",
            record.outcome,
            record.fee.map(Amount::base_units)
        );
    }

    #[test]
    fn bounced_gram_messages_fail_their_send_and_charge_only_what_was_lost() {
        let owner = address("EQBOipe4nieujUcQ7G642_mvM_0NHoeK91DF6va-OpUKzUMn");
        let reader = reader(&owner, &[]);
        let mut returns = Returns::default();
        let rows = rows(include_str!("../tests/fixtures/native_bounces.json"));
        let record = one(walk(&reader, &mut returns, &rows));
        assert_eq!(
            record.txid.value(),
            "1f1239bd2879b346c70d112910750b11f4d635b2de41db6b23fe5168ecc8806d"
        );
        assert_eq!(
            (record.asset, record.direction, record.outcome),
            (NATIVE, TxDirection::Outgoing, TxOutcome::Failed)
        );
        assert_eq!(record.amount, Amount::ZERO);
        assert_eq!(fee(&record), BOUNCED_SEND_FEE_NANOGRAM);
        assert!(reader.settle(&mut returns).unwrap().is_empty());
    }

    #[test]
    fn a_bounce_read_after_its_send_rewrites_the_send_to_the_same_end() {
        let owner = address("EQBOipe4nieujUcQ7G642_mvM_0NHoeK91DF6va-OpUKzUMn");
        let reader = reader(&owner, &[]);
        let rows = rows(include_str!("../tests/fixtures/native_bounces.json"));
        let mut returns = Returns::default();
        let sent = one(walk(&reader, &mut returns, &rows[4..]));
        assert_eq!(
            (sent.outcome, sent.amount.base_units(), fee(&sent)),
            (TxOutcome::Success, 349_443, 985_473)
        );
        let rewrites = walk(&reader, &mut returns, &rows[..4]);
        assert_eq!(rewrites.len(), 4, "each bounce rewrites the send");
        assert!(rewrites.iter().all(|record| record.txid == sent.txid));
        let last = rewrites.last().unwrap();
        assert_eq!(
            (last.outcome, last.amount, fee(last)),
            (TxOutcome::Failed, Amount::ZERO, BOUNCED_SEND_FEE_NANOGRAM)
        );
    }

    #[test]
    fn only_a_send_within_the_window_waits_for_its_returns() {
        let owner = address("EQBOipe4nieujUcQ7G642_mvM_0NHoeK91DF6va-OpUKzUMn");
        let rows = rows(include_str!("../tests/fixtures/native_bounces.json"));
        let send = rows[4].read(&owner).unwrap();
        for (sync_utime, is_kept) in [
            (send.utime + RETURN_WINDOW_SECONDS, true),
            (send.utime + RETURN_WINDOW_SECONDS + 1, false),
        ] {
            let reader = Reader { sync_utime, ..reader(&owner, &[]) };
            let mut returns = Returns::default();
            reader.wallet_tx(&send, &mut returns).unwrap();
            assert_eq!(returns.sends.len(), usize::from(is_kept), "{sync_utime}");
        }
    }

    #[test]
    fn a_jetton_send_is_charged_net_of_its_excess_and_its_bounce_fails_it() {
        // A V4R2 wallet's USDT history, with a 15.99 USDT transfer its jetton wallet bounced and
        // a delivered 0.75 USDT transfer that returned an excess.
        let owner = address("0:6B0D3FA7A07B0C116C947436FB46CB269C1E9FC4BA113001BF72C060404041A5");
        let wallets = usdt("0:26052FDC85FD7FA37BD4B16827F52FB1575002991943217EAA6FD78B549C3CAD");
        let reader = reader(&owner, &wallets);
        let mut returns = Returns::default();
        let rows = rows(include_str!("../tests/fixtures/usdt_bounce_owner.json"));
        let [bounced, delivered] = walk(&reader, &mut returns, &rows).try_into().unwrap();
        assert_eq!(bounced.asset, USDT);
        assert_eq!((bounced.outcome, bounced.amount), (TxOutcome::Failed, Amount::ZERO));
        // 466266 + 50000000 attached + 105069 forwarding - (49866665 back - 44601).
        assert_eq!(fee(&bounced), 749_271);
        assert_eq!(delivered.asset, USDT);
        assert_eq!(
            (delivered.outcome, delivered.amount.base_units()),
            (TxOutcome::Success, 750_000)
        );
        // 448461 + 50000000 attached + 96357 forwarding - (49455594 excess - 66068).
        assert_eq!(fee(&delivered), 1_155_292);
        assert_eq!(
            delivered.counterparty.as_deref(),
            Some("UQCFJEP4WZ_mpdo0_kMEmsTgvrMHG7K_tWY16pQhKHwoOtFz")
        );
        assert!(reader.settle(&mut returns).unwrap().is_empty());
    }

    #[test]
    fn a_return_read_twice_is_not_counted_twice() {
        let owner = address("0:6B0D3FA7A07B0C116C947436FB46CB269C1E9FC4BA113001BF72C060404041A5");
        let wallets = usdt("0:26052FDC85FD7FA37BD4B16827F52FB1575002991943217EAA6FD78B549C3CAD");
        let reader = reader(&owner, &wallets);
        let rows = rows(include_str!("../tests/fixtures/usdt_bounce_owner.json"));
        let mut returns = Returns::default();
        let first = walk(&reader, &mut returns, &rows);
        let again = walk(&reader, &mut returns, &rows);
        assert_eq!(again, first, "a walk that reads the same history again changes nothing");
        assert!(walk(&reader, &mut returns, from_ref(&rows[2])).is_empty());
        assert!(reader.settle(&mut returns).unwrap().is_empty());
    }

    #[test]
    fn only_the_jetton_wallets_of_registry_masters_count() {
        let owner = address("UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_");
        let reader = reader(&owner, &[]);
        let mut returns = Returns::default();
        let rows = rows(include_str!("../tests/fixtures/usdt_owner.json"));
        let mut records = walk(&reader, &mut returns, &rows);
        records.extend(reader.settle(&mut returns).unwrap());
        assert!(records.iter().all(|record| record.asset == NATIVE));
        assert_eq!(records.len(), 6, "every transaction is a Gram record of its own");
        let notification = records.iter().find(|record| record.amount.base_units() == 1).unwrap();
        assert_eq!(notification.direction, TxDirection::Incoming);
    }

    #[test]
    fn a_jetton_wallet_records_what_arrived_and_nothing_its_owner_sent() {
        let owner = address("UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_");
        let wallets = usdt("EQDg4AjfaxQBVsUFueenkKlHLhhYWrcBvCEzbEgfrT0nxuGC");
        let reader = reader(&owner, &wallets);
        let mut returns = Returns::default();
        let mut records = Vec::new();
        for row in rows(include_str!("../tests/fixtures/usdt_wallet.json")) {
            let tx = row.read(&wallets[0].address).unwrap();
            records.extend(reader.jetton_tx(&tx, &wallets[0], &mut returns).unwrap().records);
        }
        let arrived = one(records);
        assert_eq!((arrived.asset, arrived.direction), (USDT, TxDirection::Incoming));
        assert_eq!(arrived.amount.base_units(), 230_000);
        assert_eq!(
            arrived.txid.value(),
            "a7232eb5272b7a9c9f14d325bdbd307ccb7f1d21562c267949d9cc14cb751321"
        );
        assert_eq!(
            arrived.counterparty.as_deref(),
            Some("UQBe6DtCpJZe8M4t-crMXe93JlEYgSl30S5OUuMSLOfeQa2r")
        );
        assert_eq!(arrived.fee, None);

        let refusing = usdt("0:26052FDC85FD7FA37BD4B16827F52FB1575002991943217EAA6FD78B549C3CAD");
        for row in rows(include_str!("../tests/fixtures/usdt_bounce_wallet.json")) {
            let tx = row.read(&refusing[0].address).unwrap();
            assert!(reader.jetton_tx(&tx, &refusing[0], &mut returns).unwrap().records.is_empty());
        }
    }

    #[test]
    fn a_transfer_the_recipients_wallet_refused_fails_the_send_without_a_refund() {
        // A 500000 USDT transfer whose recipient's jetton wallet bounced the `internal_transfer`.
        let owner = address("0:BABFC7B073E63D5C072463E7E3CF069767847B8937C92AC80086A323E9BF58BA");
        let wallets = usdt("0:5192CD62508B80067FF41E3377DCC99CE4CE831B8723D44B91122605538A051D");
        let reader = reader(&owner, &wallets);
        let mut returns = Returns::default();
        let owner_rows = rows(include_str!("../tests/fixtures/recipient_bounce_owner.json"));
        let sent = one(walk(&reader, &mut returns, &owner_rows));
        assert_eq!((sent.outcome, sent.amount.base_units()), (TxOutcome::Success, 500_000_000_000));
        let mut rewrites = Vec::new();
        for row in rows(include_str!("../tests/fixtures/recipient_bounce_wallet.json")) {
            let tx = row.read(&wallets[0].address).unwrap();
            rewrites.extend(reader.jetton_tx(&tx, &wallets[0], &mut returns).unwrap().records);
        }
        let failed = one(rewrites);
        assert_eq!(failed.txid, sent.txid);
        assert_eq!((failed.outcome, failed.amount), (TxOutcome::Failed, Amount::ZERO));
        assert_eq!(fee(&failed), fee(&sent), "nothing came back, so the attachment is lost");
        assert_eq!(fee(&sent), 300_592_842);
    }

    #[test]
    fn a_zero_amount_jetton_movement_is_never_recorded() {
        let owner = address("UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_");
        let wallets = usdt("EQDg4AjfaxQBVsUFueenkKlHLhhYWrcBvCEzbEgfrT0nxuGC");
        let reader = reader(&owner, &wallets);
        let wallet_rows = rows(include_str!("../tests/fixtures/usdt_wallet.json"));
        let mut tx = wallet_rows[2].read(&wallets[0].address).unwrap();
        let empty = JettonInternalTransferMessage {
            query_id: 1,
            amount: 0u32.into(),
            from_address: address("UQBe6DtCpJZe8M4t-crMXe93JlEYgSl30S5OUuMSLOfeQa2r")
                .to_msg_address(),
            response_address: MsgAddress::NONE,
            fwd_amount: 0u32.into(),
            either_forward_payload: EitherRef {
                value: Cell::default().to_arc(),
                layout: EitherRefLayout::ToCell,
            },
        };
        if let Inbound::Internal { ref mut body, .. } = tx.inbound {
            *body = empty.to_cell().unwrap().to_arc();
        }
        assert!(
            reader.jetton_tx(&tx, &wallets[0], &mut Returns::default()).unwrap().records.is_empty()
        );

        let owner_rows = rows(include_str!("../tests/fixtures/usdt_owner.json"));
        let mut send = owner_rows[3].read(&owner).unwrap();
        let nothing = JettonTransferMessage {
            query_id: 1,
            amount: 0u32.into(),
            destination: owner.to_msg_address(),
            response_destination: owner.to_msg_address(),
            custom_payload: None,
            forward_ton_amount: 1u32.into(),
            forward_payload: EitherRef {
                value: Cell::default().to_arc(),
                layout: EitherRefLayout::ToCell,
            },
        };
        send.outbound[0].body = nothing.to_cell().unwrap().to_arc();
        let record = one(reader.wallet_tx(&send, &mut Returns::default()).unwrap().records);
        assert_eq!((record.asset, record.amount.base_units()), (NATIVE, 100_000_000));
    }

    #[test]
    fn a_return_whose_send_would_be_a_window_older_settles_as_a_receipt() {
        let owner = address("UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_");
        let wallets = usdt("EQDg4AjfaxQBVsUFueenkKlHLhhYWrcBvCEzbEgfrT0nxuGC");
        let reader = reader(&owner, &wallets);
        let rows = rows(include_str!("../tests/fixtures/usdt_owner.json"));
        let mut returns = Returns::default();
        let excess = rows[0].read(&owner).unwrap();
        assert!(reader.wallet_tx(&excess, &mut returns).unwrap().records.is_empty());
        let mut funding = rows[4].read(&owner).unwrap();
        funding.utime = excess.utime - RETURN_WINDOW_SECONDS - 1;
        let [receipt, _] =
            reader.wallet_tx(&funding, &mut returns).unwrap().records.try_into().unwrap();
        assert_eq!(
            (receipt.txid.value(), receipt.direction),
            (excess.txid.as_str(), TxDirection::Incoming)
        );
        assert_eq!(receipt.amount.base_units(), 96_947_968);
    }

    #[test]
    fn a_bounce_read_before_its_send_is_not_given_to_an_older_send_to_the_same_contract() {
        let owner = address("EQBOipe4nieujUcQ7G642_mvM_0NHoeK91DF6va-OpUKzUMn");
        let reader = reader(&owner, &[]);
        let rows = rows(include_str!("../tests/fixtures/native_bounces.json"));
        let mut returns = Returns::default();
        let mut delivered = rows[4].read(&owner).unwrap();
        delivered.txid = String::from("delivered");
        delivered.lt -= 1;
        reader.wallet_tx(&delivered, &mut returns).unwrap();

        returns.hold();
        let bounced = one(walk(&reader, &mut returns, &rows));
        assert_eq!(bounced.outcome, TxOutcome::Failed);
        assert!(reader.claim(&mut returns, 0).unwrap().records.is_empty());
    }

    #[test]
    fn a_relayers_gram_pays_for_the_request_and_only_the_rest_is_income() {
        let row: AccountTx =
            serde_json::from_str(include_str!("../tests/fixtures/usdt_relayed.json")).unwrap();
        let owner = address("0:E4632B5999E921B3962BE294EF5D67B2689FCD55C278159C94761F379BD5FC0A");
        let wallets = usdt("0:B52D3F2201702A84D2B99428551CAE27B6F75D9C767D6C53DEE07C0EEB7AAC36");
        let relayer = address("0:e065d735fc349ad0d8674033798b99af76f8dce671a9c49d4fe9164e644a6a52");
        let tx = row.read(&owner).unwrap();
        let Reading { records, retractions } =
            reader(&owner, &wallets).wallet_tx(&tx, &mut Returns::default()).unwrap();
        // 180 USDT and 0.003152 USDT.
        assert_eq!(moved(&records, USDT), [(TxDirection::Outgoing, 180_003_152)]);
        let [sent, income] = records.try_into().unwrap();
        assert_eq!((sent.asset, fee(&sent)), (USDT, 0));
        // 102748738 brought - 102000000 attached - 163381 forwarding - 485354.
        assert_eq!((income.asset, income.amount.base_units(), fee(&income)), (NATIVE, 100_003, 0));
        assert_eq!(income.counterparty, Some(non_bounceable(&relayer)));
        assert!(retractions.is_empty());
    }

    #[test]
    fn bug_gram_forwarded_with_a_jetton_reads_as_a_receipt() {
        // A mainnet V4R2 wallet's swap of Gram for USDT.
        let row: AccountTx =
            serde_json::from_str(include_str!("../tests/fixtures/usdt_with_gram.json")).unwrap();
        let owner = address("0:21089811F82BCFFA7785C16B4228DA7F47CBB328A2241E1488516C4BD10BB1F9");
        let wallets = usdt("0:49D53A2F81D11FC5D72B2A9D3BC467E025CC0CC8994FF3C6C55B4D2180290322");
        let tx = row.read(&owner).unwrap();
        let Reading { records, retractions } =
            reader(&owner, &wallets).wallet_tx(&tx, &mut Returns::default()).unwrap();
        assert_eq!(
            moved(&records, NATIVE),
            [(TxDirection::Incoming, 208_135_332)],
            "the Gram that arrived is in no record: {records:?}"
        );
        assert!(retractions.is_empty(), "the receipt is taken back");
    }

    #[test]
    fn bug_every_excess_of_a_jetton_send_lowers_its_fee_and_none_is_a_receipt() {
        // A mainnet V5R1 wallet's swap of 0.25 USDT, with an excess from each of four contracts.
        let owner = address("0:51C4988C6EAD3F34886D67BE0B7BA6B6E6977AD2C660A91F02F30AEA8E64C99C");
        let wallets = usdt("0:8CB770CB3F4E5CCA4ACFEC4472202BCF5CAF0DA48955CBAD9C75C16F1A8DAC56");
        let reader = reader(&owner, &wallets);
        let mut returns = Returns::default();
        let rows = rows(include_str!("../tests/fixtures/usdt_swap_excesses.json"));
        let sent = one(walk(&reader, &mut returns, &rows));
        assert_eq!((sent.asset, sent.amount.base_units()), (USDT, 250_000));
        let receipts = moved(&reader.settle(&mut returns).unwrap(), NATIVE);
        assert!(receipts.is_empty(), "excesses of the send pass for money received: {receipts:?}");
        // 955983 + 365000000 attached + 263425 forwarding - (352477256 back - 4 * 51868).
        assert_eq!(fee(&sent), 13_949_624);
    }

    fn received(lt: u64, from: &TonAddress, value_nanogram: u64, bounced: Option<Cell>) -> Tx {
        let is_bounced = bounced.is_some();
        let body = bounced.unwrap_or_default().to_arc();
        Tx {
            lt,
            previous: Position { lt: 0, hash: [0; 32] },
            utime: 1,
            txid: format!("tx {lt}"),
            fee_nanogram: 0,
            inbound: Inbound::Internal { from: from.clone(), value_nanogram, is_bounced, body },
            outbound: Vec::new(),
            phases: Phases::default(),
        }
    }

    #[test]
    fn bug_a_message_that_carries_nothing_leaves_no_record() {
        let owner = TonAddress::new(0, [1; 32].into());
        let stranger = TonAddress::new(0, [2; 32].into());
        let reader = reader(&owner, &[]);
        let read = |value_nanogram| {
            let tx = received(1, &stranger, value_nanogram, None);
            reader.wallet_tx(&tx, &mut Returns::default()).unwrap()
        };
        let nothing = read(0);
        assert!(nothing.records.is_empty(), "{nothing:?}");
        // An earlier release recorded it.
        assert_eq!(nothing.retractions[0].txid.value(), "tx 1");
        assert_eq!(moved(&read(1).records, NATIVE), [(TxDirection::Incoming, 1)]);
    }

    #[test]
    fn bug_a_transfer_returned_in_the_newer_bounce_format_fails_its_send() {
        let owner = TonAddress::new(0, [1; 32].into());
        let wallet = TonAddress::new(0, [2; 32].into());
        let wallets = [JettonWallet { token: TokenId::UsdtJetton.into(), address: wallet.clone() }];
        let reader = reader(&owner, &wallets);
        let mut body = CellBuilder::new();
        body.store_u32(32, TRANSFER).unwrap().store_u64(64, 7).unwrap();
        body.store_coins(&5_000_000u32.into()).unwrap().store_address(&wallet).unwrap();
        let body = body.build().unwrap();
        let sent = Tx {
            inbound: Inbound::External,
            outbound: vec![Outbound {
                to: wallet.clone(),
                value_nanogram: 50_000_000,
                fee_nanogram: 0,
                is_bounceable: true,
                body: body.clone().to_arc(),
            }],
            ..received(1, &owner, 0, None)
        };
        let mut bounce = CellBuilder::new();
        bounce.store_u32(32, 0xffff_fffe).unwrap().store_child(body).unwrap();
        let bounce = received(2, &wallet, 49_000_000, Some(bounce.build().unwrap()));
        let mut returns = Returns::default();
        let sent = one(reader.wallet_tx(&sent, &mut returns).unwrap().records);
        assert_eq!((sent.outcome, sent.amount.base_units()), (TxOutcome::Success, 5_000_000));
        let returned = reader.wallet_tx(&bounce, &mut returns).unwrap();
        assert_eq!(returned.retractions[0].txid.value(), "tx 2", "it is no receipt of Gram");
        let failed = one(returned.records);
        assert_eq!(failed.txid.value(), "tx 1");
        assert_eq!((failed.outcome, failed.amount.base_units()), (TxOutcome::Failed, 0));
        assert_eq!(fee(&failed), 1_000_000);
    }

    #[test]
    fn bug_burned_jettons_read_as_jettons_that_left() {
        // A mainnet V4R2 wallet burns 15.410122693 tsTON, TEP-74's `burn#595f07bc`, to unstake.
        let row: AccountTx =
            serde_json::from_str(include_str!("../tests/fixtures/jetton_burn.json")).unwrap();
        let owner = address("0:5FAA6E7B17FBF2A33C0897C1B3908775101B74467AFA4C42EF86419AA0D9A378");
        let master = "EQC98_qAmNEptUtPc7W6xdHh_ZHrBUFpw5Ft_IzNU20QAJav";
        let token = Token::Custom(CustomToken::new(CHAIN, master, 9).unwrap());
        let wallet = address("0:666EADB51397629A9C1699F0C436EDEF3C9ECF0975042869A33AA3D2657BA229");
        let wallets = [JettonWallet { token, address: wallet }];
        let records = walk(&reader(&owner, &wallets), &mut Returns::default(), from_ref(&row));
        assert_eq!(
            moved(&records, AssetId::Token(token)),
            [(TxDirection::Outgoing, 15_410_122_693)],
            "the tsTON that left is in no record: {records:?}"
        );
    }

    #[test]
    fn bug_income_is_never_credited_to_a_contract_the_wallet_paid() {
        // A relayer brings a mainnet V5R1 wallet 0.08 Gram, and it passes 0.05 on to a contract.
        let row: AccountTx =
            serde_json::from_str(include_str!("../tests/fixtures/relayed_call.json")).unwrap();
        let owner = address("0:0D1B641EA702768F1C9F6C8B07AD3D32CCED70F00B9539B1523744EFCA3170E7");
        let relayer = address("0:F59582F8571BC8F9629DBCEF46D7A5D8E787A777831CF1A028431CEB0BEE0B38");
        let record = one(walk(&reader(&owner, &[]), &mut Returns::default(), from_ref(&row)));
        assert_eq!((record.asset, record.direction), (NATIVE, TxDirection::Incoming));
        assert_eq!((record.amount.base_units(), fee(&record)), (30_000_000, 460_336));
        assert_eq!(record.counterparty, Some(non_bounceable(&relayer)));
    }

    /// The first of the two USDT payments was sent with "test comment".
    #[test]
    fn a_payment_carries_its_comment_or_says_that_it_has_none() {
        let owner = address("UQCh41gQP1A4I0lnAn6yAfitDAIYpXG6UFIXqeSz1TVxNOJ_");
        let wallets = usdt("EQDg4AjfaxQBVsUFueenkKlHLhhYWrcBvCEzbEgfrT0nxuGC");
        let reader = reader(&owner, &wallets);
        let references = |records: &[TxRecord]| -> Vec<Option<String>> {
            records.iter().map(|record| record.reference.clone()).collect()
        };
        let text = |text: &str| Some(text.to_owned());
        let rows_of_owner = rows(include_str!("../tests/fixtures/usdt_owner.json"));
        let sent = walk(&reader, &mut Returns::default(), &rows_of_owner);
        let sent: Vec<TxRecord> = sent.into_iter().filter(|record| record.asset == USDT).collect();
        assert_eq!(references(&sent), [text("test comment"), text("")]);

        // The jetton wallet of the recipient reads what that payment sent it.
        let rows_of_wallet = rows(include_str!("../tests/fixtures/usdt_wallet.json"));
        let mut payment = rows_of_wallet[0].read(&wallets[0].address).unwrap();
        let arrival = payment.outbound.remove(0);
        payment.inbound = Inbound::Internal {
            from: wallets[0].address.clone(),
            value_nanogram: arrival.value_nanogram,
            is_bounced: false,
            body: arrival.body,
        };
        let recipient = address("EQAU3o5-Sp1MYRpw3U7b_wmARxqI49LxiFhEoVCxpUKjTdgh");
        let reader = Reader { owner: &recipient, ..reader };
        let arrived = reader.jetton_tx(&payment, &wallets[0], &mut Returns::default()).unwrap();
        assert_eq!(references(&arrived.records), [text("test comment")]);

        let mut funding = rows_of_owner[4].read(&owner).unwrap();
        let encrypted = {
            let mut body = CellBuilder::new();
            body.store_u32(32, 0x2167_da4b).unwrap().store_slice(&[7; 64]).unwrap();
            body.build().unwrap()
        };
        let long = "\u{1f600}".repeat(256);
        for (sent, expected) in [
            (comment_body(None).unwrap(), ""),
            (comment_body(Some("deposit 42")).unwrap(), "deposit 42"),
            (comment_body(Some(&long)).unwrap(), long.as_str()),
            (encrypted, "Encrypted comment"),
        ] {
            if let Inbound::Internal { ref mut body, .. } = funding.inbound {
                *body = sent.to_arc();
            }
            let reader = Reader { owner: &owner, ..reader };
            let received =
                one(reader.wallet_tx(&funding, &mut Returns::default()).unwrap().records);
            assert_eq!(references(&[received]), [text(expected)]);
        }
    }

    /// A node writes the cells, and names their hash, their time, and their owner itself.
    fn read_as_stated(cell: &ArcCell) -> Option<()> {
        let mut parser = cell.parser();
        parser.load_u8(4).ok()?;
        let owner = TonAddress::new(0, parser.load_tonhash().ok()?);
        let lt = parser.load_u64(64).ok()?;
        parser.load_tonhash().ok()?;
        parser.load_u64(64).ok()?;
        let utime = parser.load_u32(32).ok()?;
        let boc = cell.to_boc(false).expect("the cell serializes");
        let row: AccountTx = serde_json::from_value(json!({
            "utime": utime,
            "data": STANDARD.encode(boc),
            "transaction_id": {
                "lt": lt.to_string(),
                "hash": STANDARD.encode(Cell::cell_hash(cell).as_slice()),
            },
        }))
        .expect("the row has its fields");
        let tx = row.read(&owner).ok()?;
        let sender =
            if let Inbound::Internal { ref from, .. } = tx.inbound { Some(from) } else { None };
        let addresses = tx.outbound.iter().map(|sent| &sent.to).chain(sender);
        let token = Token::from(TokenId::UsdtJetton);
        let wallets: Vec<JettonWallet> =
            addresses.map(|address| JettonWallet { token, address: address.clone() }).collect();
        for wallets in [&[], wallets.as_slice()] {
            let reader = reader(&owner, wallets);
            let mut returns = Returns::default();
            returns.hold();
            let _ = reader.wallet_tx(&tx, &mut returns);
            for wallet in wallets {
                let _ = reader.jetton_tx(&tx, wallet, &mut returns);
            }
            let _ = reader.claim(&mut returns, 0);
            let _ = reader.expire(0, &mut returns);
            let _ = reader.settle(&mut returns);
        }
        Some(())
    }

    #[test]
    fn a_changed_transaction_is_read_or_refused_but_never_panics() {
        let recordings = [
            include_str!("../tests/fixtures/added_wallet.json"),
            include_str!("../tests/fixtures/history.json"),
            include_str!("../tests/fixtures/native_bounces.json"),
            include_str!("../tests/fixtures/recipient_bounce_wallet.json"),
            include_str!("../tests/fixtures/telegram_wallet.json"),
            include_str!("../tests/fixtures/usdt_bounce_owner.json"),
            include_str!("../tests/fixtures/usdt_owner.json"),
            include_str!("../tests/fixtures/usdt_swap_excesses.json"),
            include_str!("../tests/fixtures/usdt_wallet.json"),
        ];
        let cells: Vec<ArcCell> = recordings
            .into_iter()
            .flat_map(|text| serde_json::from_str::<Vec<Value>>(text).unwrap())
            .map(|row| boc::root(&base64_bytes(row["data"].as_str().unwrap()).unwrap()).unwrap())
            .collect();
        assert!(cells.iter().all(|cell| read_as_stated(cell).is_some()), "each reads unchanged");
        assert_reads_any(2_048, changed_cells(cells), |cell| {
            let _ = read_as_stated(&cell);
        });
    }
}
