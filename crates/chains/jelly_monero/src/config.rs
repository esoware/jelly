use std::time::Duration;

use crate::params::MEMPOOL_BLOCKS;
use crate::subaddress::Lookahead;

/// The default `batch_blocks`.
pub(crate) const BATCH_BLOCKS: usize = 100;

/// Defaults suit public remote nodes, which rate-limit wide block ranges.
#[derive(Debug, Clone)]
pub struct MoneroConfig {
    /// The most in one request for blocks already read, and in the first ones.
    pub batch_blocks: u64,
    pub max_batch_blocks: u64,
    pub blocks_per_pass: u64,
    pub checkpoint_interval: Duration,
    /// Monero limits weight, not inputs. wallet2 targets two thirds of the weight limit,
    /// which a ring of 16 reaches at about 145 inputs.
    pub max_inputs: usize,
    pub lookahead_major: u32,
    pub lookahead_minor: u32,
    pub max_payload_age_blocks: u64,
    /// Resends stop `MEMPOOL_BLOCKS` earlier, so no mempool still holds a send given up.
    pub abandon_after_blocks: u64,
}

impl Default for MoneroConfig {
    fn default() -> Self {
        Self {
            batch_blocks: BATCH_BLOCKS as u64,
            max_batch_blocks: 1_000,
            blocks_per_pass: 20_000,
            checkpoint_interval: Duration::from_secs(30),
            max_inputs: 140,
            lookahead_major: 10,
            lookahead_minor: 200,
            max_payload_age_blocks: 60,
            abandon_after_blocks: 2_880,
        }
    }
}

impl MoneroConfig {
    pub(crate) const fn lookahead(&self) -> Lookahead {
        Lookahead::new(self.lookahead_major, self.lookahead_minor)
    }

    pub(crate) const fn resend_blocks(&self) -> u64 {
        self.abandon_after_blocks.saturating_sub(MEMPOOL_BLOCKS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fee::estimate_weight;

    /// The target is wallet2's `TX_WEIGHT_TARGET`, two thirds of the relay limit. That
    /// limit is half the 300000-byte minimum full reward zone less 600 bytes, or 149400.
    #[test]
    fn the_default_input_ceiling_fits_wallet2s_weight_target() {
        let target = 99_600u64;
        let inputs = MoneroConfig::default().max_inputs;
        assert!(estimate_weight(inputs) <= target);
        assert!(inputs > 16, "the output limit of 16 is not an input limit");
    }
}
