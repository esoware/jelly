//! The document in `prices.json`.

use std::collections::BTreeMap;

use jelly_core::{Coin, FiatCurrency};
use serde::{Deserialize, Serialize};

use crate::book::{Dated, PriceBook};
use crate::history::PriceHistory;
use crate::price::Price;

const VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct SavedPrices {
    version: u32,
    /// In US dollars.
    pub(crate) quotes: BTreeMap<Coin, Dated>,
    /// Units of each currency per US dollar.
    pub(crate) rates: BTreeMap<FiatCurrency, Dated>,
    pub(crate) closes: SavedCloses,
}

/// Keyed by Kraken's canonical pair name.
pub(crate) type SavedCloses = BTreeMap<String, Vec<SavedClose>>;

/// The Unix second its day opened, then the price.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedClose(
    pub(crate) i64,
    #[serde(deserialize_with = "Price::from_saved")] pub(crate) Price,
);

impl SavedPrices {
    pub(crate) fn new(book: &PriceBook, history: &PriceHistory) -> Self {
        Self {
            version: VERSION,
            quotes: book.listed_quotes(),
            rates: book.rates().clone(),
            closes: history.saved_closes(),
        }
    }

    /// Drops a quote from the future, which the page would take for a fresh one.
    pub(crate) fn parse(bytes: &[u8], now_unix_secs: i64) -> Option<Self> {
        let mut saved: Self = serde_json::from_slice(bytes).ok()?;
        if saved.version != VERSION {
            return None;
        }
        saved.quotes.retain(|_, quote| quote.as_of_unix_secs <= now_unix_secs);
        saved.rates.retain(|_, rate| rate.as_of_unix_secs <= now_unix_secs);
        Some(saved)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.quotes.is_empty() && self.rates.is_empty() && self.closes.is_empty()
    }
}
