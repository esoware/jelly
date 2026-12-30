use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvmConfig {
    pub min_log_window_blocks: u64,
    pub max_forward_windows: usize,
    pub max_backfill_windows: usize,
    /// Longest a quiet address goes between indexer reads in a wallet of up to ten. Catches
    /// activity that nets out between passes, such as tokens an approved spender takes straight
    /// back. A free Etherscan key allows 100,000 requests a day.
    pub history_sweep: Duration,
}

impl Default for EvmConfig {
    fn default() -> Self {
        Self {
            min_log_window_blocks: 32,
            max_forward_windows: 8,
            max_backfill_windows: 4,
            history_sweep: Duration::from_secs(600),
        }
    }
}
