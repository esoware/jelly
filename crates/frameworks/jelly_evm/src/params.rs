use std::time::Duration;

use jelly_core::{AssetId, ChainId, CustomFee, TokenId};

#[derive(Debug, Clone, Copy)]
pub struct EvmParams {
    pub chain: ChainId,
    pub chain_id: u64,
    /// The fee form, which decides the fields an error can name.
    pub custom_fee: Option<CustomFee>,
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
    /// The most an automatic fee tips, because a tip is the one part of it a node can inflate.
    pub max_priority_fee_wei: u128,
    /// What a token transfer costs more when it fills an empty balance.
    pub new_slot_gas: u64,
    /// EIP-7825's cap, above which the network refuses a transaction.
    pub max_tx_gas: Option<u64>,
    /// Depth at which a tracked send stops being watched and a nonce another
    /// transaction took counts as final.
    pub confirmations_target: u32,
    /// Balances are read at the tip a pass starts from, not at whatever block the node that answers
    /// is at. Only where the shipped endpoints serve the state of a tip another one just reported.
    pub reads_balances_at_tip: bool,
    /// The most blocks a new read of the logs goes back over, where a shipped endpoint serves only
    /// the newest ones.
    pub max_rescan_blocks: Option<u64>,
    /// The widest `eth_getLogs` window and the one the adapter starts at.
    pub log_window_blocks: u64,
    /// Where the walk over the logs of the listed tokens stops. A history service is read from
    /// genesis.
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

    pub(crate) const fn blocks_in(&self, secs: u64) -> u64 {
        (secs * 1_000).div_ceil(self.block_millis)
    }

    /// The newest blocks a pass reads again, for a reorganization, and because a gateway can pair the
    /// height of one node with the logs of another that trails it.
    pub fn rescan_overlap_blocks(&self) -> u64 {
        let wanted = self.blocks_in(RESCAN_SECS).max(self.confirmations_target.into());
        self.max_rescan_blocks.map_or(wanted, |most| wanted.min(most))
    }

    pub const fn indexer_lag_blocks(&self) -> u64 {
        self.blocks_in(INDEXER_LAG_SECS)
    }

    pub(crate) const fn made_at(&self, height: u64, tip: u64, now_unix_secs: i64) -> i64 {
        let age_millis = tip.saturating_sub(height).saturating_mul(self.block_millis);
        now_unix_secs.saturating_sub_unsigned(age_millis / 1_000)
    }
}

const RESCAN_SECS: u64 = 60;

/// Routescan has listed a transfer more than two minutes late. A block counted as read before
/// the service lists it is never asked for again, so this errs far on the long side.
const INDEXER_LAG_SECS: u64 = 3_600;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::NETWORKS;

    /// Nodes that trail one another do so by seconds, whatever a network's blocks take.
    #[test]
    fn the_newest_blocks_are_read_again_for_at_least_a_minute_or_as_long_as_the_network_allows() {
        for params in NETWORKS {
            let reread = params.rescan_overlap_blocks() * params.block_millis / 1_000;
            let least = if params.max_rescan_blocks.is_some() { 15 } else { 60 };
            assert!(reread >= least, "{:?}: {reread} seconds", params.chain);
            assert!(params.rescan_overlap_blocks() < params.log_window_blocks);
        }
    }

    #[test]
    fn a_settled_send_is_as_deep_as_a_trailing_node_is_behind() {
        for params in NETWORKS {
            let depth = u64::from(params.confirmations_target) * params.block_millis;
            assert!(depth >= 5_000, "{:?}: {depth} ms", params.chain);
        }
    }

    #[test]
    fn the_indexer_lag_is_the_same_wall_clock_on_every_network() {
        for params in NETWORKS {
            let seconds = |blocks: u64| blocks * params.block_millis / 1_000;
            assert!(seconds(params.indexer_lag_blocks()) >= INDEXER_LAG_SECS, "{:?}", params.chain);
        }
    }
}
