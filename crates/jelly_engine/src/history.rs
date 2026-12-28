use std::collections::BTreeMap;
use std::collections::btree_map::Entry as Slot;

use jelly_core::{
    Amount, AssetId, ChainId, ChainTable, CoreError, TxCall, TxDetection, TxDirection, TxId,
    TxOutcome, confirmations,
};
use jelly_store::{PageCursor, StoreError, TxFilter, TxGroup, TxGroupFilter, TxMember, TxRow};
use serde::{Deserialize, Serialize};

use crate::WalletEngine;
use crate::contact::trimmed_note;
use crate::party::KnownParty;

/// Naming an address lists its own share of each transaction. Naming none lists each
/// transaction once, as the wallet's addresses together saw it.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TxQuery {
    /// `None` lists every chain the wallet has switched on.
    pub chain: Option<ChainId>,
    pub asset: Option<AssetId>,
    pub address_id: Option<i64>,
    pub txid: Option<String>,
    pub direction: Option<TxDirection>,
    /// Any part of a txid or a counterparty's address, or a whole address in any spelling its
    /// chain reads.
    pub search: Option<String>,
    pub cursor: Option<String>,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TxEntry {
    pub txid: String,
    pub asset: AssetId,
    /// Addresses whose own share is outgoing or a self-transfer.
    pub sender_ids: Vec<i64>,
    pub receiver_ids: Vec<i64>,
    pub direction: TxDirection,
    pub outcome: TxOutcome,
    /// Outgoing is what reached others, without the fee. Incoming is what reached the
    /// wallet's addresses. A self-transfer is what moved between them, or what came back
    /// when it all returned to one address.
    pub amount: Amount,
    pub fee: Option<Amount>,
    /// Paid besides the fee, in the native asset, to open token accounts the transfer
    /// needed. `None` when zero.
    pub rent: Option<Amount>,
    /// For a self-transfer, the address it went to.
    pub counterparty: Option<String>,
    /// Whose address `counterparty` is.
    pub party: Option<KnownParty>,
    /// Another address that the sender of an incoming payment can be taken for, so it may be a trap
    /// for whoever copies it from the history.
    pub lookalike_of: Option<String>,
    /// The parent txid of a child-pays-for-parent bump.
    pub pays_for: Option<String>,
    /// The txid of the pending transaction it was sent to take the place of. While neither has
    /// confirmed, a list shows only this one.
    pub replaced_txid: Option<String>,
    /// It pays nobody in place of that one.
    pub is_cancel: bool,
    /// The comment or destination tag it carries, as plain text. Empty for none. `None` when nobody
    /// looked, and for a link from an address that this wallet never paid.
    pub reference: Option<String>,
    /// What the user wrote about it.
    pub note: Option<String>,
    /// Set for a call that lets another address move tokens, or no longer does.
    pub call: Option<TxCall>,
    pub height: Option<u64>,
    /// The block's time, or the first sighting's while unmined.
    pub timestamp_unix_secs: Option<i64>,
    pub confirmations: u32,
    pub detection: TxDetection,
    /// A payment of the wallet that no server has shown for a while, so it may never have gone out.
    pub is_unseen: bool,
    /// [`WalletEngine::resend_tx`] can offer an unseen one again.
    pub can_resend: bool,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TxPage {
    pub rows: Vec<TxEntry>,
    pub next_cursor: Option<String>,
}

impl WalletEngine {
    /// Newest first, but for pending sends, which all come before the first page.
    pub async fn list_txs(&self, query: TxQuery) -> Result<TxPage, CoreError> {
        let session = self.require_session().await?;
        let cursor = query
            .cursor
            .as_deref()
            .map(|token| {
                PageCursor::parse(token).ok_or_else(|| {
                    CoreError::invalid_input("Could not read this history page. Reload the list.")
                })
            })
            .transpose()?;
        let wallet_id = session.wallet_id();
        let search =
            query.search.and_then(|text| search_text(self.inner.table, query.chain, &text));
        let (entries, next_cursor) = if let Some(address_id) = query.address_id {
            let filter = TxFilter {
                wallet_id,
                chain: query.chain,
                asset: query.asset,
                address_id: Some(address_id),
                txid: query.txid,
                direction: query.direction,
                search,
                cursor,
            };
            let page = self.inner.store.list_txs(filter).await?;
            let entries: Vec<Entry> =
                page.rows.into_iter().map(|row| Entry::Row(Box::new(row))).collect();
            (entries, page.next_cursor)
        } else {
            let filter = TxGroupFilter {
                wallet_id,
                chain: query.chain,
                asset: query.asset,
                txid: query.txid,
                direction: query.direction,
                search,
                cursor,
            };
            let page = self.inner.store.list_tx_groups(filter).await?;
            let entries: Vec<Entry> = page.groups.into_iter().map(Entry::Group).collect();
            (entries, page.next_cursor)
        };
        let mut tips = self.inner.chains.status.tips();
        // The board has no heights until the adapters are built, so a read before then
        // counts from the stored ones.
        let is_mined_without_tip = entries.iter().any(|entry| {
            let lead = entry.lead();
            lead.height.is_some() && !tips.contains_key(&lead.chain)
        });
        if is_mined_without_tip {
            for state in self.inner.store.list_chain_states(wallet_id).await? {
                if let Some(height) = state.tip_height {
                    tips.entry(state.chain).or_insert(height);
                }
            }
        }
        let mut rows = entries
            .into_iter()
            .map(|entry| entry.into_entry(&tips))
            .collect::<Result<Vec<_>, _>>()?;
        self.name_parties(wallet_id, &mut rows).await?;
        self.mark_unseen(&mut rows);
        Ok(TxPage { rows, next_cursor: next_cursor.map(PageCursor::token) })
    }

    async fn name_parties(&self, wallet_id: i64, rows: &mut [TxEntry]) -> Result<(), CoreError> {
        let parties = self.parties(wallet_id).await?;
        let mut originals = BTreeMap::new();
        for entry in rows {
            let is_incoming = entry.direction == TxDirection::Incoming;
            let chain = entry.asset.chain();
            let Some(address) = entry.counterparty.clone() else {
                if is_incoming {
                    entry.reference = entry.reference.take().filter(|text| !has_link(text));
                }
                continue;
            };
            // The reference of an incoming payment is for the wallet.
            let reference = entry.reference.as_deref().filter(|_| !is_incoming);
            entry.party = parties.known(chain, &address, reference);
            if !is_incoming {
                continue;
            }
            if entry.reference.as_deref().is_some_and(has_link)
                && !parties.has_sent_to(chain, &address).await?
            {
                entry.reference = None;
            }
            let original = match originals.entry((chain, address)) {
                Slot::Occupied(known) => known.into_mut(),
                Slot::Vacant(open) => {
                    let original = parties.original_of(chain, &open.key().1, false).await?;
                    open.insert(original.map(|original| original.address))
                }
            };
            entry.lookalike_of.clone_from(original);
        }
        Ok(())
    }

    /// `None` or an empty text takes the note away.
    pub async fn set_tx_note(&self, txid: TxId, note: Option<&str>) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        Ok(self.inner.store.set_tx_note(session.wallet_id(), txid, trimmed_note(note)).await?)
    }
}

/// A whole address is looked for as history spells it.
fn search_text(table: &ChainTable, chain: Option<ChainId>, text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let listed = chain.and_then(|chain| {
        let address = table.payment_request(chain, text).ok()?.address;
        Some(table.entry(chain).listed_spelling(&address))
    });
    Some(listed.unwrap_or_else(|| text.to_owned()))
}

/// Spammers send dust with a link to a site that asks for the seed phrase.
fn has_link(text: &str) -> bool {
    let is_part_of_name = |c: char| c.is_alphanumeric() || matches!(c, '-' | '.');
    text.contains("://")
        || text.split(|c| !is_part_of_name(c)).any(|word| {
            word.trim_matches('.').rsplit_once('.').is_some_and(|(_, ending)| {
                ending.chars().count() > 1 && ending.chars().all(char::is_alphabetic)
            })
        })
}

enum Entry {
    Row(Box<TxRow>),
    Group(TxGroup),
}

impl Entry {
    fn lead(&self) -> &TxRow {
        match *self {
            Self::Row(ref row) => row,
            Self::Group(ref group) => &group.members[0].row,
        }
    }

    fn into_entry(self, tips: &BTreeMap<ChainId, u64>) -> Result<TxEntry, StoreError> {
        match self {
            Self::Row(row) => Ok(entry_of_row(*row, tips)),
            Self::Group(group) => entry_of_group(group, tips),
        }
    }
}

fn entry_of_row(row: TxRow, tips: &BTreeMap<ChainId, u64>) -> TxEntry {
    let (sender_ids, receiver_ids) = match row.direction {
        TxDirection::Incoming => (Vec::new(), vec![row.address_id]),
        TxDirection::Outgoing | TxDirection::SelfTransfer => (vec![row.address_id], Vec::new()),
    };
    let confirmations = depth(row.chain, row.height, tips);
    let height = named_block(&row);
    TxEntry {
        txid: row.txid,
        asset: row.asset,
        sender_ids,
        receiver_ids,
        direction: row.direction,
        outcome: row.outcome,
        amount: row.amount,
        fee: row.fee,
        rent: row.rent.filter(|rent| !rent.is_zero()),
        counterparty: row.counterparty,
        party: None,
        lookalike_of: None,
        pays_for: row.pays_for,
        replaced_txid: row.replaced_txid,
        is_cancel: row.is_cancel,
        reference: row.reference,
        note: row.note,
        call: row.call,
        height,
        timestamp_unix_secs: row.timestamp_unix_secs,
        confirmations,
        detection: row.detection,
        is_unseen: false,
        can_resend: false,
    }
}

/// A stand-in is good enough to count confirmations by, but it isn't the block.
fn named_block(row: &TxRow) -> Option<u64> {
    row.height.filter(|_| !row.has_stand_in_height)
}

/// A spending row records what it sent away and a receiving row what arrived, so what
/// reached others is the first total less the second.
pub(crate) fn entry_of_group(
    group: TxGroup,
    tips: &BTreeMap<ChainId, u64>,
) -> Result<TxEntry, StoreError> {
    let TxGroup { direction, members } = group;
    let lead = &members[0].row;
    let overflow = || StoreError::Overflow { entity: "transaction", column: "amount" };
    let is = |member: &&TxMember, wanted: TxDirection| member.row.direction == wanted;
    let add =
        |left: Amount, right: Amount| lead.asset.checked_add(left, right).ok_or_else(overflow);
    let total = |wanted: TxDirection| {
        members
            .iter()
            .filter(|member| is(member, wanted))
            .map(|member| member.row.amount)
            .try_fold(Amount::ZERO, add)
    };
    let sent = total(TxDirection::Outgoing)?;
    let arrived = total(TxDirection::Incoming)?;
    let returned = total(TxDirection::SelfTransfer)?;
    let amount = match direction {
        TxDirection::SelfTransfer if arrived.is_zero() => add(sent, returned)?,
        // A contract can pay another of the wallet's addresses more than was sent.
        TxDirection::Outgoing => sent.saturating_sub(arrived),
        TxDirection::Incoming | TxDirection::SelfTransfer => arrived,
    };
    let first_party = |wanted: TxDirection, is_own: Option<bool>| {
        members
            .iter()
            .filter(|member| is(member, wanted))
            .filter(|member| is_own.is_none_or(|own| member.is_counterparty_own == own))
            .find_map(|member| member.row.counterparty.clone())
    };
    let counterparty = match direction {
        TxDirection::Incoming => first_party(TxDirection::Incoming, None),
        TxDirection::Outgoing => first_party(TxDirection::Outgoing, Some(false)),
        TxDirection::SelfTransfer => first_party(TxDirection::Outgoing, Some(true)),
    };
    let ids = |keep: fn(TxDirection) -> bool| -> Vec<i64> {
        members
            .iter()
            .filter(|member| keep(member.row.direction))
            .map(|member| member.row.address_id)
            .collect()
    };
    let has = |wanted: TxOutcome| members.iter().any(|member| member.row.outcome == wanted);
    let outcome = if has(TxOutcome::Success) {
        TxOutcome::Success
    } else if has(TxOutcome::Unknown) {
        TxOutcome::Unknown
    } else if has(TxOutcome::Failed) {
        TxOutcome::Failed
    } else {
        TxOutcome::Replaced
    };
    let detection = if members.iter().any(|member| member.row.detection == TxDetection::Full) {
        TxDetection::Full
    } else {
        TxDetection::BalanceDelta
    };
    let block = members.iter().filter_map(|member| named_block(&member.row)).max();
    let height = block.or_else(|| members.iter().filter_map(|member| member.row.height).max());
    let timestamp_unix_secs =
        members.iter().filter_map(|member| member.row.timestamp_unix_secs).min();
    let fee = members.iter().filter_map(|member| member.row.fee).max();
    // Each row's rent is what its own address paid, so they add up.
    let rent = Amount::checked_sum(members.iter().filter_map(|member| member.row.rent))
        .ok_or_else(overflow)?;
    let rent = (!rent.is_zero()).then_some(rent);
    let pays_for = members.iter().find_map(|member| member.row.pays_for.clone());
    // An empty one sorts before every other.
    let reference = members.iter().filter_map(|member| member.row.reference.clone()).max();
    let replaced_txid = members.iter().find_map(|member| member.row.replaced_txid.clone());
    Ok(TxEntry {
        txid: lead.txid.clone(),
        asset: lead.asset,
        sender_ids: ids(|direction| {
            matches!(direction, TxDirection::Outgoing | TxDirection::SelfTransfer)
        }),
        receiver_ids: ids(|direction| direction == TxDirection::Incoming),
        direction,
        outcome,
        amount,
        fee,
        rent,
        counterparty,
        party: None,
        lookalike_of: None,
        pays_for,
        replaced_txid,
        is_cancel: members.iter().any(|member| member.row.is_cancel),
        reference,
        note: lead.note.clone(),
        call: members.iter().find_map(|member| member.row.call),
        height: block,
        timestamp_unix_secs,
        confirmations: depth(lead.chain, height, tips),
        detection,
        is_unseen: false,
        can_resend: false,
    })
}

fn depth(chain: ChainId, height: Option<u64>, tips: &BTreeMap<ChainId, u64>) -> u32 {
    let tip = height.map(|height| tips.get(&chain).copied().unwrap_or(height));
    tip.map_or(0, |tip| confirmations(height, tip))
}

#[cfg(test)]
mod tests {
    use jelly_core::{CustomToken, TokenId};

    use super::*;

    fn row(address_id: i64, rent: Option<u128>) -> TxRow {
        TxRow {
            address_id,
            chain: ChainId::Solana,
            asset: AssetId::Token(TokenId::UsdtSpl.into()),
            txid: String::from("opening"),
            direction: TxDirection::Outgoing,
            outcome: TxOutcome::Success,
            detection: TxDetection::Full,
            amount: Amount::from_base_units(10),
            fee: None,
            rent: rent.map(Amount::from_base_units),
            counterparty: None,
            pays_for: None,
            replaced_txid: None,
            is_cancel: false,
            reference: None,
            call: None,
            height: None,
            has_stand_in_height: false,
            timestamp_unix_secs: None,
            note: None,
        }
    }

    /// The Solana adapter records a rent for every token movement, so most are zero.
    #[test]
    fn a_rent_of_nothing_is_no_rent_and_the_rents_of_a_group_add_up() {
        let tips = BTreeMap::new();
        let rent_of_row = |rent: Option<u128>| entry_of_row(row(1, rent), &tips).rent;
        assert_eq!(rent_of_row(None), None);
        assert_eq!(rent_of_row(Some(0)), None);
        assert_eq!(rent_of_row(Some(7)), Some(Amount::from_base_units(7)));

        let rent_of_group = |rents: [Option<u128>; 2]| {
            let members = rents
                .into_iter()
                .zip([1, 2])
                .map(|(rent, address_id)| TxMember {
                    row: row(address_id, rent),
                    is_counterparty_own: false,
                })
                .collect();
            let group = TxGroup { direction: TxDirection::Outgoing, members };
            entry_of_group(group, &tips).unwrap().rent
        };
        assert_eq!(rent_of_group([Some(0), None]), None);
        assert_eq!(rent_of_group([Some(3), Some(4)]), Some(Amount::from_base_units(7)));
    }

    #[test]
    fn a_block_is_named_only_where_a_provider_named_it() {
        let tips = BTreeMap::from([(ChainId::Solana, 109)]);
        let at = |height: u64, has_stand_in_height: bool| TxRow {
            height: Some(height),
            has_stand_in_height,
            ..row(1, None)
        };
        let of_row = |row: TxRow| {
            let entry = entry_of_row(row, &tips);
            (entry.height, entry.confirmations)
        };
        assert_eq!(of_row(at(100, false)), (Some(100), 10));
        assert_eq!(of_row(at(100, true)), (None, 10));

        let of_group = |rows: [TxRow; 2]| {
            let members = rows.map(|row| TxMember { row, is_counterparty_own: false }).into();
            let group = TxGroup { direction: TxDirection::Outgoing, members };
            let entry = entry_of_group(group, &tips).unwrap();
            (entry.height, entry.confirmations)
        };
        assert_eq!(of_group([at(100, false), at(101, true)]), (Some(100), 10));
        assert_eq!(of_group([at(100, true), at(101, true)]), (None, 9));
    }

    #[test]
    fn a_group_whose_amounts_overflow_is_an_error_unless_the_user_added_the_token() {
        let entry_of = |asset: AssetId| {
            let members = [1, 2]
                .map(|address_id| TxMember {
                    row: TxRow { asset, amount: Amount::MAX, ..row(address_id, None) },
                    is_counterparty_own: false,
                })
                .into();
            let group = TxGroup { direction: TxDirection::Outgoing, members };
            entry_of_group(group, &BTreeMap::new())
        };
        let listed = AssetId::Token(TokenId::UsdtSpl.into());
        assert!(matches!(entry_of(listed), Err(StoreError::Overflow { .. })));

        let mint = "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263";
        let added = CustomToken::new(ChainId::Solana, mint, 5).unwrap();
        assert_eq!(entry_of(AssetId::Token(added.into())).unwrap().amount, Amount::MAX);
    }

    #[test]
    fn a_link_is_found_with_or_without_a_scheme() {
        for text in [
            "https://claim.example",
            "Claim at ton-bonus.org now",
            "t.me/bonus_bot",
            "(www.bonus.xyz)",
            "Visit bonus.com.",
            "\u{431}\u{43e}\u{43d}\u{443}\u{441}.\u{440}\u{444}",
        ] {
            assert!(has_link(text), "{text}");
        }
        for text in ["", "4711", "order 7.", "3.50 EUR", "v1.2.3", "rent, May...", "a.b"] {
            assert!(!has_link(text), "{text}");
        }
    }
}
