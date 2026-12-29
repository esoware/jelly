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
    UPSERT =
        "INSERT INTO balances (address_id, asset, amount, held, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (address_id, asset) DO UPDATE SET \
           amount = excluded.amount, held = excluded.held, updated_at = excluded.updated_at \
         WHERE amount <> excluded.amount OR held <> excluded.held";

    /// Driving from `addresses` lets the unique address index supply the order.
    LIST =
        "SELECT a.id AS address_id, b.asset AS asset, b.amount AS amount, b.held AS held \
         FROM addresses a JOIN balances b ON b.address_id = a.id \
         WHERE a.wallet_id = ?1 \
         ORDER BY a.chain ASC, a.address ASC, b.asset ASC";

    /// Leaves out what the user hid, which `LIST` keeps so no address with funds looks empty.
    TOTALS =
        "SELECT a.id AS address_id, b.asset AS asset, b.amount AS amount, b.held AS held \
         FROM addresses a JOIN balances b ON b.address_id = a.id \
         WHERE a.wallet_id = ?1 \
           AND NOT EXISTS (SELECT 1 FROM hidden_assets h \
             WHERE h.wallet_id = a.wallet_id AND h.asset = b.asset)";
}

/// What a wallet's addresses hold of one asset together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetBalance {
    pub amount: Amount,
    pub held: BTreeMap<HeldReason, Amount>,
}

const ASSET: Column = Column::new(BALANCE, "asset");
const AMOUNT: Column = Column::new(BALANCE, "amount");
const HELD: Column = Column::new(BALANCE, "held");

fn map(row: &Row<'_>) -> Result<BalanceUpdate, StoreError> {
    Ok(BalanceUpdate {
        address_id: row.get("address_id")?,
        asset: codec::wire(row, ASSET, AssetId::parse_key)?,
        balance: codec::amount(row, AMOUNT)?,
        held: codec::wire(row, HELD, |json| serde_json::from_str(json).ok())?,
    })
}

impl Reader<'_> {
    pub(crate) fn list_balances(&self, wallet_id: i64) -> Result<Vec<BalanceUpdate>, StoreError> {
        sql::all(self.connection, LIST, params![wallet_id], map)
    }

    /// Sums in Rust because `SQLite` has no integer wide enough for these amounts.
    pub(crate) fn balance_totals(
        &self,
        wallet_id: i64,
    ) -> Result<BTreeMap<AssetId, AssetBalance>, StoreError> {
        let mut totals: BTreeMap<AssetId, AssetBalance> = BTreeMap::new();
        for row in sql::all(self.connection, TOTALS, params![wallet_id], map)? {
            let add = |running: &mut Amount, amount| {
                *running = row
                    .asset
                    .checked_add(*running, amount)
                    .ok_or(StoreError::Overflow { entity: BALANCE, column: AMOUNT.name() })?;
                Ok::<_, StoreError>(())
            };
            let total = totals.entry(row.asset).or_default();
            add(&mut total.amount, row.balance)?;
            for (reason, amount) in row.held {
                add(total.held.entry(reason).or_default(), amount)?;
            }
        }
        Ok(totals)
    }
}

impl Writer<'_> {
    /// Whether it differs from what was stored, which every pass states again.
    pub(crate) fn put_balance(&self, update: &BalanceUpdate) -> Result<bool, StoreError> {
        let held = serde_json::to_string(&update.held)
            .map_err(|_| StoreError::Internal { context: "a held balance is not JSON" })?;
        let changed = sql::run(
            self.connection,
            UPSERT,
            params![
                update.address_id,
                update.asset.key(),
                codec::amount_to_blob(update.balance),
                held,
                self.now_unix_secs,
            ],
        )
        .referring_to(ADDRESS, update.address_id)?;
        Ok(changed > 0)
    }
}
