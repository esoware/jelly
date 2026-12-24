use std::time::Duration;

use crate::params::MEMPOOL_BLOCKS;

/// Defaults suit public remote nodes, which rate-limit wide block ranges.
#[derive(Debug, Clone)]
pub struct MoneroConfig {
    pub batch_blocks: u64,
    pub blocks_per_pass: u64,
    pub reorg_overlap_blocks: u64,
    pub checkpoint_interval: Duration,
    /// Monero limits weight, not inputs. wallet2 targets two thirds of the weight limit,
    /// which a ring of 16 reaches at about 145 inputs.
    pub max_inputs: usize,
    pub lookahead_major: u32,
    pub lookahead_minor: u32,
    pub max_payload_age_blocks: u64,
    /// The last three days of it pass without a resend, so no mempool can still hold a
    /// send by the time it's given up.
    pub abandon_after_blocks: u64,
}

impl Default for MoneroConfig {
    fn default() -> Self {
        Self {
            batch_blocks: 100,
            blocks_per_pass: 20_000,
            reorg_overlap_blocks: 10,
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
    pub(crate) const fn batch(&self) -> u64 {
        if self.batch_blocks == 0 { 1 } else { self.batch_blocks }
    }

    pub(crate) const fn pass_blocks(&self) -> u64 {
        if self.blocks_per_pass == 0 { 1 } else { self.blocks_per_pass }
    }

    pub(crate) const fn resend_blocks(&self) -> u64 {
        self.abandon_after_blocks.saturating_sub(MEMPOOL_BLOCKS)
    }

    pub(crate) const fn inputs(&self) -> usize {
        if self.max_inputs == 0 { 1 } else { self.max_inputs }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fee::estimate_weight;
    use crate::params::REORG_WINDOW;

    #[test]
    fn the_default_overlap_fits_inside_the_reorg_window() {
        let config = MoneroConfig::default();
        assert!(
            config.reorg_overlap_blocks <= REORG_WINDOW,
            "an overlap wider than the window remembers cannot locate a fork"
        );
    }

    /// The target is wallet2's `TX_WEIGHT_TARGET`, two thirds of the relay limit. That
    /// limit is half the 300000-byte minimum full reward zone less 600 bytes, or 149400.
    #[test]
    fn the_default_input_ceiling_fits_wallet2s_weight_target() {
        let target = 99_600u64;
        let inputs = MoneroConfig::default().inputs();
        assert!(estimate_weight(inputs) <= target);
        assert!(inputs > 16, "the output limit of 16 is not an input limit");
    }

    #[test]
    fn a_configuration_mistake_is_clamped_rather_than_used() {
        let zeroed = MoneroConfig {
            batch_blocks: 0,
            blocks_per_pass: 0,
            max_inputs: 0,
            ..Default::default()
        };
        assert_eq!(zeroed.batch(), 1);
        assert_eq!(zeroed.pass_blocks(), 1);
        assert_eq!(zeroed.inputs(), 1);
    }
}
