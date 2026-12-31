use std::cmp::Reverse;

use hex::FromHex as _;
use jelly_core::{Amount, AssetId, ChainId, TxCall, TxDetection, TxDirection, TxOutcome};
use rusqlite::{Row, ToSql, params, params_from_iter};
use serde_json::Value;

use crate::codec::{self, Column};
use crate::error::StoreError;
use crate::sql::{self, json_array, statements};
use crate::store::Reader;
use crate::tx::{HEIGHT, TX};

/// An unmined row reports `sort_time` as its timestamp, so it shows a first-seen time even
/// when no sighting had one or a reorg cleared its block time.
///
/// So does a balance change, which 0.5.0 stored without a time.
macro_rules! columns {
    () => {
        "t.address_id AS address_id, t.chain AS chain, t.asset AS asset, t.txid AS txid, \
         t.direction AS direction, t.outcome AS outcome, t.detection AS detection, \
         t.amount AS amount, t.fee AS fee, t.rent AS rent, t.counterparty AS counterparty, \
         t.pays_for AS pays_for, t.replaced_txid AS replaced_txid, t.is_cancel AS is_cancel, \
         t.reference AS reference, t.call AS call, t.height AS height, \
         t.has_stand_in_height AS has_stand_in_height, \
         CASE WHEN t.height IS NULL OR t.detection = 'balance_delta' AND t.outcome = 'unknown' \
           THEN t.sort_time ELSE t.timestamp END AS timestamp"
    };
}

/// Listed first, and even when its token is hidden, since it can hold up every later send from its
/// address.
macro_rules! is_pending_send {
    () => {
        "(height IS NULL AND direction IN ('outgoing','self') \
           AND outcome IN ('success','unknown'))"
    };
}

/// No index finds a pending send or a replacement, so one walk of the wallet's history finds both.
macro_rules! unsettled {
    () => {
        concat!(
            "WITH unsettled AS MATERIALIZED (\
               SELECT id, chain, asset, txid, outcome, replaced_txid, ",
            is_pending_send!(),
            " AS is_pending \
               FROM txs WHERE wallet_id = ?1 AND (height IS NULL OR replaced_txid IS NOT NULL)) "
        )
    };
}

/// Only one of a payment and its replacement confirms, so until one has, the newest stands for
/// both.
macro_rules! is_superseded {
    ($has_replacement:expr) => {
        concat!(
            "(t.height IS NULL AND t.outcome IN ('success','unknown') AND ",
            $has_replacement,
            ")"
        )
    };
}

macro_rules! has_unsettled_replacement {
    () => {
        "(t.chain, t.txid) IN (SELECT chain, replaced_txid FROM unsettled \
           WHERE replaced_txid IS NOT NULL AND outcome <> 'replaced')"
    };
}

/// Only a payment the wallet sent is ever replaced. An index tells that first, since finding the
/// replacement reads every row of the chain.
macro_rules! has_replacement {
    () => {
        "EXISTS (SELECT 1 FROM txs o INDEXED BY idx_txs_chain_txid \
             WHERE o.chain = t.chain AND o.txid = t.txid AND o.wallet_id = t.wallet_id \
               AND o.direction IN ('outgoing','self')) \
           AND EXISTS (SELECT 1 FROM txs r INDEXED BY idx_txs_chain_txid \
             WHERE r.chain = t.chain AND r.wallet_id = t.wallet_id AND r.replaced_txid = t.txid \
               AND r.outcome <> 'replaced')"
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

macro_rules! is_group_pending {
    () => {
        concat!(
            "EXISTS (SELECT 1 FROM txs p INDEXED BY idx_txs_chain_txid \
               WHERE p.chain = t.chain AND p.txid = t.txid AND p.wallet_id = t.wallet_id \
                 AND p.asset = t.asset AND ",
            is_pending_send!(),
            ")"
        )
    };
}

macro_rules! party_matches {
    ($parameter:literal) => {
        concat!(
            "(SELECT value ->> 0, value ->> 1, value ->> 2, value ->> 3 FROM json_each(",
            $parameter,
            "))"
        )
    };
}

/// The reference of an incoming payment is for the wallet, so it names no sender.
macro_rules! payee_reference {
    ($row:literal) => {
        concat!(
            "CASE ",
            $row,
            ".direction WHEN 'incoming' THEN '' ELSE ifnull(",
            $row,
            ".reference, '') END"
        )
    };
}

macro_rules! is_party_match {
    ($row:literal, $parameter:literal) => {
        concat!(
            "((",
            $row,
            ".chain, ",
            $row,
            ".counterparty, ",
            payee_reference!($row),
            ", 1) IN ",
            party_matches!($parameter),
            " OR (",
            $row,
            ".chain, ",
            $row,
            ".counterparty, '', 1) IN ",
            party_matches!($parameter),
            " AND (",
            $row,
            ".chain, ",
            $row,
            ".counterparty, ",
            payee_reference!($row),
            ", 0) NOT IN ",
            party_matches!($parameter),
            ")"
        )
    };
}

/// Filtering switched-off chains and hidden tokens here, before `LIMIT`, keeps their rows from
/// taking a page's slots.
macro_rules! list {
    ($rows:expr, $is_pending:expr, $has_replacement:expr, $page:literal) => {
        concat!(
            "SELECT t.id AS id, t.sort_time AS sort_time, ",
            $is_pending,
            " AS is_pending, ",
            columns!(),
            " FROM ",
            $rows,
            " AND t.wallet_id = ?1 \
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
            is_superseded!($has_replacement),
            ") \
               AND (?6 IS NULL OR t.direction = ?6) \
               AND (?7 IS NULL OR instr(lower(t.txid), ?7) > 0 \
                 OR instr(lower(t.counterparty), ?7) > 0 \
                 OR ",
            is_party_match!("t", "?8"),
            ")",
            $page,
        )
    };
}

/// The lead row is the earliest, so a group keeps its place as later rows arrive.
macro_rules! group_list {
    ($rows:expr, $is_pending:expr, $has_replacement:expr, $page:literal) => {
        concat!(
            "SELECT t.id AS id, t.chain AS chain, t.asset AS asset, t.txid AS txid, \
               t.sort_time AS sort_time, ",
            $is_pending,
            " AS is_pending, ",
            group_direction!(),
            " AS direction \
             FROM ",
            $rows,
            " AND t.wallet_id = ?1 \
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
            is_superseded!($has_replacement),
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
                     AND m.asset = t.asset AND (instr(lower(m.counterparty), ?6) > 0 \
                       OR ",
            is_party_match!("m", "?7"),
            ")))",
            $page,
        )
    };
}

// The statements for pending sends and for one transaction are sorted in Rust, since no index that
// finds their rows supplies the order.
statements! {
    LIST =
        list!(
            concat!("txs t WHERE NOT ", is_pending_send!()),
            "0",
            has_replacement!(),
            " AND (t.sort_time, t.id) < (?9, ?10) \
              ORDER BY t.sort_time DESC, t.id DESC \
              LIMIT ?11"
        );

    /// `NOT INDEXED` still allows the lookup by id, which the planner would pass over to walk the
    /// wallet again.
    LIST_PENDING =
        concat!(
            unsettled!(),
            list!(
                "txs t NOT INDEXED WHERE t.id IN (SELECT id FROM unsettled WHERE is_pending)",
                "1",
                has_unsettled_replacement!(),
                ""
            ),
        );

    /// An index finds the rows of one transaction, and they are too few to page.
    LIST_TX =
        list!(
            "txs t INDEXED BY idx_txs_chain_txid WHERE t.chain = ?2 AND t.txid = ?5",
            is_pending_send!(),
            has_replacement!(),
            ""
        );

    GROUP_LIST =
        group_list!(
            concat!("txs t WHERE NOT ", is_group_pending!()),
            "0",
            has_replacement!(),
            " AND (t.sort_time, t.id) < (?8, ?9) \
              ORDER BY t.sort_time DESC, t.id DESC \
              LIMIT ?10"
        );

    GROUP_LIST_PENDING =
        concat!(
            unsettled!(),
            group_list!(
                "txs t INDEXED BY idx_txs_chain_txid WHERE (t.chain, t.txid, t.asset) IN \
                   (SELECT chain, txid, asset FROM unsettled WHERE is_pending)",
                "1",
                has_unsettled_replacement!(),
                ""
            ),
        );

    GROUP_LIST_TX =
        group_list!(
            "txs t INDEXED BY idx_txs_chain_txid WHERE t.chain = ?2 AND t.txid = ?4",
            is_group_pending!(),
            has_replacement!(),
            ""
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

    MINED =
        "SELECT t.txid AS txid, t.height AS height FROM txs t \
         WHERE t.wallet_id = ?1 AND t.chain = ?2 AND t.height IS NOT NULL \
           AND NOT EXISTS (SELECT 1 FROM hidden_assets h \
             WHERE h.wallet_id = t.wallet_id AND h.asset = t.asset) \
         ORDER BY t.sort_time DESC, t.id DESC \
         LIMIT ?3";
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
    pub is_cancel: bool,
    /// The comment or destination tag it carries. Empty for none, `None` when nobody looked.
    pub reference: Option<String>,
    pub call: Option<TxCall>,
    pub height: Option<u64>,
    pub has_stand_in_height: bool,
    /// The block time, or for an unmined row or a balance change the first-seen time. `None`
    /// only for a mined row with an unknown block time.
    pub timestamp_unix_secs: Option<i64>,
}

/// What one address's row says of a transaction in a block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinedTx {
    pub txid: String,
    pub height: u64,
}

/// Someone history can name as a counterparty, by address in its spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartyMatch {
    pub chain: ChainId,
    pub address: String,
    /// An empty one stands for every reference that no other party at the address has.
    pub reference: String,
    pub is_match: bool,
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
    /// Everyone with a name, held against `search`. A row matches by its counterparty's name too.
    pub party_matches: Vec<PartyMatch>,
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
            party_matches: Vec::new(),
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
    pub txid: Option<String>,
    /// Matches the group's direction, not a row's.
    pub direction: Option<TxDirection>,
    pub search: Option<String>,
    pub party_matches: Vec<PartyMatch>,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

/// As stored, since it only finds its members, which decode the same columns.
struct Lead {
    chain: String,
    asset: String,
    txid: String,
    direction: TxDirection,
}

const CHAIN: Column = Column::new(TX, "chain");
const ASSET: Column = Column::new(TX, "asset");
const DIRECTION: Column = Column::new(TX, "direction");
const OUTCOME: Column = Column::new(TX, "outcome");
const DETECTION: Column = Column::new(TX, "detection");
const AMOUNT: Column = Column::new(TX, "amount");
const FEE: Column = Column::new(TX, "fee");
const RENT: Column = Column::new(TX, "rent");
const CALL: Column = Column::new(TX, "call");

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
        is_cancel: row.get("is_cancel")?,
        reference: row.get("reference")?,
        call: codec::optional_wire(row, CALL, TxCall::parse)?,
        height: codec::optional_int(row, HEIGHT)?,
        has_stand_in_height: row.get("has_stand_in_height")?,
        timestamp_unix_secs: row.get("timestamp")?,
    })
}

fn position(row: &Row<'_>) -> Result<PageCursor, StoreError> {
    Ok(PageCursor::new(row.get("sort_time")?, row.get("id")?))
}

fn encoded(matches: Vec<PartyMatch>) -> String {
    json_array(matches.into_iter().map(|party| -> [Value; 4] {
        let PartyMatch { chain, address, reference, is_match } = party;
        [chain.as_str().into(), address.into(), reference.into(), is_match.into()]
    }))
}

impl Reader<'_> {
    pub(crate) fn list_txs(&self, filter: TxFilter) -> Result<TxPage, StoreError> {
        let TxFilter {
            wallet_id,
            chain,
            asset,
            address_id,
            txid,
            direction,
            search,
            party_matches,
            cursor,
        } = filter;
        let filters = params![
            wallet_id,
            chain.map(ChainId::as_str),
            asset.map(AssetId::key),
            address_id,
            txid,
            direction.map(TxDirection::as_str),
            search.map(|text| text.to_ascii_lowercase()),
            encoded(party_matches),
        ];
        if chain.is_some() && txid.is_some() && cursor.is_none() {
            return Ok(TxPage { rows: self.unpaged(LIST_TX, filters, map)?, next_cursor: None });
        }
        let (rows, next_cursor) = self.page(LIST_PENDING, LIST, filters, cursor, map)?;
        Ok(TxPage { rows, next_cursor })
    }

    /// What a first page without a filter starts with.
    pub(crate) fn pending_sends(&self, wallet_id: i64) -> Result<Vec<TxRow>, StoreError> {
        let any = None::<i64>;
        self.unpaged(LIST_PENDING, params![wallet_id, any, any, any, any, any, any, any], map)
    }

    /// The newest, as many as a page has.
    pub(crate) fn newest_mined(
        &self,
        wallet_id: i64,
        chain: ChainId,
    ) -> Result<Vec<MinedTx>, StoreError> {
        sql::all(self.connection, MINED, params![wallet_id, chain.as_str(), TX_PAGE_SIZE], |row| {
            Ok(MinedTx { txid: row.get("txid")?, height: codec::int(row, HEIGHT)? })
        })
    }

    pub(crate) fn list_tx_groups(&self, filter: TxGroupFilter) -> Result<TxGroupPage, StoreError> {
        let TxGroupFilter {
            wallet_id,
            chain,
            asset,
            txid,
            direction,
            search,
            party_matches,
            cursor,
        } = filter;
        let filters = params![
            wallet_id,
            chain.map(ChainId::as_str),
            asset.map(AssetId::key),
            txid,
            direction.map(TxDirection::as_str),
            search.map(|text| text.to_ascii_lowercase()),
            encoded(party_matches),
        ];
        let lead = |row: &Row<'_>| {
            Ok(Lead {
                chain: row.get("chain")?,
                asset: row.get("asset")?,
                txid: row.get("txid")?,
                direction: codec::wire(row, DIRECTION, TxDirection::parse)?,
            })
        };
        let (leads, next_cursor) = if chain.is_some() && txid.is_some() && cursor.is_none() {
            (self.unpaged(GROUP_LIST_TX, filters, lead)?, None)
        } else {
            self.page(GROUP_LIST_PENDING, GROUP_LIST, filters, cursor, lead)?
        };

        let mut groups = Vec::with_capacity(leads.len());
        for lead in leads {
            let members = sql::all(
                self.connection,
                MEMBERS,
                params![lead.chain, lead.txid, wallet_id, lead.asset],
                |row| {
                    Ok(TxMember {
                        row: map(row)?,
                        is_counterparty_own: row.get("is_counterparty_own")?,
                    })
                },
            )?;
            groups.push(TxGroup { direction: lead.direction, members });
        }
        Ok(TxGroupPage { groups, next_cursor })
    }

    /// Pending sends first, then newest first.
    fn unpaged<T>(
        &self,
        statement: &str,
        filters: &[&dyn ToSql],
        mut map: impl FnMut(&Row<'_>) -> Result<T, StoreError>,
    ) -> Result<Vec<T>, StoreError> {
        let mut found = sql::all(self.connection, statement, filters, |row| {
            Ok((row.get::<_, bool>("is_pending")?, position(row)?, map(row)?))
        })?;
        found.sort_unstable_by_key(|&(is_pending, position, _)| Reverse((is_pending, position)));
        Ok(found.into_iter().map(|(.., item)| item).collect())
    }

    /// `settled` binds the position and the limit after `filters`. The first page starts with every
    /// pending send, and no other has one.
    fn page<T>(
        &self,
        pending: &str,
        settled: &str,
        filters: &[&dyn ToSql],
        cursor: Option<PageCursor>,
        mut map: impl FnMut(&Row<'_>) -> Result<T, StoreError>,
    ) -> Result<(Vec<T>, Option<PageCursor>), StoreError> {
        let mut found =
            if cursor.is_none() { self.unpaged(pending, filters, &mut map)? } else { Vec::new() };
        let from = cursor.unwrap_or(PageCursor::START);
        let page = params![from.sort_time, from.id, TX_PAGE_SIZE + 1];
        let page = params_from_iter(filters.iter().chain(page));
        let mut rows =
            sql::all(self.connection, settled, page, |row| Ok((position(row)?, map(row)?)))?;

        let wanted = TX_PAGE_SIZE as usize;
        let next_cursor = if rows.len() > wanted {
            rows.truncate(wanted);
            rows.last().map(|&(position, _)| position)
        } else {
            None
        };
        found.extend(rows.into_iter().map(|(_, item)| item));
        Ok((found, next_cursor))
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
