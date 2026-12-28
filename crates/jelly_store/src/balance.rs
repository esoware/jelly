use std::collections::BTreeMap;

use jelly_core::{Amount, AssetId, BalanceUpdate, HeldReason};
use rusqlite::{Row, params};

use crate::address::ADDRESS;
use crate::codec::{self, Column};
use crate::error::{Classify as _, StoreError};
use crate::sql::{self, statements};
use crate::store::{Reader, Writer};

const BALANCE: &str = "balance";

statements! {
    /// Every pass states every balance again.
    UPSERT =
        "INSERT INTO balances (address_id, asset, amount) VALUES (?1, ?2, ?3) \
         ON CONFLICT (address_id, asset) DO UPDATE SET amount = excluded.amount \
         WHERE amount <> excluded.amount";

    /// Driving from `addresses` lets the unique address index supply the order.
    LIST =
        "SELECT a.id AS address_id, b.asset AS asset, b.amount AS amount \
         FROM addresses a JOIN balances b ON b.address_id = a.id \
         WHERE a.wallet_id = ?1 \
         ORDER BY a.chain ASC, a.address ASC, b.asset ASC";

    /// Leaves out what the user hid, which `LIST` keeps so no address with funds looks empty.
    TOTALS =
        "SELECT a.id AS address_id, b.asset AS asset, b.amount AS amount \
         FROM addresses a JOIN balances b ON b.address_id = a.id \
         WHERE a.wallet_id = ?1 \
           AND NOT EXISTS (SELECT 1 FROM hidden_assets h \
             WHERE h.wallet_id = a.wallet_id AND h.asset = b.asset)";

    HELD =
        "SELECT h.address_id AS address_id, h.asset AS asset, h.reason AS reason, \
         h.amount AS amount \
         FROM addresses a JOIN held_balances h ON h.address_id = a.id \
         WHERE a.wallet_id = ?1";

    HELD_AT =
        "SELECT address_id, asset, reason, amount FROM held_balances \
         WHERE address_id = ?1 AND asset = ?2";

    RELEASE = "DELETE FROM held_balances WHERE address_id = ?1 AND asset = ?2";

    HOLD =
        "INSERT INTO held_balances (address_id, asset, reason, amount) VALUES (?1, ?2, ?3, ?4)";
}

const ASSET: Column = Column::new(BALANCE, "asset");
const AMOUNT: Column = Column::new(BALANCE, "amount");
const REASON: Column = Column::new(BALANCE, "reason");

/// What the addresses of a wallet hold of one asset together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetBalance {
    pub amount: Amount,
    pub held: BTreeMap<HeldReason, Amount>,
}

type HeldRow = (i64, AssetId, HeldReason, Amount);

fn map(row: &Row<'_>) -> Result<BalanceUpdate, StoreError> {
    Ok(BalanceUpdate::new(
        row.get("address_id")?,
        codec::wire(row, ASSET, AssetId::parse_key)?,
        codec::amount(row, AMOUNT)?,
    ))
}

fn map_held(row: &Row<'_>) -> Result<HeldRow, StoreError> {
    let asset = codec::wire(row, ASSET, AssetId::parse_key)?;
    let reason = codec::wire(row, REASON, HeldReason::parse)?;
    Ok((row.get("address_id")?, asset, reason, codec::amount(row, AMOUNT)?))
}

fn add(asset: AssetId, sum: &mut Amount, amount: Amount) -> Result<(), StoreError> {
    *sum = asset
        .checked_add(*sum, amount)
        .ok_or(StoreError::Overflow { entity: BALANCE, column: AMOUNT.name() })?;
    Ok(())
}

impl Reader<'_> {
    pub(crate) fn list_balances(&self, wallet_id: i64) -> Result<Vec<BalanceUpdate>, StoreError> {
        self.balances(LIST, wallet_id)
    }

    fn balances(
        &self,
        statement: &'static str,
        wallet_id: i64,
    ) -> Result<Vec<BalanceUpdate>, StoreError> {
        let mut held: BTreeMap<(i64, AssetId), BTreeMap<HeldReason, Amount>> = BTreeMap::new();
        for (address_id, asset, reason, amount) in
            sql::all(self.connection, HELD, params![wallet_id], map_held)?
        {
            held.entry((address_id, asset)).or_default().insert(reason, amount);
        }
        let mut rows = sql::all(self.connection, statement, params![wallet_id], map)?;
        for row in &mut rows {
            row.held = held.remove(&(row.address_id, row.asset)).unwrap_or_default();
        }
        Ok(rows)
    }

    /// Sums in Rust because `SQLite` has no integer wide enough for these amounts.
    pub(crate) fn balance_totals(
        &self,
        wallet_id: i64,
        without_address_ids: &[i64],
    ) -> Result<BTreeMap<AssetId, AssetBalance>, StoreError> {
        let mut totals: BTreeMap<AssetId, AssetBalance> = BTreeMap::new();
        for BalanceUpdate { address_id, asset, balance, held } in
            self.balances(TOTALS, wallet_id)?
        {
            if without_address_ids.contains(&address_id) {
                continue;
            }
            let total = totals.entry(asset).or_default();
            add(asset, &mut total.amount, balance)?;
            for (reason, amount) in held {
                add(asset, total.held.entry(reason).or_default(), amount)?;
            }
        }
        Ok(totals)
    }
}

impl Writer<'_> {
    /// Whether it differs from what was stored.
    pub(crate) fn put_balance(&self, update: &BalanceUpdate) -> Result<bool, StoreError> {
        let changed = sql::run(
            self.connection,
            UPSERT,
            params![update.address_id, update.asset.key(), codec::amount_to_blob(update.balance)],
        )
        .referring_to(ADDRESS, update.address_id)?;
        let asset = update.asset.key();
        let place = params![update.address_id, asset];
        let stored: BTreeMap<HeldReason, Amount> =
            sql::all(self.connection, HELD_AT, place, map_held)?
                .into_iter()
                .map(|(_, _, reason, amount)| (reason, amount))
                .collect();
        if stored == update.held {
            return Ok(changed > 0);
        }
        sql::run(self.connection, RELEASE, place)?;
        for (reason, amount) in &update.held {
            let amount = codec::amount_to_blob(*amount);
            let row = params![update.address_id, asset, reason.as_str(), amount];
            sql::run(self.connection, HOLD, row)?;
        }
        Ok(true)
    }
}
