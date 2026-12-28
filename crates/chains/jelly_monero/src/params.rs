use std::ops::RangeInclusive;

use jelly_core::{AssetId, ChainId, ReservationSlot, ScanStream};

use crate::error::MoneroError;

pub(crate) const CHAIN: ChainId = ChainId::Monero;

pub(crate) const fn check_chain(chain: ChainId) -> Result<(), MoneroError> {
    if matches!(chain, CHAIN) { Ok(()) } else { Err(MoneroError::ForeignChain { chain }) }
}

pub(crate) const ASSET: AssetId = AssetId::Native(CHAIN);

/// The fee is per unit of weight, which for this adapter's two-output transactions is
/// the size in bytes.
pub(crate) const FEE_RATE_UNIT: &str = "piconero/B";

pub(crate) const LOCK_WINDOW: u64 = 10;
const _: () = assert!(
    LOCK_WINDOW == 10 && monero_wallet::DEFAULT_LOCK_WINDOW == 10,
    "The lock window and the monero-wallet default must both be ten blocks."
);

pub(crate) const RING_LEN: u8 = 16;

/// Mirrors `monero-wallet` 0.2's own limit, which is what refuses a newer block. This
/// constant only names the version in [`crate::MoneroError::ProtocolTooNew`].
pub(crate) const MAX_HARDFORK_VERSION: u8 = 16;

/// The first block of [`MAX_HARDFORK_VERSION`], from monerod's fork table.
pub(crate) const LAST_HARDFORK_BLOCK: u64 = 2_689_608;

/// A deeper reorg falls back to a rescan from the birthday. Mainnet has never
/// reorganized anywhere near this deep.
pub(crate) const REORG_WINDOW: u64 = 128;

/// Undone on one node's word. Mainnet's deepest reorg took 18 blocks, in September 2025.
pub(crate) const TRUSTED_REORG_BLOCKS: u64 = 20;

/// monerod's `CRYPTONOTE_MEMPOOL_TX_LIVETIME`, three days.
pub(crate) const MEMPOOL_BLOCKS: u64 = 2_160;

/// monerod's `CRYPTONOTE_MEMPOOL_TX_FROM_ALT_BLOCK_LIVETIME`, a week.
pub(crate) const RETURNED_TX_BLOCKS: u64 = 5_040;

/// Twenty minutes. No two nodes hold the same transactions, and passes ask different ones.
pub(crate) const UNMINED_GRACE_BLOCKS: u64 = 10;

pub(crate) const BLOCKS_A_DAY: u64 = 720;

/// monerod's `RESTRICTED_TRANSACTIONS_COUNT`, the most a restricted node takes in one
/// `get_transactions`.
pub(crate) const MAX_ASKED_TRANSACTIONS: usize = 100;

/// monerod's `COMMAND_RPC_GET_BLOCKS_FAST_MAX_TX_COUNT`. The rest takes another request.
pub(crate) const MAX_ANSWER_TRANSACTIONS: u64 = 20_000;

/// From June 2018. Trezor firmware 2.0.8 brought the derivation of a Monero account from a BIP-39
/// phrase in October 2018, so nothing was paid to one before.
pub(crate) const FIRST_DERIVED_BLOCK: u64 = 1_600_000;

/// From January 2017. `monero-wallet` reads `RingCT` outputs only, and no block before has any.
pub(crate) const FIRST_RINGCT_BLOCK: u64 = 1_220_516;

/// wallet2's `get_approximate_blockchain_height`, which counts from the last hard fork, with 90
/// days on each side instead of wallet2's 30, for a clock set wrong.
pub(crate) fn height_range_at(unix_secs: i64) -> RangeInclusive<u64> {
    const FORK_HEIGHT: i64 = LAST_HARDFORK_BLOCK.cast_signed();
    const FORK_SECS: i64 = 1_656_629_118;
    const BLOCK_SECS: i64 = 120;
    const ROLLED_BACK_BLOCKS: i64 = 33_600;
    const MARGIN_BLOCKS: i64 = 90 * 24 * 3_600 / BLOCK_SECS;
    let since_fork = unix_secs.saturating_sub(FORK_SECS).div_euclid(BLOCK_SECS);
    let likely = since_fork + FORK_HEIGHT - ROLLED_BACK_BLOCKS;
    let at_least_zero = |height: i64| u64::try_from(height).unwrap_or_default();
    at_least_zero(likely - MARGIN_BLOCKS)..=at_least_zero(likely + MARGIN_BLOCKS)
}

pub(crate) const SCAN_STREAM: ScanStream = ScanStream::MoneroScan;

pub(crate) const SENDS_SLOT: ReservationSlot = ReservationSlot::MoneroSends;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::SPEC;

    #[test]
    fn what_the_interface_calls_settled_is_the_lock_window() {
        assert_eq!(u64::from(SPEC.settled_confirmations), LOCK_WINDOW);
    }

    /// Heights and timestamps of mainnet blocks.
    #[test]
    fn a_block_is_within_the_heights_estimated_for_its_time() {
        for (height, unix_secs) in [
            (1_220_516, 1_484_030_329),
            (1_600_000, 1_529_603_343),
            (2_000_000, 1_577_680_194),
            (2_500_000, 1_637_720_692),
            (3_000_000, 1_697_813_342),
            (3_500_000, 1_757_868_614),
            (3_837_000, 1_798_363_327),
        ] {
            let range = height_range_at(unix_secs);
            assert!(range.contains(&height), "block {height} in {range:?}");
            assert!(range.start() + 70_000 > height, "{range:?} starts long before {height}");
        }
    }

    #[test]
    fn a_clock_far_off_reads_as_no_block_or_a_late_one() {
        assert_eq!(height_range_at(0), 0..=0);
        assert_eq!(height_range_at(i64::MIN), 0..=0);
        assert!(*height_range_at(i64::MAX).start() > 1 << 50);
    }

    #[test]
    fn the_chain_guard_admits_this_chain_and_nothing_else() {
        check_chain(CHAIN).unwrap();
        assert!(matches!(
            check_chain(ChainId::Bitcoin),
            Err(MoneroError::ForeignChain { chain: ChainId::Bitcoin })
        ));
    }
}
