use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvmConfig {
    pub min_log_window_blocks: u64,
    pub max_forward_windows: usize,
    pub max_backfill_windows: usize,
    /// Longest a quiet address goes between indexer reads. Catches activity that nets
    /// out between passes, such as tokens an approved spender takes straight back. A
    /// free Etherscan key allows 100,000 requests a day.
    pub history_sweep: Duration,
    /// How long an unsigned build holds its nonce slot without a discard.
    pub reservation_ttl: Duration,
    /// The estimate reflects state now, not at inclusion. An ERC-20 transfer to an
    /// address whose balance empties in between writes a fresh storage slot and costs
    /// about 20k more gas.
    pub gas_padding_pct: u64,
}

impl Default for EvmConfig {
    fn default() -> Self {
        Self {
            min_log_window_blocks: 32,
            max_forward_windows: 8,
            max_backfill_windows: 4,
            history_sweep: Duration::from_secs(600),
            reservation_ttl: Duration::from_mins(15),
            gas_padding_pct: 20,
        }
    }
}
