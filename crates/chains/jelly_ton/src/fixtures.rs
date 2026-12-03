use tonlib_core::types::TonAddress;

use crate::address::TonDestination;
use crate::tx::AccountTx;

pub(crate) fn address(text: &str) -> TonAddress {
    TonDestination::parse(text).unwrap().address
}

/// Fixtures are real mainnet history from toncenter's `getTransactions`, newest first.
pub(crate) fn rows(text: &str) -> Vec<AccountTx> {
    serde_json::from_str(text).unwrap()
}
