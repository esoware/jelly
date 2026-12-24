use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use jelly_core::{AssetId, CustomToken, FiatCurrency, Token};
use serde::Serialize;

use crate::llama::TokenQuote;
use crate::price::Price;
use crate::quote::Quotes;

pub(crate) const DISCARD_AFTER: Duration = Duration::from_hours(24);

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PriceRecord {
    asset: AssetId,
    pub(crate) price: Price,
    pub(crate) as_of_unix_secs: i64,
}

#[derive(Debug, Clone)]
pub struct PriceBook {
    currency: FiatCurrency,
    usd_prices: BTreeMap<AssetId, Dated>,
    /// Units of each currency per US dollar.
    rates: BTreeMap<FiatCurrency, Dated>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Dated {
    value: Price,
    pub(crate) as_of_unix_secs: i64,
}

impl PriceBook {
    pub(crate) const fn new(currency: FiatCurrency) -> Self {
        Self { currency, usd_prices: BTreeMap::new(), rates: BTreeMap::new() }
    }

    pub(crate) const fn currency(&self) -> FiatCurrency {
        self.currency
    }

    #[cfg(test)]
    pub(crate) const fn usd_prices(&self) -> &BTreeMap<AssetId, Dated> {
        &self.usd_prices
    }

    #[cfg(test)]
    pub(crate) const fn rates(&self) -> &BTreeMap<FiatCurrency, Dated> {
        &self.rates
    }

    pub fn snapshot(&self) -> PriceSnapshot {
        let usd_records = self.usd_prices.iter().map(|(&asset, &dated)| PriceRecord {
            asset,
            price: dated.value,
            as_of_unix_secs: dated.as_of_unix_secs,
        });
        let prices = if self.currency == FiatCurrency::Usd {
            usd_records.collect()
        } else if let Some(rate) = self.rates.get(&self.currency) {
            usd_records
                .filter_map(|record| {
                    Some(PriceRecord {
                        price: record.price.convert(rate.value)?,
                        as_of_unix_secs: record.as_of_unix_secs.min(rate.as_of_unix_secs),
                        ..record
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        PriceSnapshot { currency: self.currency, prices }
    }

    pub(crate) fn until_expiry(&self, now_unix_secs: i64) -> Option<Duration> {
        let oldest_unix_secs = self
            .usd_prices
            .values()
            .chain(self.rates.values())
            .map(|dated| dated.as_of_unix_secs)
            .min()?;
        let wait_secs = oldest_unix_secs - cutoff_unix_secs(now_unix_secs) + 1;
        Some(Duration::from_secs(u64::try_from(wait_secs).unwrap_or(0)))
    }

    pub(crate) fn clear(&mut self) -> bool {
        let is_held = !self.usd_prices.is_empty() || !self.rates.is_empty();
        self.usd_prices.clear();
        self.rates.clear();
        is_held
    }

    pub(crate) fn set_currency(&mut self, currency: FiatCurrency) -> bool {
        let has_changed = self.currency != currency;
        self.currency = currency;
        has_changed
    }

    pub(crate) fn apply_pass(&mut self, quotes: &Quotes, now_unix_secs: i64) -> Published {
        let mut published = Published::default();
        for quote in &quotes.accepted {
            let usd = Dated { value: quote.usd, as_of_unix_secs: now_unix_secs };
            for asset in quote.ticker.assets() {
                published.tally(apply(&mut self.usd_prices, asset, usd));
            }
        }
        for rate in &quotes.rates {
            let per_dollar = Dated { value: rate.per_dollar, as_of_unix_secs: now_unix_secs };
            published.tally(apply(&mut self.rates, rate.currency, per_dollar));
        }
        published.discarded = self.expire(now_unix_secs);
        published
    }

    pub(crate) fn apply_tokens(&mut self, quotes: &[TokenQuote], now_unix_secs: i64) -> Published {
        let mut published = Published::default();
        for &TokenQuote { token, price, as_of_unix_secs } in quotes {
            if as_of_unix_secs < cutoff_unix_secs(now_unix_secs) {
                continue;
            }
            let usd = Dated { value: price, as_of_unix_secs: as_of_unix_secs.min(now_unix_secs) };
            published.tally(apply(&mut self.usd_prices, AssetId::Token(token.into()), usd));
        }
        published
    }

    pub(crate) fn keep_tokens(&mut self, tokens: &BTreeSet<CustomToken>) -> bool {
        let before = self.usd_prices.len();
        self.usd_prices.retain(|asset, _| match asset {
            AssetId::Token(Token::Custom(token)) => tokens.contains(token),
            AssetId::Token(Token::Listed(_)) | AssetId::Native(_) => true,
        });
        self.usd_prices.len() != before
    }

    pub(crate) fn expire(&mut self, now_unix_secs: i64) -> usize {
        let cutoff_unix_secs = cutoff_unix_secs(now_unix_secs);
        retain_since(&mut self.usd_prices, cutoff_unix_secs)
            + retain_since(&mut self.rates, cutoff_unix_secs)
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceSnapshot {
    currency: FiatCurrency,
    prices: Vec<PriceRecord>,
}

impl PriceSnapshot {
    #[cfg(test)]
    pub(crate) const fn currency(&self) -> FiatCurrency {
        self.currency
    }

    #[cfg(test)]
    pub(crate) fn get(&self, asset: AssetId) -> Option<PriceRecord> {
        self.prices
            .binary_search_by_key(&asset, |record| record.asset)
            .ok()
            .map(|at| self.prices[at])
    }

    #[cfg(test)]
    pub(crate) const fn len(&self) -> usize {
        self.prices.len()
    }

    pub const fn is_empty(&self) -> bool {
        self.prices.is_empty()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Published {
    pub(crate) moved: usize,
    pub(crate) refreshed: usize,
    pub(crate) discarded: usize,
}

impl Published {
    const fn tally(&mut self, applied: Applied) {
        match applied {
            Applied::Moved => self.moved += 1,
            Applied::Refreshed => self.refreshed += 1,
            Applied::Ignored => {}
        }
    }

    pub(crate) const fn has_changes(self) -> bool {
        self.moved > 0 || self.refreshed > 0 || self.discarded > 0
    }
}

#[derive(Debug, Clone, Copy)]
enum Applied {
    Ignored,
    Refreshed,
    Moved,
}

/// The last fetched quote wins regardless of timestamp, since ordering by the wall clock
/// would freeze every record after the clock stepped back.
fn apply<K: Ord>(entries: &mut BTreeMap<K, Dated>, key: K, dated: Dated) -> Applied {
    match entries.insert(key, dated) {
        Some(previous) if previous == dated => Applied::Ignored,
        Some(previous) if previous.value == dated.value => Applied::Refreshed,
        Some(_) | None => Applied::Moved,
    }
}

fn cutoff_unix_secs(now_unix_secs: i64) -> i64 {
    now_unix_secs - i64::try_from(DISCARD_AFTER.as_secs()).expect("a day fits in an i64")
}

fn retain_since<K: Ord>(entries: &mut BTreeMap<K, Dated>, cutoff_unix_secs: i64) -> usize {
    let before = entries.len();
    entries.retain(|_, dated| dated.as_of_unix_secs >= cutoff_unix_secs);
    before - entries.len()
}
