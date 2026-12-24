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

    pub(crate) fn page_size(&self) -> u32 {
        self.signature_page_size.clamp(1, Self::MAX_SIGNATURE_PAGE)
    }

    pub(crate) fn pages_per_pass(&self) -> u32 {
        self.page_budget.max(1)
    }

    pub(crate) fn batch_size(&self) -> usize {
        self.max_batch.max(1) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_budget_is_clamped_into_the_range_the_protocol_allows() {
        let zeroed = SolanaConfig {
            signature_page_size: 0,
            page_budget: 0,
            max_batch: 0,
            ..SolanaConfig::default()
        };
        assert_eq!(zeroed.page_size(), 1);
        assert_eq!(zeroed.pages_per_pass(), 1);
        assert_eq!(zeroed.batch_size(), 1);

        let huge = SolanaConfig { signature_page_size: u32::MAX, ..SolanaConfig::default() };
        assert_eq!(huge.page_size(), SolanaConfig::MAX_SIGNATURE_PAGE);
    }
}
