use std::collections::BTreeMap;

use jelly_core::{FiatCurrency, wire_enum};
use serde::{Serialize, de::IgnoredAny};
use serde_json::value::RawValue;

use crate::error::PriceError;
use crate::kraken::{self, Decimal, Listed, Pair, RatePair};
use crate::price::Price;
use crate::ticker::Ticker;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// Kraken opens each candle at a multiple of its length since the Unix epoch, so a
    /// week opens on a Thursday.
    pub enum CandleInterval {
        Hour => "hour",
        Day => "day",
        Week => "week",
    }
}

impl CandleInterval {
    pub(crate) const fn secs(self) -> i64 {
        match self {
            Self::Hour => 3_600,
            Self::Day => 86_400,
            Self::Week => 604_800,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Market {
    Asset(Ticker),
    Rate(FiatCurrency),
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Candle {
    pub(crate) open_unix_secs: i64,
    open: Price,
    high: Price,
    low: Price,
    pub(crate) close: Price,
}

impl Candle {
    fn is_bounded(&self) -> bool {
        self.low <= self.open.min(self.close) && self.high >= self.open.max(self.close)
    }

    fn inverse(self) -> Option<Self> {
        Some(Self {
            open: self.open.inverse()?,
            high: self.low.inverse()?,
            low: self.high.inverse()?,
            close: self.close.inverse()?,
            ..self
        })
    }

    pub(crate) fn convert(self, rate: Price) -> Option<Self> {
        Some(Self {
            open: self.open.convert(rate)?,
            high: self.high.convert(rate)?,
            low: self.low.convert(rate)?,
            close: self.close.convert(rate)?,
            ..self
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CandleRequest {
    market: Market,
    interval: CandleInterval,
    pair: Pair,
}

impl CandleRequest {
    /// Kraken answers with up to 720 candles of about a hundred bytes each.
    pub(crate) const MAX_BYTES: usize = 262_144;

    pub(crate) const fn asset(ticker: Ticker, interval: CandleInterval) -> Self {
        Self { market: Market::Asset(ticker), interval, pair: Pair::asset(ticker) }
    }

    pub(crate) const fn rate(rate: RatePair, interval: CandleInterval) -> Self {
        Self { market: Market::Rate(rate.currency), interval, pair: rate.pair }
    }

    pub(crate) const fn market(&self) -> Market {
        self.market
    }

    pub(crate) const fn interval(&self) -> CandleInterval {
        self.interval
    }

    pub(crate) const fn pair_name(&self) -> &'static str {
        self.pair.canonical
    }

    pub(crate) fn url(&self) -> String {
        format!(
            "https://{}/0/public/OHLC?pair={}&interval={}",
            kraken::HOST,
            self.pair.canonical,
            self.interval.secs() / 60
        )
    }

    pub(crate) fn decode(&self, body: &str, now_unix_secs: i64) -> Result<Vec<Candle>, PriceError> {
        self.candles_in(&kraken::result(body)?, now_unix_secs)
    }

    /// The result also holds Kraken's `last`, a number, so pairs stay raw until picked.
    pub(crate) fn candles_in(
        &self,
        result: &BTreeMap<String, &RawValue>,
        now_unix_secs: i64,
    ) -> Result<Vec<Candle>, PriceError> {
        let raw_rows = self.pair.find(result).ok_or(PriceError::Absent)?;
        let rows: Vec<Row<'_>> = serde_json::from_str(raw_rows.get())?;
        let mut candles = BTreeMap::new();
        for (open_unix_secs, open, high, low, close, _, _, _) in rows {
            if open_unix_secs > now_unix_secs || open_unix_secs % self.interval.secs() != 0 {
                continue;
            }
            let candle = quote_candle(open_unix_secs, [&open.0, &high.0, &low.0, &close.0])
                .filter(Candle::is_bounded)
                .and_then(|quoted| match self.pair.listed {
                    Listed::AsQuoted => Some(quoted),
                    Listed::Inverted => quoted.inverse(),
                });
            if let Some(candle) = candle {
                candles.insert(open_unix_secs, candle);
            }
        }
        Ok(candles.into_values().collect())
    }
}

fn quote_candle(open_unix_secs: i64, [open, high, low, close]: [&str; 4]) -> Option<Candle> {
    Some(Candle {
        open_unix_secs,
        open: Price::quote(open).ok()?,
        high: Price::quote(high).ok()?,
        low: Price::quote(low).ok()?,
        close: Price::quote(close).ok()?,
    })
}

// Kraken's rows are `[time, open, high, low, close, vwap, volume, count]`.
type Row<'a> =
    (i64, Decimal<'a>, Decimal<'a>, Decimal<'a>, Decimal<'a>, IgnoredAny, IgnoredAny, IgnoredAny);

#[cfg(test)]
mod tests {
    use jelly_core::Coin;
    use serde_json::json;

    use super::*;
    use crate::fixtures::ohlc_body;

    const OPEN_HOUR_UNIX_SECS: i64 = 1_792_425_600;
    const NOW_UNIX_SECS: i64 = OPEN_HOUR_UNIX_SECS + 2_335;
    const NEXT_HOUR_UNIX_SECS: i64 = OPEN_HOUR_UNIX_SECS + 3_600;
    const LAST_HOUR_UNIX_SECS: i64 = OPEN_HOUR_UNIX_SECS - 3_600;
    const UNALIGNED_UNIX_SECS: i64 = LAST_HOUR_UNIX_SECS + 60;

    fn price(raw: &str) -> Price {
        Price::quote(raw).unwrap()
    }

    fn candle(open_unix_secs: i64, [open, high, low, close]: [&str; 4]) -> Candle {
        Candle {
            open_unix_secs,
            open: price(open),
            high: price(high),
            low: price(low),
            close: price(close),
        }
    }

    fn rate_request(currency: FiatCurrency) -> CandleRequest {
        let rate = RatePair::of(currency).expect("every currency but the dollar has a pair");
        CandleRequest::rate(rate, CandleInterval::Hour)
    }

    #[test]
    fn each_interval_asks_for_its_length_in_minutes() {
        for (interval, parameter) in [
            (CandleInterval::Hour, "&interval=60"),
            (CandleInterval::Day, "&interval=1440"),
            (CandleInterval::Week, "&interval=10080"),
        ] {
            let request = CandleRequest::asset(Ticker::of(Coin::Btc), interval);
            assert!(
                request.url().starts_with("https://api.kraken.com/0/public/OHLC?pair=XXBTZUSD")
            );
            assert!(request.url().ends_with(parameter), "{}", request.url());
        }
    }

    #[test]
    fn every_price_is_read_without_floats_from_either_exact_pair_name_only() {
        let request = CandleRequest::asset(Ticker::of(Coin::Btc), CandleInterval::Hour);
        let row = (OPEN_HOUR_UNIX_SECS, ["81847.1", "81990.4", "81648.4", "81936.4000000000009"]);
        for pair in ["XXBTZUSD", "XBTUSD"] {
            let candles = request.decode(&ohlc_body(pair, &[row]), NOW_UNIX_SECS).unwrap();
            assert_eq!(
                candles,
                [candle(OPEN_HOUR_UNIX_SECS, ["81847.1", "81990.4", "81648.4", "81936.4"])]
            );
            assert_eq!(candles[0].close.to_string(), "81936400000000000");
        }
        for pair in ["XBTUSDT", "XETHZUSD"] {
            assert!(matches!(
                request.decode(&ohlc_body(pair, &[row]), NOW_UNIX_SECS),
                Err(PriceError::Absent)
            ));
        }
    }

    #[test]
    fn the_open_candle_is_kept_and_future_and_unaligned_candles_are_not() {
        let request = CandleRequest::asset(Ticker::of(Coin::Btc), CandleInterval::Hour);
        let flat = ["2", "2", "2", "2"];
        let rows = [
            (NEXT_HOUR_UNIX_SECS, flat),
            (OPEN_HOUR_UNIX_SECS, flat),
            (UNALIGNED_UNIX_SECS, flat),
            (LAST_HOUR_UNIX_SECS, flat),
        ];
        let candles = request.decode(&ohlc_body("XXBTZUSD", &rows), NOW_UNIX_SECS).unwrap();
        assert_eq!(
            candles.iter().map(|candle| candle.open_unix_secs).collect::<Vec<_>>(),
            [LAST_HOUR_UNIX_SECS, OPEN_HOUR_UNIX_SECS]
        );
    }

    #[test]
    fn a_candle_that_makes_no_sense_is_dropped_without_its_neighbors() {
        let request = CandleRequest::asset(Ticker::of(Coin::Btc), CandleInterval::Hour);
        let hours_ago = |count: i64| OPEN_HOUR_UNIX_SECS - count * 3_600;
        let rows = [
            (hours_ago(8), ["1", "1", "1", "1"]),
            (hours_ago(7), ["3", "4", "2", "3"]),
            (hours_ago(6), ["0", "4", "0", "3"]),
            (hours_ago(5), ["-1", "4", "2", "3"]),
            (hours_ago(4), ["3", "1000000001", "2", "3"]),
            (hours_ago(3), ["3", "not a price", "2", "3"]),
            (hours_ago(2), ["3", "4", "2", "5"]),
            (hours_ago(1), ["3", "4", "3.5", "3.75"]),
            (hours_ago(7), ["3", "5", "2", "4"]),
        ];
        let candles = request.decode(&ohlc_body("XXBTZUSD", &rows), NOW_UNIX_SECS).unwrap();
        assert_eq!(
            candles,
            [
                candle(hours_ago(8), ["1", "1", "1", "1"]),
                candle(hours_ago(7), ["3", "5", "2", "4"]),
            ]
        );
    }

    #[test]
    fn an_inverted_rate_swaps_its_high_and_low() {
        let row = (OPEN_HOUR_UNIX_SECS, ["2", "4", "1", "2"]);
        let euros = rate_request(FiatCurrency::Eur)
            .decode(&ohlc_body("ZEURZUSD", &[row]), NOW_UNIX_SECS)
            .unwrap();
        assert_eq!(euros, [candle(OPEN_HOUR_UNIX_SECS, ["0.5", "1", "0.25", "0.5"])]);

        let yen = rate_request(FiatCurrency::Jpy)
            .decode(&ohlc_body("ZUSDZJPY", &[row]), NOW_UNIX_SECS)
            .unwrap();
        assert_eq!(yen, [candle(OPEN_HOUR_UNIX_SECS, ["2", "4", "1", "2"])]);
    }

    #[test]
    fn a_converted_candle_keeps_its_shape_or_is_dropped_whole() {
        let dollars = candle(OPEN_HOUR_UNIX_SECS, ["100", "120", "90", "110"]);
        assert_eq!(
            dollars.convert(price("0.5")),
            Some(candle(OPEN_HOUR_UNIX_SECS, ["50", "60", "45", "55"]))
        );
        let tiny = candle(
            OPEN_HOUR_UNIX_SECS,
            ["0.000000000001", "0.000000000002", "0.000000000001", "0.000000000002"],
        );
        assert_eq!(tiny.convert(price("0.5")), None);
    }

    #[test]
    fn malformed_and_refused_answers_never_expose_response_text() {
        let request = CandleRequest::asset(Ticker::of(Coin::Btc), CandleInterval::Day);
        let secret = "https://private.example/secret";
        for body in [
            json!({ "error": [secret] }).to_string(),
            json!({ "result": { "XXBTZUSD": secret } }).to_string(),
            json!({ "result": { "XXBTZUSD": [[OPEN_HOUR_UNIX_SECS, secret]] } }).to_string(),
            String::from("not json"),
        ] {
            let error = request.decode(&body, NOW_UNIX_SECS).unwrap_err();
            assert!(!error.to_string().contains(secret));
            assert!(!format!("{error:?}").contains(secret));
        }
    }
}
