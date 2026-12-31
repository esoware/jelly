use std::collections::BTreeMap;

use jelly_core::{Amount, Clock, Token};
use tonlib_core::types::TonAddress;

use crate::client::Account;
use crate::payload::Payment;

/// For what a payment's source holds.
pub(crate) const SOURCE_KEPT_MILLIS: u64 = 15_000;
pub(crate) const KEPT_MILLIS: u64 = 60_000;

/// When a node named its newest block. What is read at that block later is as old.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReadAt {
    elapsed_millis: u64,
    unix_millis: Option<u64>,
}

impl ReadAt {
    pub(crate) fn now(clock: &dyn Clock) -> Self {
        Self { elapsed_millis: clock.elapsed_millis(), unix_millis: clock.now_millis().ok() }
    }

    /// macOS and Linux stop the monotonic clock in a suspend.
    pub(crate) fn is_within(self, most_millis: u64, clock: &dyn Clock) -> bool {
        let now = Self::now(clock);
        let elapsed_millis = now.elapsed_millis.saturating_sub(self.elapsed_millis);
        let wall_millis = now
            .unix_millis
            .zip(self.unix_millis)
            .map_or(u64::MAX, |(now, then)| now.saturating_sub(then));
        elapsed_millis.max(wall_millis) < most_millis
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Head {
    pub(crate) tip: u64,
    pub(crate) account: Account,
    pub(crate) read_at: ReadAt,
}

#[derive(Debug, Clone)]
pub(crate) struct NamedWallet {
    pub(crate) address: TonAddress,
    pub(crate) read_at: ReadAt,
}

/// What a jetton wallet can send.
#[derive(Debug, Clone)]
pub(crate) struct Holding {
    pub(crate) wallet: TonAddress,
    pub(crate) code: String,
    pub(crate) lt: u64,
    pub(crate) balance: Amount,
    pub(crate) read_at: ReadAt,
}

#[derive(Debug, Clone)]
pub(crate) struct Recipient {
    pub(crate) address: TonAddress,
    pub(crate) is_active: bool,
    pub(crate) code: String,
    pub(crate) read_at: ReadAt,
}

#[derive(Debug, Clone)]
pub(crate) struct Estimate {
    /// The [`Payment::fee_basis`] it was made for.
    pub(crate) basis: Payment,
    pub(crate) fee_nanogram: u64,
    pub(crate) read_at: ReadAt,
}

/// TON Center answers one request every 1.1 seconds without a key, so a quote, its edits, and the
/// review share what was just read.
#[derive(Debug, Default)]
pub(crate) struct Recent {
    pub(crate) heads: BTreeMap<i64, Head>,
    /// Only what a payment asked for. A pass can go by what a master named days ago.
    pub(crate) wallets: BTreeMap<(i64, Token), NamedWallet>,
    pub(crate) holdings: BTreeMap<(i64, Token), Holding>,
    pub(crate) recipient: Option<Recipient>,
    pub(crate) estimate: Option<Estimate>,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use jelly_core::test_util::{FailingClock, FakeClock};

    use super::*;

    #[test]
    fn a_reading_ages_by_the_clock_that_moved_further_and_never_counts_without_one() {
        let clock = FakeClock::default();
        let read_at = ReadAt::now(&clock);
        clock.advance(Duration::from_millis(999));
        assert!(read_at.is_within(1_000, &clock));
        clock.advance(Duration::from_millis(1));
        assert!(!read_at.is_within(1_000, &clock));

        let clock = FakeClock::default();
        let read_at = ReadAt::now(&clock);
        clock.set_unix_millis(FakeClock::DEFAULT_UNIX_MILLIS + 1_000);
        assert!(!read_at.is_within(1_000, &clock), "the computer slept");

        assert!(!ReadAt::now(&FailingClock).is_within(1_000, &FailingClock));
    }
}
