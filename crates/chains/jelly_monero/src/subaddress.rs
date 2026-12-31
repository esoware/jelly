use monero_address::SubaddressIndex;
use zeroize::Zeroize;

/// `SubaddressIndex` can't represent the primary address, `(0, 0)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Zeroize)]
pub(crate) struct Subaddress {
    pub major: u32,
    pub minor: u32,
}

/// Counts, where a [`Subaddress`] has indexes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lookahead {
    pub major: u32,
    pub minor: u32,
}

impl Lookahead {
    pub(crate) const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }
}

impl Subaddress {
    pub(crate) const PRIMARY: Self = Self::new(0, 0);

    pub(crate) const fn new(major: u32, minor: u32) -> Self {
        Self { major, minor }
    }

    pub(crate) const fn account_primary(self) -> Self {
        Self::new(self.major, 0)
    }

    pub(crate) const fn index(self) -> Option<SubaddressIndex> {
        SubaddressIndex::new(self.major, self.minor)
    }
}
