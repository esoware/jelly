use std::fmt;
use std::sync::Arc;

use monero_address::SubaddressIndex;
use monero_interface::ScannableBlock;
use monero_wallet::{ScanError, Scanner, WalletOutput};

use crate::account::MoneroAccount;
use crate::state::subaddress_of;
use crate::subaddress::Subaddress;

/// How many accounts, and subaddresses in each, are looked for past the last one in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lookahead {
    pub major: u32,
    pub minor: u32,
}

/// The subaddresses a scan looks for, as the number of them in each account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Window {
    minors: Vec<u32>,
    lookahead: Lookahead,
}

impl Window {
    pub(crate) fn new((major, minor): (u32, u32), lookahead: Lookahead) -> Self {
        Self { minors: vec![minor; major as usize], lookahead }
    }

    /// Follows a subaddress in use as wallet2's `expand_subaddresses` does. Returns whether the
    /// window grew.
    pub(crate) fn follow(&mut self, used: Subaddress) -> bool {
        let Lookahead { major, minor } = self.lookahead;
        let accounts = used.major.saturating_add(major.max(1)) as usize;
        let has_more_accounts = accounts > self.minors.len();
        if has_more_accounts {
            self.minors.resize(accounts, minor);
        }
        let count = &mut self.minors[used.major as usize];
        let wanted = used.minor.saturating_add(minor);
        let has_more_minors = wanted > *count;
        *count = wanted.max(*count);
        has_more_accounts || has_more_minors
    }

    fn subaddresses(&self) -> impl Iterator<Item = Subaddress> {
        (0..)
            .zip(&self.minors)
            .flat_map(|(major, &count)| (0..count).map(move |minor| Subaddress::new(major, minor)))
    }
}

/// Finds only what is paid to a subaddress it registered before.
pub(crate) struct WindowScanner {
    scanner: Scanner,
    window: Window,
}

impl fmt::Debug for WindowScanner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowScanner").field("window", &self.window).finish_non_exhaustive()
    }
}

impl WindowScanner {
    /// Each subaddress costs a point multiplication, so callers run this on a blocking thread.
    pub(crate) fn new(account: &Arc<MoneroAccount>, window: Window) -> Self {
        let mut scanner = Scanner::new(account.view_pair().clone());
        for subaddress in window.subaddresses() {
            register(&mut scanner, subaddress);
        }
        Self { scanner, window }
    }

    pub(crate) const fn window(&self) -> &Window {
        &self.window
    }

    /// Reads a block again when what it held widened the window.
    pub(crate) fn scan(&mut self, block: &ScannableBlock) -> Result<Vec<WalletOutput>, ScanError> {
        loop {
            let found = self.scanner.scan(block.clone())?.ignore_additional_timelock();
            let mut wider = self.window.clone();
            for output in &found {
                wider.follow(subaddress_of(output));
            }
            if wider == self.window {
                return Ok(found);
            }
            for subaddress in wider.subaddresses() {
                let known = self.window.minors.get(subaddress.major as usize);
                if known.is_none_or(|&count| subaddress.minor >= count) {
                    register(&mut self.scanner, subaddress);
                }
            }
            self.window = wider;
        }
    }
}

fn register(scanner: &mut Scanner, subaddress: Subaddress) {
    if let Some(index) = SubaddressIndex::new(subaddress.major, subaddress.minor) {
        scanner.register_subaddress(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// wallet2's `ExpandThenSetMinorIncreaseOnly` and `ExpandThenSetMajorIncreaseOnly`, in
    /// `tests/unit_tests/subaddress.cpp`.
    #[test]
    fn the_window_reaches_as_far_past_a_used_subaddress_as_wallet2s() {
        let mut window = Window::new((50, 200), Lookahead { major: 50, minor: 200 });
        assert!(!window.follow(Subaddress::PRIMARY));
        assert!(window.follow(Subaddress::new(0, 150)));
        assert_eq!((window.minors[0], window.minors[1], window.minors.len()), (350, 200, 50));
        assert!(!window.follow(Subaddress::new(0, 150)));
        assert!(!window.follow(Subaddress::new(0, 149)));

        assert!(window.follow(Subaddress::new(40, 0)));
        assert_eq!((window.minors[40], window.minors[89], window.minors.len()), (200, 200, 90));
        assert_eq!(window.minors[0], 350, "the first account keeps what it had");
        assert_eq!(window.subaddresses().count(), 90 * 200 + 150);
    }
}
