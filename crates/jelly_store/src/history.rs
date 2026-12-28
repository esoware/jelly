use hex::FromHex as _;
use jelly_core::{Amount, AssetId, ChainId, TxCall, TxDetection, TxDirection, TxOutcome};
use rusqlite::{Row, ToSql, params, params_from_iter};

use crate::codec::{self, Column};
use crate::error::StoreError;
use crate::sql::{self, statements};
use crate::store::Reader;
use crate::tx::{AMOUNT, CALL, DETECTION, DIRECTION, FEE, HEIGHT, OUTCOME, RENT, TX};

/// An unmined row reports `sort_time` as its timestamp, so it shows a first-seen time even
/// when no sighting had one or a reorg cleared its block time.
macro_rules! columns {
    () => {
        "t.address_id AS address_id, t.chain AS chain, t.asset AS asset, t.txid AS txid, \
         t.direction AS direction, t.outcome AS outcome, t.detection AS detection, \
         t.amount AS amount, t.fee AS fee, t.rent AS rent, t.counterparty AS counterparty, \
         t.pays_for AS pays_for, t.replaced_txid AS replaced_txid, t.reference AS reference, \
         t.call AS call, \
         t.height AS height, t.has_stand_in_height AS has_stand_in_height, \
         CASE WHEN t.height IS NULL THEN t.sort_time ELSE t.timestamp END AS timestamp, \
         (SELECT n.note FROM tx_notes n \
            WHERE n.wallet_id = t.wallet_id AND n.chain = t.chain AND n.txid = t.txid) AS note"
    };
}

/// Listed even when its token is hidden, since it can hold up every later send from its address.
macro_rules! is_pending_send {
    () => {
        "(t.height IS NULL AND t.direction IN ('outgoing','self') \
           AND t.outcome IN ('success','unknown'))"
    };
}

/// Only one of a payment and its replacement confirms, so until one has, the newest stands for
/// both. A payment that confirms after all has a height and shows again.
macro_rules! is_superseded {
    () => {
        "(t.height IS NULL AND t.outcome IN ('success','unknown') \
           AND EXISTS (SELECT 1 FROM txs r INDEXED BY idx_txs_replaced \
             WHERE r.wallet_id = t.wallet_id AND r.chain = t.chain AND r.replaced_txid = t.txid \
               AND r.outcome <> 'replaced'))"
    };
}

/// The planner would otherwise read `idx_txs_wallet_time` here, which walks the whole wallet once
/// for every row.
macro_rules! group_direction {
    () => {
        "CASE \
           WHEN NOT EXISTS (SELECT 1 FROM txs s INDEXED BY idx_txs_chain_txid \
             WHERE s.chain = t.chain AND s.txid = t.txid AND s.wallet_id = t.wallet_id \
               AND s.asset = t.asset AND s.direction IN ('outgoing','self')) THEN 'incoming' \
           WHEN EXISTS (SELECT 1 FROM txs s INDEXED BY idx_txs_chain_txid \
             LEFT JOIN addresses own ON own.wallet_id = s.wallet_id AND own.chain = s.chain \
               AND own.address = s.counterparty \
             WHERE s.chain = t.chain AND s.txid = t.txid AND s.wallet_id = t.wallet_id \
               AND s.asset = t.asset AND s.direction = 'outgoing' AND own.id IS NULL) \
             THEN 'outgoing' \
           ELSE 'self' \
         END"
    };
}

pub(crate) use group_direction;

statements! {
    /// Filtering switched-off chains and hidden tokens here, before `LIMIT`, keeps their rows from
    /// taking a page's slots.
    LIST =
        concat!(
            "SELECT t.id AS id, t.sort_time AS sort_time, ",
            columns!(),
            " FROM txs t \
             WHERE t.wallet_id = ?1 \
               AND (?2 IS NULL OR t.chain = ?2) \
               AND (?2 IS NOT NULL OR NOT EXISTS (SELECT 1 FROM wallet_chain_state c \
                 WHERE c.wallet_id = t.wallet_id AND c.chain = t.chain AND c.enabled = 0)) \
               AND (?3 IS NULL OR t.asset = ?3) \
               AND (?3 IS NOT NULL OR ?5 IS NOT NULL OR ",
            is_pending_send!(),
            " OR NOT EXISTS (SELECT 1 FROM hidden_assets h \
                 WHERE h.wallet_id = t.wallet_id AND h.asset = t.asset)) \
               AND (?4 IS NULL OR t.address_id = ?4) \
               AND (?5 IS NULL OR t.txid = ?5) \
               AND (?5 IS NOT NULL OR NOT ",
            is_superseded!(),
            ") \
               AND (?6 IS NULL OR t.direction = ?6) \
               AND (?7 IS NULL OR instr(lower(t.txid), ?7) > 0 \
                 OR instr(lower(t.counterparty), ?7) > 0) \
               AND (t.sort_time, t.id) < (?8, ?9) \
             ORDER BY t.sort_time DESC, t.id DESC \
             LIMIT ?10",
        );

    /// The lead row is the earliest, so a group keeps its place as later rows arrive.
    GROUP_LIST =
        concat!(
            "SELECT t.id AS id, t.chain AS chain, t.asset AS asset, t.txid AS txid, \
               t.sort_time AS sort_time, ",
            group_direction!(),
            " AS direction \
             FROM txs t \
             WHERE t.wallet_id = ?1 \
               AND (?2 IS NULL OR t.chain = ?2) \
               AND (?2 IS NOT NULL OR NOT EXISTS (SELECT 1 FROM wallet_chain_state c \
                 WHERE c.wallet_id = t.wallet_id AND c.chain = t.chain AND c.enabled = 0)) \
               AND (?3 IS NULL OR t.asset = ?3) \
               AND (?3 IS NOT NULL OR ?4 IS NOT NULL OR ",
            is_pending_send!(),
            " OR NOT EXISTS (SELECT 1 FROM hidden_assets h \
                 WHERE h.wallet_id = t.wallet_id AND h.asset = t.asset)) \
               AND (?4 IS NULL OR t.txid = ?4) \
               AND (?4 IS NOT NULL OR NOT ",
            is_superseded!(),
            ") \
               AND NOT EXISTS (SELECT 1 FROM txs e INDEXED BY idx_txs_chain_txid \
                 WHERE e.chain = t.chain AND e.txid = t.txid AND e.wallet_id = t.wallet_id \
                   AND e.asset = t.asset AND (e.sort_time, e.id) < (t.sort_time, t.id)) \
               AND (?5 IS NULL OR ",
            group_direction!(),
            " = ?5) \
               AND (?6 IS NULL OR instr(lower(t.txid), ?6) > 0 \
                 OR EXISTS (SELECT 1 FROM txs m INDEXED BY idx_txs_chain_txid \
                   WHERE m.chain = t.chain AND m.txid = t.txid AND m.wallet_id = t.wallet_id \
                     AND m.asset = t.asset AND instr(lower(m.counterparty), ?6) > 0)) \
               AND (t.sort_time, t.id) < (?7, ?8) \
             ORDER BY t.sort_time DESC, t.id DESC \
             LIMIT ?9",
        );

    MEMBERS =
        concat!(
            "SELECT ",
            columns!(),
            ", own.id IS NOT NULL AS is_counterparty_own \
             FROM txs t \
             LEFT JOIN addresses own ON own.wallet_id = t.wallet_id AND own.chain = t.chain \
               AND own.address = t.counterparty \
             WHERE t.chain = ?1 AND t.txid = ?2 AND t.wallet_id = ?3 AND t.asset = ?4 \
             ORDER BY t.id ASC",
        );

    HAS_PENDING_SEND_FROM =
        concat!(
            "SELECT EXISTS (SELECT 1 FROM txs t WHERE t.address_id = ?1 AND ",
            is_pending_send!(),
            ")",
        );

    HAS_PAID =
        "SELECT EXISTS (SELECT 1 FROM txs \
           WHERE wallet_id = ?1 AND chain = ?2 AND counterparty = ?3 AND direction = 'outgoing' \
             AND amount <> ?4)";

    HAS_PENDING_SEND =
        concat!(
            "SELECT EXISTS (SELECT 1 FROM txs t \
               WHERE t.wallet_id = ?1 AND t.asset = ?2 AND t.counterparty = ?3 AND t.amount = ?4 \
                 AND COALESCE(t.reference, '') = ?5 AND ",
            is_pending_send!(),
            ")",
        );
}

pub const TX_PAGE_SIZE: u32 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxRow {
    pub address_id: i64,
    pub chain: ChainId,
    pub asset: AssetId,
    pub txid: String,
    pub direction: TxDirection,
    pub outcome: TxOutcome,
    pub detection: TxDetection,
    pub amount: Amount,
    pub fee: Option<Amount>,
    pub rent: Option<Amount>,
    pub counterparty: Option<String>,
    /// The parent txid of a child-pays-for-parent bump.
    pub pays_for: Option<String>,
    /// The transaction this one was sent to take the place of.
    pub replaced_txid: Option<String>,
    /// The comment or destination tag it carries. Empty for none, `None` when nobody looked.
    pub reference: Option<String>,
    pub call: Option<TxCall>,
    pub height: Option<u64>,
    /// The height only stands in for a block the provider didn't name.
    pub has_stand_in_height: bool,
    /// The block time, or for an unmined row the first-seen time. `None` only for a mined
    /// row with an unknown block time.
    pub timestamp_unix_secs: Option<i64>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxFilter {
    pub wallet_id: i64,
    /// `None` lists every chain the wallet hasn't switched off.
    pub chain: Option<ChainId>,
    /// With `None` here and in `txid`, tokens the user hid are left out, but for pending sends.
    pub asset: Option<AssetId>,
    pub address_id: Option<i64>,
    /// `None` leaves out a pending payment that another one took the place of.
    pub txid: Option<String>,
    pub direction: Option<TxDirection>,
    /// Any part of the txid or the counterparty, in either case.
    pub search: Option<String>,
    pub cursor: Option<PageCursor>,
}

impl TxFilter {
    pub const fn new(wallet_id: i64) -> Self {
        Self {
            wallet_id,
            chain: None,
            asset: None,
            address_id: None,
            txid: None,
            direction: None,
            search: None,
            cursor: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxGroupFilter {
    pub wallet_id: i64,
    /// `None` lists every chain the wallet hasn't switched off.
    pub chain: Option<ChainId>,
    /// With `None` here and in `txid`, tokens the user hid are left out, but for pending sends.
    pub asset: Option<AssetId>,
    /// `None` leaves out a pending payment that another one took the place of.
    pub txid: Option<String>,
    /// Matches the group's direction, not a row's.
    pub direction: Option<TxDirection>,
    /// Any part of the txid or of a row's counterparty, in either case.
    pub search: Option<String>,
    pub cursor: Option<PageCursor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxMember {
    pub row: TxRow,
    pub is_counterparty_own: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxGroup {
    pub direction: TxDirection,
    /// Oldest first, never empty.
    pub members: Vec<TxMember>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxGroupPage {
    pub groups: Vec<TxGroup>,
    pub next_cursor: Option<PageCursor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxPage {
    pub rows: Vec<TxRow>,
    pub next_cursor: Option<PageCursor>,
}

/// `sort_time` is the transaction's timestamp, or when it was first stored if it has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageCursor {
    sort_time: i64,
    id: i64,
}

impl PageCursor {
    /// Always binding a position keeps the comparison an index range seek.
    const START: Self = Self { sort_time: i64::MAX, id: i64::MAX };

    const fn new(sort_time: i64, id: i64) -> Self {
        Self { sort_time, id }
    }

    pub fn parse(token: &str) -> Option<Self> {
        let (sort_time, id) = token.split_at_checked(16)?;
        Some(Self::new(
            i64::from_be_bytes(<[u8; 8]>::from_hex(sort_time).ok()?),
            i64::from_be_bytes(<[u8; 8]>::from_hex(id).ok()?),
        ))
    }

    pub fn token(self) -> String {
        hex::encode([self.sort_time.to_be_bytes(), self.id.to_be_bytes()].concat())
    }
}

/// Which group a transaction's rows make up, as a list of groups finds it.
pub(crate) struct Lead {
    chain: ChainId,
    asset: AssetId,
    txid: String,
    direction: TxDirection,
}

impl Lead {
    pub(crate) fn map(row: &Row<'_>) -> Result<Self, StoreError> {
        Ok(Self {
            chain: codec::wire(row, CHAIN, ChainId::parse)?,
            asset: codec::wire(row, ASSET, AssetId::parse_key)?,
            txid: row.get("txid")?,
            direction: codec::wire(row, DIRECTION, TxDirection::parse)?,
        })
    }
}

const CHAIN: Column = Column::new(TX, "chain");
const ASSET: Column = Column::new(TX, "asset");

fn map(row: &Row<'_>) -> Result<TxRow, StoreError> {
    Ok(TxRow {
        address_id: row.get("address_id")?,
        chain: codec::wire(row, CHAIN, ChainId::parse)?,
        asset: codec::wire(row, ASSET, AssetId::parse_key)?,
        txid: row.get("txid")?,
        direction: codec::wire(row, DIRECTION, TxDirection::parse)?,
        outcome: codec::wire(row, OUTCOME, TxOutcome::parse)?,
        detection: codec::wire(row, DETECTION, TxDetection::parse)?,
        amount: codec::amount(row, AMOUNT)?,
        fee: codec::optional_amount(row, FEE)?,
        rent: codec::optional_amount(row, RENT)?,
        counterparty: row.get("counterparty")?,
        pays_for: row.get("pays_for")?,
        replaced_txid: row.get("replaced_txid")?,
        reference: row.get("reference")?,
        call: codec::optional_wire(row, CALL, TxCall::parse)?,
        height: codec::optional_int(row, HEIGHT)?,
        has_stand_in_height: row.get("has_stand_in_height")?,
        timestamp_unix_secs: row.get("timestamp")?,
        note: row.get("note")?,
    })
}

impl Reader<'_> {
    pub(crate) fn list_txs(&self, filter: TxFilter) -> Result<TxPage, StoreError> {
        let TxFilter { wallet_id, chain, asset, address_id, txid, direction, search, cursor } =
            filter;
        let filters = params![
            wallet_id,
            chain.map(ChainId::as_str),
            asset.map(AssetId::key),
            address_id,
            txid,
            direction.map(TxDirection::as_str),
            search.map(|text| text.to_ascii_lowercase()),
        ];
        let (rows, next_cursor) = self.page(LIST, filters, cursor, map)?;
        Ok(TxPage { rows, next_cursor })
    }

    pub(crate) fn list_tx_groups(&self, filter: TxGroupFilter) -> Result<TxGroupPage, StoreError> {
        let TxGroupFilter { wallet_id, chain, asset, txid, direction, search, cursor } = filter;
        let filters = params![
            wallet_id,
            chain.map(ChainId::as_str),
            asset.map(AssetId::key),
            txid,
            direction.map(TxDirection::as_str),
            search.map(|text| text.to_ascii_lowercase()),
        ];
        let (leads, next_cursor) = self.page(GROUP_LIST, filters, cursor, Lead::map)?;
        Ok(TxGroupPage { groups: self.groups(wallet_id, leads)?, next_cursor })
    }

    pub(crate) fn groups(
        &self,
        wallet_id: i64,
        leads: Vec<Lead>,
    ) -> Result<Vec<TxGroup>, StoreError> {
        let mut groups = Vec::with_capacity(leads.len());
        for lead in leads {
            let members = sql::all(
                self.connection,
                MEMBERS,
                params![lead.chain.as_str(), lead.txid, wallet_id, lead.asset.key()],
                |row| {
                    Ok(TxMember {
                        row: map(row)?,
                        is_counterparty_own: row.get("is_counterparty_own")?,
                    })
                },
            )?;
            groups.push(TxGroup { direction: lead.direction, members });
        }
        Ok(groups)
    }

    pub(crate) fn has_pending_send(
        &self,
        wallet_id: i64,
        asset: AssetId,
        recipient: &str,
        amount: Amount,
        reference: &str,
    ) -> Result<bool, StoreError> {
        let amount = codec::amount_to_blob(amount);
        sql::required(
            self.connection,
            HAS_PENDING_SEND,
            params![wallet_id, asset.key(), recipient, amount, reference],
            |row| row.get(0).map_err(StoreError::from),
            "an existence check returned no row",
        )
    }

    pub(crate) fn has_pending_send_from(&self, address_id: i64) -> Result<bool, StoreError> {
        sql::required(
            self.connection,
            HAS_PENDING_SEND_FROM,
            params![address_id],
            |row| row.get(0).map_err(StoreError::from),
            "an existence check returned no row",
        )
    }

    /// Whether the wallet ever sent anything of value to `address`.
    pub(crate) fn has_paid(
        &self,
        wallet_id: i64,
        chain: ChainId,
        address: &str,
    ) -> Result<bool, StoreError> {
        let nothing = codec::amount_to_blob(Amount::ZERO);
        sql::required(
            self.connection,
            HAS_PAID,
            params![wallet_id, chain.as_str(), address, nothing],
            |row| row.get(0).map_err(StoreError::from),
            "an existence check returned no row",
        )
    }

    /// `list` must select `sort_time` and `id`, and bind the position and limit after
    /// `filters`.
    fn page<T>(
        &self,
        list: &str,
        filters: &[&dyn ToSql],
        cursor: Option<PageCursor>,
        mut map: impl FnMut(&Row<'_>) -> Result<T, StoreError>,
    ) -> Result<(Vec<T>, Option<PageCursor>), StoreError> {
        let position = cursor.unwrap_or(PageCursor::START);
        let probe = i64::from(TX_PAGE_SIZE) + 1;
        let mut rows = sql::all(
            self.connection,
            list,
            params_from_iter(filters.iter().chain(params![position.sort_time, position.id, probe])),
            |row| Ok((map(row)?, PageCursor::new(row.get("sort_time")?, row.get("id")?))),
        )?;

        let wanted = TX_PAGE_SIZE as usize;
        let next_cursor = if rows.len() > wanted {
            rows.truncate(wanted);
            rows.last().map(|&(_, position)| position)
        } else {
            None
        };
        Ok((rows.into_iter().map(|(item, _)| item).collect(), next_cursor))
    }
}

#[cfg(test)]
mod tests {
    use super::PageCursor;

    #[test]
    fn a_page_token_survives_a_round_trip_through_its_text() {
        for cursor in [
            PageCursor::START,
            PageCursor::new(0, 0),
            PageCursor::new(1_700_000_000, 42),
            PageCursor::new(i64::MIN, i64::MIN),
        ] {
            assert_eq!(PageCursor::parse(&cursor.token()), Some(cursor));
            assert_eq!(cursor.token().len(), 32);
        }
    }

    #[test]
    fn text_this_build_did_not_issue_is_not_a_position() {
        for token in ["", "00", "not-hex", &"00".repeat(15), &"00".repeat(17)] {
            assert_eq!(PageCursor::parse(token), None, "{token}");
        }
    }
}
