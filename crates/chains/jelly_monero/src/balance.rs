use jelly_core::Amount;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MoneroBalance {
    pub(crate) total: Amount,
    pub(crate) spendable: Amount,
    pub(crate) reserved: Amount,
}

impl MoneroBalance {
    pub const fn spendable(self) -> Amount {
        self.spendable
    }

    pub const fn total(self) -> Amount {
        self.total
    }

    pub const fn reserved(self) -> Amount {
        self.reserved
    }

    /// Spendable and reserved never overlap, so this can't underflow.
    pub const fn locked(self) -> Amount {
        Amount::from_base_units(
            self.total.base_units() - self.spendable.base_units() - self.reserved.base_units(),
        )
    }
}
