//! Rent is no longer collected, but a transaction that would leave an account below its
//! rent-exempt minimum fails.

use parking_lot::Mutex;

const ACCOUNT_STORAGE_OVERHEAD_BYTES: u64 = 128;

/// The rate before SIMD-0437 steps it down toward 696, so figures from it are ceilings.
const LAMPORTS_PER_BYTE_CEILING: u64 = 6_960;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RentQuote {
    lamports: u64,
    is_ceiling: bool,
}

impl RentQuote {
    pub(crate) const fn lamports(self) -> u64 {
        self.lamports
    }

    pub(crate) const fn is_ceiling(self) -> bool {
        self.is_ceiling
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RentRate {
    lamports_per_byte: u64,
    is_ceiling: bool,
}

impl RentRate {
    pub(crate) const fn minimum(self, bytes: u64) -> RentQuote {
        let bytes = bytes + ACCOUNT_STORAGE_OVERHEAD_BYTES;
        let lamports = self.lamports_per_byte.saturating_mul(bytes);
        RentQuote { lamports, is_ceiling: self.is_ceiling }
    }
}

/// The rate steps down at feature activations, so the newest answer counts. The last one stands in
/// for a read that failed.
#[derive(Debug, Default)]
pub(crate) struct RentCache {
    lamports_per_byte: Mutex<Option<u64>>,
}

impl RentCache {
    /// `answered` is the minimum for an account without data, which pays for the overhead alone.
    pub(crate) fn newest(&self, answered: Option<u64>) -> RentRate {
        let mut known = self.lamports_per_byte.lock();
        if let Some(lamports) = answered {
            *known = Some(lamports.div_ceil(ACCOUNT_STORAGE_OVERHEAD_BYTES));
        }
        known.map_or(
            RentRate { lamports_per_byte: LAMPORTS_PER_BYTE_CEILING, is_ceiling: true },
            |lamports_per_byte| RentRate { lamports_per_byte, is_ceiling: false },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::usdc;

    #[test]
    fn the_ceiling_is_the_pre_simd_0437_figure_for_the_two_sizes_that_matter() {
        let ceiling = RentCache::default().newest(None);
        assert_eq!(ceiling.minimum(0), RentQuote { lamports: 890_880, is_ceiling: true });
        assert_eq!(ceiling.minimum(usdc().account_bytes()).lamports(), 2_039_280);
    }

    /// 650,240 is the first step of SIMD-0437, and 1,488,440 what a recorded transfer paid then.
    #[test]
    fn one_answer_prices_every_size_until_a_newer_one() {
        let rents = RentCache::default();
        let bytes = usdc().account_bytes();
        assert_eq!(rents.newest(Some(890_880)).minimum(bytes).lamports(), 2_039_280);
        let lowered = rents.newest(Some(650_240));
        assert_eq!(lowered.minimum(0), RentQuote { lamports: 650_240, is_ceiling: false });
        assert_eq!(lowered.minimum(bytes).lamports(), 1_488_440);
        assert_eq!(rents.newest(None), lowered, "the last answer stands in for a failed read");
        assert_eq!(rents.newest(Some(u64::MAX)).minimum(bytes).lamports(), u64::MAX);
    }
}
