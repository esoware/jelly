use std::time::Duration;

use jelly_core::{AssetId, ChainId};

pub(crate) const CHAIN: ChainId = ChainId::Tron;

pub(crate) const TRX: AssetId = AssetId::Native(CHAIN);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TronConfig {
    /// Counted from the head block's time.
    ///
    /// Longer than `createtransaction`'s 60 seconds, which is tight for reading a preview, and
    /// short so an abandoned transaction can't land long after.
    pub expiration: Duration,
    pub forward_pages: u32,
    pub backfill_pages: u32,
}

impl Default for TronConfig {
    fn default() -> Self {
        Self { expiration: Duration::from_secs(600), forward_pages: 2, backfill_pages: 3 }
    }
}
