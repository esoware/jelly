use std::borrow::Cow;
use std::collections::BTreeMap;

use jelly_core::{Coin, EndpointLabel, FiatCurrency};
use serde::{
    Deserialize,
    de::{Error as _, IgnoredAny},
};
use serde_json::value::RawValue;

use crate::error::PriceError;
use crate::ticker::Ticker;

pub(crate) const HOST: &str = "api.kraken.com";

pub(crate) fn label() -> EndpointLabel {
    EndpointLabel::new("https", HOST, None)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Listed {
    /// `XXBTZUSD` is dollars per bitcoin and `USDJPY` yen per dollar, as the book holds
    /// them.
    AsQuoted,
    /// `EURUSD` is dollars per euro, so it's inverted to euros per dollar.
    Inverted,
}

/// Kraken refuses a whole request that names any unlisted pair, so the tables name only
/// listed pairs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Pair {
    pub(crate) canonical: &'static str,
    /// Kraken may key its answer by this name instead.
    alternative: &'static str,
    pub(crate) listed: Listed,
}

impl Pair {
    pub(crate) const fn asset(ticker: Ticker) -> Self {
        let (canonical, alternative) = match ticker.coin() {
            Coin::Btc => ("XXBTZUSD", "XBTUSD"),
            Coin::Ltc => ("XLTCZUSD", "LTCUSD"),
            // Kraken lists dogecoin as XDG, its ISO 4217 style code.
            Coin::Doge => ("XDGUSD", "XDGUSD"),
            Coin::Bch => ("BCHUSD", "BCHUSD"),
            Coin::Zec => ("XZECZUSD", "ZECUSD"),
            Coin::Eth | Coin::Weth => ("XETHZUSD", "ETHUSD"),
            Coin::Bnb => ("BNBUSD", "BNBUSD"),
            Coin::Pol => ("POLUSD", "POLUSD"),
            Coin::Avax => ("AVAXUSD", "AVAXUSD"),
            Coin::Sol => ("SOLUSD", "SOLUSD"),
            Coin::Trx => ("TRXUSD", "TRXUSD"),
            Coin::Xrp => ("XXRPZUSD", "XRPUSD"),
            // Kraken still lists Gram under its former TON ticker.
            Coin::Gram => ("TONUSD", "TONUSD"),
            Coin::Xmr => ("XXMRZUSD", "XMRUSD"),
            Coin::Link => ("LINKUSD", "LINKUSD"),
            Coin::Wbtc => ("WBTCUSD", "WBTCUSD"),
            Coin::Uni => ("UNIUSD", "UNIUSD"),
            Coin::Shib => ("SHIBUSD", "SHIBUSD"),
            Coin::Ena => ("ENAUSD", "ENAUSD"),
            Coin::Aave => ("AAVEUSD", "AAVEUSD"),
            Coin::Ondo => ("ONDOUSD", "ONDOUSD"),
            Coin::Pepe => ("PEPEUSD", "PEPEUSD"),
            Coin::Arb => ("ARBUSD", "ARBUSD"),
            Coin::Op => ("OPUSD", "OPUSD"),
            Coin::Pump => ("PUMPUSD", "PUMPUSD"),
            Coin::Jup => ("JUPUSD", "JUPUSD"),
            Coin::Usdt => ("USDTZUSD", "USDTUSD"),
            Coin::Usdc => ("USDCUSD", "USDCUSD"),
            Coin::Usds => ("USDSUSD", "USDSUSD"),
            Coin::Dai => ("DAIUSD", "DAIUSD"),
            Coin::Usdg => ("USDGUSD", "USDGUSD"),
            Coin::Pyusd => ("PYUSDUSD", "PYUSDUSD"),
            Coin::Xaut => ("XAUTUSD", "XAUTUSD"),
            Coin::Paxg => ("PAXGUSD", "PAXGUSD"),
        };
        Self { canonical, alternative, listed: Listed::AsQuoted }
    }

    /// Exact matches only, so `XBTUSDT` can't pass as a dollar price.
    pub(crate) fn find<'a, T>(&self, result: &'a BTreeMap<String, T>) -> Option<&'a T> {
        result.get(self.canonical).or_else(|| result.get(self.alternative))
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RatePair {
    pub(crate) currency: FiatCurrency,
    pub(crate) pair: Pair,
}

impl RatePair {
    pub(crate) const fn of(currency: FiatCurrency) -> Option<Self> {
        let (canonical, alternative, listed) = match currency {
            FiatCurrency::Usd => return None,
            FiatCurrency::Eur => ("ZEURZUSD", "EURUSD", Listed::Inverted),
            FiatCurrency::Gbp => ("ZGBPZUSD", "GBPUSD", Listed::Inverted),
            FiatCurrency::Aud => ("AUDUSD", "AUDUSD", Listed::Inverted),
            FiatCurrency::Cad => ("ZUSDZCAD", "USDCAD", Listed::AsQuoted),
            FiatCurrency::Jpy => ("ZUSDZJPY", "USDJPY", Listed::AsQuoted),
            FiatCurrency::Chf => ("USDCHF", "USDCHF", Listed::AsQuoted),
        };
        Some(Self { currency, pair: Pair { canonical, alternative, listed } })
    }

    pub(crate) fn all() -> impl Iterator<Item = Self> {
        FiatCurrency::ALL.into_iter().filter_map(Self::of)
    }
}

#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct Envelope<T> {
    /// Only its emptiness is read, so provider text never reaches a log or an error.
    #[serde(default)]
    error: Vec<IgnoredAny>,
    #[serde(default)]
    result: BTreeMap<String, T>,
}

/// Serde borrows a `Cow` only in a field marked `borrow`, never one inside a `Vec` or a tuple.
#[derive(Debug, Deserialize)]
pub(crate) struct Decimal<'a>(#[serde(borrow)] pub(crate) Cow<'a, str>);

/// Kraken's `last` is when the newest closed candle opened. Any later one is still open.
pub(crate) fn last_closed_unix_secs(
    result: &BTreeMap<String, &RawValue>,
) -> Result<i64, PriceError> {
    let last = result.get("last").ok_or_else(|| serde_json::Error::missing_field("last"))?;
    Ok(serde_json::from_str(last.get())?)
}

/// Kraken can report an error beside a usable result, so only an empty result with an
/// error is a refusal.
pub(crate) fn result<'a, T: Deserialize<'a>>(
    body: &'a str,
) -> Result<BTreeMap<String, T>, PriceError> {
    let Envelope { error, result } = serde_json::from_str::<Envelope<T>>(body)?;
    if result.is_empty() && !error.is_empty() {
        return Err(PriceError::Refused);
    }
    Ok(result)
}
