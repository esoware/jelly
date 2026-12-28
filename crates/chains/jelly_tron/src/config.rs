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
    /// Per list and address, so that one long history can't take a whole pass.
    pub history_pages: u32,
}

impl Default for TronConfig {
    fn default() -> Self {
        Self { expiration: Duration::from_secs(600), history_pages: 5 }
    }
}
