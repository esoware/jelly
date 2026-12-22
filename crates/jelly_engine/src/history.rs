use std::collections::BTreeMap;

use jelly_core::{
    Amount, AssetId, ChainId, CoreError, Token, TxDetection, TxDirection, TxOutcome, confirmations,
};
use jelly_store::{PageCursor, StoreError, TxFilter, TxGroup, TxGroupFilter, TxMember, TxRow};
use serde::{Deserialize, Serialize};

use crate::WalletEngine;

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
    /// The parent txid of a child-pays-for-parent bump.
    pub pays_for: Option<String>,
    pub height: Option<u64>,
    /// The block's time, or the first sighting's while unmined.
    pub timestamp_unix_secs: Option<i64>,
    pub confirmations: u32,
    pub detection: TxDetection,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TxPage {
    pub rows: Vec<TxEntry>,
    pub next_cursor: Option<String>,
}

impl WalletEngine {
    pub async fn list_txs(&self, query: TxQuery) -> Result<TxPage, CoreError> {
        let session = self.require_session().await?;
        let cursor = query
            .cursor
            .as_deref()
            .map(|token| {
                PageCursor::parse(token).ok_or_else(|| {
                    CoreError::invalid_input(
                        "cursor",
                        "Could not read this history page. Reload the list.",
                    )
                })
            })
            .transpose()?;
        let wallet_id = session.wallet_id();
        let (entries, next_cursor) = if let Some(address_id) = query.address_id {
            let filter = TxFilter {
                wallet_id,
                chain: query.chain,
                asset: query.asset,
                address_id: Some(address_id),
                txid: query.txid,
                direction: query.direction,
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
                if let Some(height) = state.synced_height {
                    tips.entry(state.chain).or_insert(height);
                }
            }
        }
        Ok(TxPage {
            rows: entries
                .into_iter()
                .map(|entry| entry.into_entry(&tips))
                .collect::<Result<_, _>>()?,
            next_cursor: next_cursor.map(PageCursor::token),
        })
    }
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
        pays_for: row.pays_for,
        height: row.height,
        timestamp_unix_secs: row.timestamp_unix_secs,
        confirmations,
        detection: row.detection,
    }
}

/// A spending row records what it sent away and a receiving row what arrived, so what
/// reached others is the first total less the second.
fn entry_of_group(group: TxGroup, tips: &BTreeMap<ChainId, u64>) -> Result<TxEntry, StoreError> {
    let TxGroup { direction, members } = group;
    let lead = &members[0].row;
    let overflow = || StoreError::Overflow { entity: "transaction", column: "amount" };
    let is = |member: &&TxMember, wanted: TxDirection| member.row.direction == wanted;
    let add = |left: Amount, right: Amount| match (left.checked_add(right), lead.asset) {
        (Some(sum), _) => Ok(sum),
        // A contract the user added can log any amount, and must not hide the rest of the page.
        (None, AssetId::Token(Token::Custom(_))) => Ok(Amount::MAX),
        (None, AssetId::Token(Token::Listed(_)) | AssetId::Native(_)) => Err(overflow()),
    };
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
    let height = members.iter().filter_map(|member| member.row.height).max();
    let timestamp_unix_secs =
        members.iter().filter_map(|member| member.row.timestamp_unix_secs).min();
    let fee = members.iter().filter_map(|member| member.row.fee).max();
    // Each row's rent is what its own address paid, so they add up.
    let rent = Amount::checked_sum(members.iter().filter_map(|member| member.row.rent))
        .ok_or_else(overflow)?;
    let rent = (!rent.is_zero()).then_some(rent);
    let pays_for = members.iter().find_map(|member| member.row.pays_for.clone());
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
        pays_for,
        height,
        timestamp_unix_secs,
        confirmations: depth(lead.chain, height, tips),
        detection,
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
            height: None,
            timestamp_unix_secs: None,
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

    fn entry() -> TxEntry {
        TxEntry {
            txid: String::from("abcd"),
            asset: AssetId::Native(ChainId::Bitcoin),
            sender_ids: vec![7, 8],
            receiver_ids: Vec::new(),
            direction: TxDirection::Outgoing,
            outcome: TxOutcome::Success,
            amount: Amount::MAX,
            fee: Some(Amount::from_base_units(21_000)),
            rent: None,
            counterparty: Some(String::from("bc1qother")),
            pays_for: None,
            height: Some(100),
            timestamp_unix_secs: Some(1_700_000_000),
            confirmations: 1,
            detection: TxDetection::Full,
        }
    }

    #[test]
    fn an_entry_is_camel_case_and_carries_amounts_as_decimal_strings() {
        let value = serde_json::to_value(entry()).unwrap();
        let mut members: Vec<&str> =
            value.as_object().unwrap().keys().map(String::as_str).collect();
        members.sort_unstable();
        assert_eq!(
            members,
            [
                "amount",
                "asset",
                "confirmations",
                "counterparty",
                "detection",
                "direction",
                "fee",
                "height",
                "outcome",
                "paysFor",
                "receiverIds",
                "rent",
                "senderIds",
                "timestampUnixSecs",
                "txid",
            ]
        );
        assert_eq!(value["amount"], "340282366920938463463374607431768211455");
        assert_eq!(value["fee"], "21000");
        assert_eq!(value["senderIds"], serde_json::json!([7, 8]));
    }
}
