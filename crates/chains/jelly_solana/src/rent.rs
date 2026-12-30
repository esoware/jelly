//! Rent is no longer collected, but a transaction that would leave an account below its
//! rent-exempt minimum fails.

const ACCOUNT_STORAGE_OVERHEAD_BYTES: u64 = 128;

/// The rate before SIMD-0437 steps it down toward 696, so figures from it are ceilings.
const LAMPORTS_PER_BYTE_YEAR_CEILING: u64 = 6_960;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RentQuote {
    lamports: u64,
    is_ceiling: bool,
}

impl RentQuote {
    pub(crate) fn new(bytes: u64, answered: Option<u64>) -> Self {
        let ceiling = (bytes + ACCOUNT_STORAGE_OVERHEAD_BYTES) * LAMPORTS_PER_BYTE_YEAR_CEILING;
        Self { lamports: answered.unwrap_or(ceiling), is_ceiling: answered.is_none() }
    }

    pub(crate) const fn lamports(self) -> u64 {
        self.lamports
    }

    pub(crate) const fn is_ceiling(self) -> bool {
        self.is_ceiling
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::usdc;

    #[test]
    fn the_ceiling_is_the_pre_simd_0437_figure_for_the_two_sizes_that_matter() {
        assert_eq!(RentQuote::new(0, None).lamports(), 890_880);
        assert_eq!(RentQuote::new(usdc().account_bytes(), None).lamports(), 2_039_280);
    }

    #[test]
    fn a_quote_says_whether_the_node_answered() {
        assert!(RentQuote::new(0, None).is_ceiling());
        let answered = RentQuote::new(0, Some(890_000));
        assert_eq!((answered.lamports(), answered.is_ceiling()), (890_000, false));
    }
}
