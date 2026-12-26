use jelly_core::{AssetId, ChainId};

pub(crate) const CHAIN: ChainId = ChainId::Solana;

pub(crate) const NATIVE: AssetId = AssetId::Native(CHAIN);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolanaConfig {
    pub signature_page_size: u32,
    pub page_budget: u32,
    /// Kept modest because providers have undocumented limits. Fixed-size batches ignore it
    /// and use at most six calls.
    pub max_batch: u32,
    /// A custom fee isn't held to this, because the user chose it.
    pub max_level_priority_fee_lamports: u64,
}

impl Default for SolanaConfig {
    fn default() -> Self {
        Self {
            signature_page_size: 100,
            page_budget: 3,
            max_batch: 26,
            max_level_priority_fee_lamports: 10_000_000,
        }
    }
}

impl SolanaConfig {
    pub(crate) const MAX_SIGNATURE_PAGE: u32 = 1_000;
}
