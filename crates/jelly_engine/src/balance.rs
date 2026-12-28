use jelly_core::{Amount, AssetId, CoreError};
use jelly_store::BalanceRow;
use serde::Serialize;

use crate::WalletEngine;

/// No write time, because each pass restates the balance and its age is the chain's sync
/// state.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BalanceRecord {
    pub address_id: i64,
    pub asset: AssetId,
    pub amount: Amount,
}

impl From<BalanceRow> for BalanceRecord {
    fn from(row: BalanceRow) -> Self {
        Self { address_id: row.address_id, asset: row.asset, amount: row.amount }
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetTotal {
    pub asset: AssetId,
    pub amount: Amount,
}

impl WalletEngine {
    pub async fn list_balances(&self) -> Result<Vec<BalanceRecord>, CoreError> {
        let session = self.require_session().await?;
        let keyless_ids = self.keyless_ids().await?;
        let rows = self.inner.store.list_balances(session.wallet_id()).await?;
        let is_ours = |row: &BalanceRow| !keyless_ids.contains(&row.address_id);
        Ok(rows.into_iter().filter(is_ours).map(BalanceRecord::from).collect())
    }

    pub async fn list_balance_totals(&self) -> Result<Vec<AssetTotal>, CoreError> {
        let session = self.require_session().await?;
        let keyless_ids = self.keyless_ids().await?;
        let totals = self.inner.store.balance_totals(session.wallet_id(), keyless_ids).await?;
        Ok(totals.into_iter().map(|(asset, amount)| AssetTotal { asset, amount }).collect())
    }

    /// The addresses whose last known balances no pass reads again and no payment can spend.
    async fn keyless_ids(&self) -> Result<Vec<i64>, CoreError> {
        let keyless = self.list_mismatched_addresses().await?;
        Ok(keyless.into_iter().map(|address| address.id).collect())
    }
}
