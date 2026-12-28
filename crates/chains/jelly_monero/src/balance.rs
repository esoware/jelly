use jelly_core::Amount;

/// The coins that a send of the wallet takes count as reserved until a pass has read what the send
/// returns, which counts as confirming in their place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MoneroBalance {
    pub(crate) spendable: Amount,
    /// Too young to spend, or change that no block holds yet.
    pub(crate) confirming: Amount,
    /// Under a time lock, as every mining reward is for sixty blocks.
    pub(crate) maturing: Amount,
    /// Coins that a transaction on its way takes, such as one from another copy of the wallet.
    pub(crate) reserved: Amount,
}

impl MoneroBalance {
    pub const fn spendable(self) -> Amount {
        self.spendable
    }

    pub const fn total(self) -> Amount {
        sum(sum(self.spendable, self.locked()), self.reserved)
    }

    pub const fn locked(self) -> Amount {
        sum(self.confirming, self.maturing)
    }

    #[must_use]
    pub(crate) const fn plus(self, other: Self) -> Self {
        Self {
            spendable: sum(self.spendable, other.spendable),
            confirming: sum(self.confirming, other.confirming),
            maturing: sum(self.maturing, other.maturing),
            reserved: sum(self.reserved, other.reserved),
        }
    }
}

/// Every coin is a u64 of piconero, so no wallet holds enough of them to overflow.
pub(crate) const fn sum(one: Amount, other: Amount) -> Amount {
    Amount::from_base_units(one.base_units() + other.base_units())
}
