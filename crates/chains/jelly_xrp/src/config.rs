use jelly_core::{AssetId, ChainId};

pub(crate) const CHAIN: ChainId = ChainId::Xrp;
pub(crate) const XRP: AssetId = AssetId::Native(CHAIN);
pub(crate) const MAX_DROPS: u64 = 100_000_000_000_000_000;
pub(crate) const MAX_FEE_DROPS: u64 = 100_000;
// The owner reserve, which a deletion pays as its fee, has never exceeded 5 XRP.
pub(crate) const MAX_DELETION_FEE_DROPS: u64 = 5_000_000;
pub(crate) const RIPPLE_EPOCH_UNIX_SECONDS: i64 = 946_684_800;
pub(crate) const VALIDITY_LEDGERS: u32 = 20;
