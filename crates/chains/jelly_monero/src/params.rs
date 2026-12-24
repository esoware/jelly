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

/// A deeper reorg falls back to a rescan from the birthday. Mainnet has never
/// reorganized anywhere near this deep.
pub(crate) const REORG_WINDOW: u64 = 128;

/// monerod drops a transaction from its mempool after three days,
/// `CRYPTONOTE_MEMPOOL_TX_LIVETIME`.
pub(crate) const MEMPOOL_BLOCKS: u64 = 2_160;

/// It keeps one from a block a reorganization removed for a week,
/// `CRYPTONOTE_MEMPOOL_TX_FROM_ALT_BLOCK_LIVETIME`.
pub(crate) const RETURNED_TX_BLOCKS: u64 = 5_040;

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

    #[test]
    fn the_chain_guard_admits_this_chain_and_nothing_else() {
        check_chain(CHAIN).unwrap();
        assert!(matches!(
            check_chain(ChainId::Bitcoin),
            Err(MoneroError::ForeignChain { chain: ChainId::Bitcoin })
        ));
    }
}
