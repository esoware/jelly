use std::time::Duration;

use jelly_core::{AssetId, ChainId, TokenId};

#[derive(Debug, Clone, Copy)]
pub struct EvmParams {
    pub chain: ChainId,
    pub chain_id: u64,
    pub tokens: &'static [TokenId],
    pub token_standard: &'static str,
    /// The wrapped coin, where its contract is WETH9 or a copy. It logs a wrap as `Deposit` and an
    /// unwrap as `Withdrawal`, neither with a `Transfer`.
    pub weth9: Option<&'static str>,
    pub block_millis: u64,
    /// Least time between two passes woken by `newHeads`.
    pub watch_floor: Duration,
    pub fee_history_blocks: u64,
    pub min_priority_fee_wei: u128,
    /// For a network where a few large tips lift the sampled median far above the
    /// node's fee oracle.
    pub max_priority_fee_wei: Option<u128>,
    /// EIP-7825's cap, above which the network refuses a transaction.
    pub max_tx_gas: Option<u64>,
    /// Depth at which a tracked send stops being watched and a nonce another
    /// transaction took counts as final.
    pub confirmations_target: u32,
    /// The widest `eth_getLogs` window and the one the adapter starts at.
    pub log_window_blocks: u64,
    /// Where the log walk stops. A history service is read from genesis.
    pub backfill_floor: u64,
    /// The node logs native transfers, as Bor does, so the log walk finds native
    /// history without an indexer.
    pub has_native_transfer_logs: bool,
    /// The OP Stack charges an L1 data fee on top of gas. Its `GasPriceOracle`
    /// predeploy quotes it and receipts report it as `l1Fee`. Arbitrum folds the
    /// same cost into gas.
    pub has_l1_data_fee: bool,
    /// The shipped history service, such as Routescan, needs no key. The adapter never
    /// sends it the saved Etherscan key.
    pub has_keyless_history: bool,
}

impl EvmParams {
    pub const fn native(&self) -> AssetId {
        AssetId::Native(self.chain)
    }

    pub const fn symbol(&self) -> &'static str {
        self.chain.coin().symbol()
    }

    pub fn rescan_overlap_blocks(&self) -> u64 {
        u64::from(self.confirmations_target)
    }

    pub const fn indexer_lag_blocks(&self) -> u64 {
        (INDEXER_LAG_SECS * 1_000).div_ceil(self.block_millis)
    }

    /// About when the block at `height` was made, for a tip made now.
    pub(crate) const fn made_at(&self, height: u64, tip: u64, now_unix_secs: i64) -> i64 {
        let age_millis = tip.saturating_sub(height).saturating_mul(self.block_millis);
        now_unix_secs.saturating_sub_unsigned(age_millis / 1_000)
    }
}

/// Routescan has listed a transfer more than two minutes late. A block counted as read before
/// the service lists it is never asked for again, so this errs far on the long side.
const INDEXER_LAG_SECS: u64 = 3_600;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::NETWORKS;

    #[test]
    fn the_indexer_lag_is_the_same_wall_clock_on_every_network() {
        for params in NETWORKS {
            let seconds = |blocks: u64| blocks * params.block_millis / 1_000;
            assert!(seconds(params.indexer_lag_blocks()) >= INDEXER_LAG_SECS, "{:?}", params.chain);
        }
    }
}
