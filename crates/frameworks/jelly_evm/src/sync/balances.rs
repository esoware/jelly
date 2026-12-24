use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::time::Duration;

use alloy::primitives::U256;
use jelly_core::{Amount, BalanceUpdate, Clock, Deadline, WalletEvent};

use super::indexed::Indexed;
use super::sends::{Credit, Spend};
use super::{Carried, PassInputs, TARGET};
use crate::client::BalanceRead;
use crate::cursor::ScanCursor;
use crate::error::EvmError;
use crate::units;
use crate::watched::Watched;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Explained {
    /// Wei the address's own sends took out since the last judged balance, fees
    /// included.
    Spent(u128),
    /// Something accounts for the change without saying how much.
    Wholly,
    /// A later pass judges the change against the last judged balance.
    Deferred,
}

impl Explained {
    fn plus(self, other: Self) -> Self {
        match (self, other) {
            (Self::Deferred, _) | (_, Self::Deferred) => Self::Deferred,
            (Self::Wholly, _) | (_, Self::Wholly) => Self::Wholly,
            (Self::Spent(left), Self::Spent(right)) => {
                left.checked_add(right).map_or(Self::Wholly, Self::Spent)
            }
        }
    }
}

/// A node that gives a balance can lag the one that gave the receipt, so a credit waits this long
/// for the balance to show it.
const CREDIT_WINDOW: Duration = Duration::from_secs(120);

/// How long the last judged balance outweighs reads that look older than it. A node that lags
/// catches up in that time. If none does, the judged height or nonce was the wrong one.
const OUTDATED_WINDOW: Duration = Duration::from_secs(600);

/// Coin on its way from another of the wallet's addresses, which no balance has shown yet.
#[derive(Debug)]
pub(super) struct Expected {
    wei: u128,
    until: Deadline,
}

pub(super) fn expect_credits(
    expected: &mut HashMap<i64, Expected>,
    credits: &[Credit],
    clock: &dyn Clock,
) {
    expected.retain(|_, credit| !credit.until.is_expired(clock));
    for credit in credits {
        let until = clock.deadline_in(CREDIT_WINDOW);
        let slot = expected.entry(credit.address_id).or_insert(Expected { wei: 0, until });
        slot.wei = slot.wei.saturating_add(credit.wei);
        slot.until = until;
    }
}

/// A nonce whose sends lack a receipt defers the judgment, because the balance already reflects a
/// spend no node has priced.
///
/// A nonce this wallet never sent explains nothing, so a payment out from elsewhere is still
/// recorded.
fn spent_between(spends: &[Spend], address_id: i64, nonces: Range<u64>) -> Explained {
    let mut by_nonce: BTreeMap<u64, Option<Explained>> = BTreeMap::new();
    for spend in spends {
        if spend.address_id != address_id || !nonces.contains(&spend.nonce) {
            continue;
        }
        let slot = by_nonce.entry(spend.nonce).or_default();
        if spend.spent.is_some() {
            *slot = spend.spent;
        }
    }
    by_nonce
        .into_values()
        .fold(Explained::Spent(0), |total, spent| total.plus(spent.unwrap_or(Explained::Deferred)))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Sheet {
    pub(super) native: Option<u128>,
    /// In registry order.
    pub(super) tokens: Vec<Option<u128>>,
    pub(super) nonce: Option<u64>,
}

impl Sheet {
    pub(super) fn is_unused(&self) -> bool {
        self.nonce == Some(0)
            && self.native == Some(0)
            && self.tokens.iter().all(|balance| *balance == Some(0))
    }
}

#[derive(Debug)]
pub(super) struct Sheets {
    /// In watch order.
    pub(super) rows: Vec<Sheet>,
    /// The height no sheet is newer than.
    pub(super) height: u64,
}

pub(super) async fn read_sheets(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
) -> Result<Sheets, EvmError> {
    let table = inputs.tokens.all();
    let mut reads = Vec::with_capacity(watched.len() * (table.len() + 2));
    for entry in watched {
        reads.push(BalanceRead::Native { owner: entry.owner });
        for token in table {
            reads.push(BalanceRead::Token { owner: entry.owner, token: *token });
        }
        reads.push(BalanceRead::Nonce { owner: entry.owner });
    }
    let (answers, height) = inputs.client.balances(&reads).await?;
    let mut answers = answers.into_iter();
    let mut next = || answers.next().expect("the balance read answers every read");
    let rows = watched
        .iter()
        .map(|_| Sheet {
            native: narrowed(next(), |word| units::to_u128("native balance", word)),
            tokens: table
                .iter()
                .map(|_| narrowed(next(), |word| units::to_u128("token balance", word)))
                .collect(),
            nonce: narrowed(next(), |word| units::to_u64("account nonce", word)),
        })
        .collect();
    Ok(Sheets { rows, height })
}

/// A contract can answer any word, so one too wide leaves the entry unknown instead of
/// failing the pass.
fn narrowed<T>(word: Option<U256>, narrow: impl FnOnce(U256) -> Result<T, EvmError>) -> Option<T> {
    narrow(word?)
        .inspect_err(|error| {
            tracing::warn!(target: TARGET, %error, "a balance read answer is left unknown");
        })
        .ok()
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Unexplained {
    pub(super) entry: Watched,
    pub(super) previous: u128,
    pub(super) current: u128,
    /// No higher than the block `previous` was first judged at.
    pub(super) since: u64,
}

/// Whether `sheet` comes from a node behind the one that gave the last judged balance.
fn is_outdated(
    cursor: &ScanCursor,
    sheet: &Sheet,
    height: u64,
    outdated_until: &mut Option<Deadline>,
    clock: &dyn Clock,
) -> bool {
    let looks_older = cursor.native_since.is_some_and(|since| height < since)
        || cursor.native_nonce.zip(sheet.nonce).is_some_and(|(judged, now)| now < judged);
    if !looks_older {
        *outdated_until = None;
        return false;
    }
    let until = outdated_until.get_or_insert_with(|| clock.deadline_in(OUTDATED_WINDOW));
    !until.is_expired(clock)
}

/// Receipts and balances may come from different nodes, so a send counts against the
/// first balance whose nonce shows it mined, not the pass that first saw its receipt.
///
/// An outdated sheet isn't reported either, because it can show coin the address has since sent.
pub(super) fn judge_balances(
    inputs: &PassInputs<'_>,
    watched: &[Watched],
    sheets: &Sheets,
    cursors: &mut BTreeMap<i64, ScanCursor>,
    spends: &[Spend],
    carried: &mut Carried,
    indexed: &Indexed,
) -> Vec<Unexplained> {
    let table = inputs.tokens.all();
    let native_asset = inputs.params.native();
    let Carried { expected, outdated_until, .. } = carried;
    let mut unexplained = Vec::new();

    for (entry, sheet) in watched.iter().zip(&sheets.rows) {
        let cursor = cursors.entry(entry.address_id).or_default();
        let until = outdated_until.entry(entry.address_id).or_default();
        if is_outdated(cursor, sheet, sheets.height, until, inputs.clock) {
            continue;
        }
        if let Some(balance) = sheet.native {
            inputs.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
                address_id: entry.address_id,
                asset: native_asset,
                balance: Amount::from_base_units(balance),
            }));
            let nonce = sheet.nonce;
            let own = match (cursor.native_nonce, nonce) {
                (_, None) => Explained::Deferred,
                // With no judged nonce there's nothing to net against.
                (None, Some(_)) => Explained::Wholly,
                // A judged nonce above this one was wrong, and says nothing of the sends below it.
                (Some(judged), Some(now)) => spent_between(spends, entry.address_id, judged..now),
            };
            let mut explanation = indexed
                .explanations
                .get(&entry.address_id)
                .map_or(own, |indexed| own.plus(*indexed));
            if let Some(previous) = cursor.native_balance
                && let Explained::Spent(spent) = explanation
                && let Some(unspent) = balance.checked_add(spent)
            {
                let credit = expected.get(&entry.address_id);
                let due = previous.saturating_add(credit.map_or(0, |credit| credit.wei));
                if credit.is_some() && unspent < due {
                    explanation = Explained::Deferred;
                } else if unspent != due {
                    unexplained.push(Unexplained {
                        entry: *entry,
                        previous: due,
                        current: unspent,
                        since: cursor.native_since.unwrap_or(0),
                    });
                }
            }
            if explanation != Explained::Deferred {
                expected.remove(&entry.address_id);
                if cursor.native_balance != Some(balance)
                    || cursor.native_since.is_some_and(|since| sheets.height < since)
                {
                    // The pass stamps it again.
                    cursor.native_since = None;
                }
                cursor.native_balance = Some(balance);
                cursor.native_nonce = nonce;
                if let Some(txids) = indexed.new_txids.get(&entry.address_id) {
                    cursor.judged_txids.clone_from(txids);
                }
            }
        }
        for (token, slot) in table.iter().zip(sheet.tokens.iter().copied()) {
            let Some(balance) = slot else { continue };
            inputs.events.try_emit(WalletEvent::BalanceChanged(BalanceUpdate {
                address_id: entry.address_id,
                asset: token.asset(),
                balance: Amount::from_base_units(balance),
            }));
        }
    }
    unexplained
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explanations_add_up_and_a_deferred_one_stays_deferred_whatever_else_explains_it() {
        assert_eq!(Explained::Spent(1).plus(Explained::Spent(2)), Explained::Spent(3));
        assert_eq!(Explained::Spent(u128::MAX).plus(Explained::Spent(1)), Explained::Wholly);
        assert_eq!(Explained::Spent(1).plus(Explained::Wholly), Explained::Wholly);
        for other in [Explained::Spent(5), Explained::Wholly, Explained::Deferred] {
            assert_eq!(Explained::Deferred.plus(other), Explained::Deferred, "{other:?}");
            assert_eq!(other.plus(Explained::Deferred), Explained::Deferred, "{other:?}");
        }
    }

    #[test]
    fn a_balance_is_explained_by_the_sends_its_nonce_newly_holds() {
        let spend = |nonce, spent| Spend { address_id: 7, nonce, spent };
        let spends = [
            spend(4, Some(Explained::Spent(10))),
            spend(5, None),
            spend(5, Some(Explained::Spent(20))),
            spend(6, None),
            Spend { address_id: 8, nonce: 5, spent: Some(Explained::Spent(99)) },
        ];
        assert_eq!(spent_between(&spends, 7, 4..6), Explained::Spent(30));
        assert_eq!(spent_between(&spends, 7, 5..6), Explained::Spent(20), "one send per nonce");
        assert_eq!(
            spent_between(&spends, 7, 4..7),
            Explained::Deferred,
            "a mined send no receipt has answered for"
        );
        assert_eq!(spent_between(&spends, 7, 7..9), Explained::Spent(0), "sent from elsewhere");
        assert_eq!(spent_between(&spends, 7, 6..6), Explained::Spent(0), "nothing newly mined");
    }
}
