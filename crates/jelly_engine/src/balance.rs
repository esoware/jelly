use std::collections::BTreeMap;

use jelly_core::{Amount, AssetId, BalanceUpdate, CoreError, HeldReason};
use jelly_store::AssetBalance;
use serde::Serialize;

use crate::WalletEngine;

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldAmount {
    pub reason: HeldReason,
    pub amount: Amount,
}

fn held_amounts(held: BTreeMap<HeldReason, Amount>) -> Vec<HeldAmount> {
    held.into_iter().map(|(reason, amount)| HeldAmount { reason, amount }).collect()
}

/// No write time, because each pass restates the balance and its age is the chain's sync
/// state.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BalanceRecord {
    pub address_id: i64,
    pub asset: AssetId,
    /// With all that is held.
    pub amount: Amount,
    /// What can't be spent now, and why.
    pub held: Vec<HeldAmount>,
}

impl From<BalanceUpdate> for BalanceRecord {
    fn from(row: BalanceUpdate) -> Self {
        let BalanceUpdate { address_id, asset, balance, held } = row;
        Self { address_id, asset, amount: balance, held: held_amounts(held) }
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetTotal {
    pub asset: AssetId,
    pub amount: Amount,
    pub held: Vec<HeldAmount>,
}

impl WalletEngine {
    pub async fn list_balances(&self) -> Result<Vec<BalanceRecord>, CoreError> {
        let session = self.require_session().await?;
        let keyless_ids = self.keyless_ids().await?;
        let rows = self.inner.store.list_balances(session.wallet_id()).await?;
        let is_ours = |row: &BalanceUpdate| !keyless_ids.contains(&row.address_id);
        Ok(rows.into_iter().filter(is_ours).map(BalanceRecord::from).collect())
    }

    pub async fn list_balance_totals(&self) -> Result<Vec<AssetTotal>, CoreError> {
        let session = self.require_session().await?;
        let keyless_ids = self.keyless_ids().await?;
        let totals = self.inner.store.balance_totals(session.wallet_id(), keyless_ids).await?;
        let total = |(asset, AssetBalance { amount, held })| AssetTotal {
            asset,
            amount,
            held: held_amounts(held),
        };
        Ok(totals.into_iter().map(total).collect())
    }

    /// The addresses whose last known balances no pass reads again and no payment can spend.
    async fn keyless_ids(&self) -> Result<Vec<i64>, CoreError> {
        let keyless = self.list_mismatched_addresses().await?;
        Ok(keyless.into_iter().map(|address| address.id).collect())
    }
}
