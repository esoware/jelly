use std::collections::BTreeMap;

use jelly_core::{Amount, AssetId, BalanceUpdate};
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
        "INSERT INTO balances (address_id, asset, amount, updated_at) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (address_id, asset) DO UPDATE SET \
           amount = excluded.amount, updated_at = excluded.updated_at \
         WHERE amount <> excluded.amount";

    /// Driving from `addresses` lets the unique address index supply the order.
    LIST =
        "SELECT a.id AS address_id, b.asset AS asset, b.amount AS amount \
         FROM addresses a JOIN balances b ON b.address_id = a.id \
         WHERE a.wallet_id = ?1 \
         ORDER BY a.chain ASC, a.address ASC, b.asset ASC";

    /// Leaves out what the user hid, which `LIST` keeps so no address with funds looks empty.
    TOTALS =
        "SELECT b.asset AS asset, b.amount AS amount \
         FROM addresses a JOIN balances b ON b.address_id = a.id \
         WHERE a.wallet_id = ?1 \
           AND NOT EXISTS (SELECT 1 FROM hidden_assets h \
             WHERE h.wallet_id = a.wallet_id AND h.asset = b.asset)";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceRow {
    pub address_id: i64,
    pub asset: AssetId,
    pub amount: Amount,
}

const ASSET: Column = Column::new(BALANCE, "asset");
const AMOUNT: Column = Column::new(BALANCE, "amount");

fn map(row: &Row<'_>) -> Result<BalanceRow, StoreError> {
    Ok(BalanceRow {
        address_id: row.get("address_id")?,
        asset: codec::wire(row, ASSET, AssetId::parse_key)?,
        amount: codec::amount(row, AMOUNT)?,
    })
}

impl Reader<'_> {
    pub(crate) fn list_balances(&self, wallet_id: i64) -> Result<Vec<BalanceRow>, StoreError> {
        sql::all(self.connection, LIST, params![wallet_id], map)
    }

    /// Sums in Rust because `SQLite` has no integer wide enough for these amounts.
    pub(crate) fn balance_totals(
        &self,
        wallet_id: i64,
    ) -> Result<BTreeMap<AssetId, Amount>, StoreError> {
        let rows = sql::all(self.connection, TOTALS, params![wallet_id], |row| {
            Ok((codec::wire(row, ASSET, AssetId::parse_key)?, codec::amount(row, AMOUNT)?))
        })?;
        let mut totals: BTreeMap<AssetId, Amount> = BTreeMap::new();
        for (asset, amount) in rows {
            let running = totals.entry(asset).or_insert(Amount::ZERO);
            *running = asset
                .checked_add(*running, amount)
                .ok_or(StoreError::Overflow { entity: BALANCE, column: AMOUNT.name() })?;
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
            params![
                update.address_id,
                update.asset.key(),
                codec::amount_to_blob(update.balance),
                self.now_unix_secs,
            ],
        )
        .referring_to(ADDRESS, update.address_id)?;
        Ok(changed > 0)
    }
}
