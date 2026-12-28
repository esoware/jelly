use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvmConfig {
    pub min_log_window_blocks: u64,
    /// Per pass, for the blocks from while the wallet was closed. The newest ones are read besides.
    pub max_forward_windows: usize,
    pub max_backfill_windows: usize,
    /// Longest a quiet address goes between indexer reads, unless the wallet has more than ten.
    /// Catches activity that nets out between passes, such as tokens an approved spender takes
    /// straight back.
    pub history_sweep: Duration,
    /// How long an unsigned build holds its nonce slot without a discard.
    pub reservation_ttl: Duration,
}

impl Default for EvmConfig {
    fn default() -> Self {
        Self {
            min_log_window_blocks: 32,
            max_forward_windows: 8,
            max_backfill_windows: 4,
            history_sweep: Duration::from_secs(600),
            reservation_ttl: Duration::from_mins(15),
        }
    }
}
