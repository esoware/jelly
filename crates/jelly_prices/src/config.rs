use std::collections::BTreeSet;

use crate::ticker::Ticker;

/// There's no host setting, because the price provider is trusted to say what a wallet
/// is worth.
#[derive(Debug, Clone)]
pub struct PriceFeedConfig {
    pub tickers: BTreeSet<Ticker>,
}

impl Default for PriceFeedConfig {
    fn default() -> Self {
        Self { tickers: Ticker::all().collect() }
    }
}
