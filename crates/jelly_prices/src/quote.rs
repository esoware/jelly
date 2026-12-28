use std::collections::{BTreeMap, BTreeSet};

use jelly_core::FiatCurrency;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::error::PriceError;
use crate::fetch::{PriceRequest, Provider};
use crate::kraken::{self, Listed, Pair, RatePair};
use crate::price::{Price, QuoteRejection};
use crate::ticker::Ticker;

#[derive(Debug)]
pub(crate) struct QuoteRequest {
    tickers: Vec<Ticker>,
    rates: Vec<RatePair>,
    request: PriceRequest,
}

impl QuoteRequest {
    /// Kraken's entry for one pair is a few hundred bytes.
    const MAX_BYTES: usize = 65_536;

    /// All of Kraken's 1,500 pairs came to 412 kB in December 2026.
    const MAX_BYTES_OF_EVERY_PAIR: usize = 4_194_304;

    /// Asks every rate, not just the shown currency's, so the request reveals nothing
    /// about the user.
    pub(crate) fn for_tickers(tickers: &BTreeSet<Ticker>) -> Self {
        Self::for_pairs(tickers.iter().copied().collect(), RatePair::all().collect())
    }

    fn for_pairs(tickers: Vec<Ticker>, rates: Vec<RatePair>) -> Self {
        let coins = tickers.iter().map(|&ticker| Pair::asset(ticker).canonical);
        let pairs: Vec<&str> = coins.chain(rates.iter().map(|rate| rate.pair.canonical)).collect();
        let path = format!("/0/public/Ticker?pair={}", pairs.join(","));
        let request = PriceRequest::new(Provider::Kraken, &path, Self::MAX_BYTES);
        Self { tickers, rates, request }
    }

    /// Names no pair, so Kraken can't refuse it over one.
    pub(crate) fn every_pair() -> PriceRequest {
        PriceRequest::new(Provider::Kraken, "/0/public/Ticker", Self::MAX_BYTES_OF_EVERY_PAIR)
    }

    /// The same request without the pairs that the answer to [`Self::every_pair`] doesn't hold.
    /// `None` when it holds all of them, or no coin at all.
    pub(crate) fn listed_in(&self, body: &str) -> Result<Option<Self>, PriceError> {
        let listed = kraken::result::<IgnoredAny>(body)?;
        let is_listed = |pair: Pair| pair.find(&listed).is_some();
        let tickers: Vec<Ticker> =
            self.tickers.iter().copied().filter(|&ticker| is_listed(Pair::asset(ticker))).collect();
        let rates: Vec<RatePair> =
            self.rates.iter().copied().filter(|rate| is_listed(rate.pair)).collect();
        let is_whole = tickers.len() == self.tickers.len() && rates.len() == self.rates.len();
        Ok((!is_whole && !tickers.is_empty()).then(|| Self::for_pairs(tickers, rates)))
    }

    pub(crate) const fn request(&self) -> &PriceRequest {
        &self.request
    }

    pub(crate) fn decode(&self, body: &str) -> Result<Quotes, PriceError> {
        let result = kraken::result::<Entry>(body)?;
        let mut quotes = Quotes::default();
        for &ticker in &self.tickers {
            match price(&result, Pair::asset(ticker)) {
                Ok(usd) => quotes.accepted.push(Quote { ticker, usd }),
                Err(reason) => quotes.rejected.push(RejectedQuote { ticker, reason }),
            }
        }
        for &RatePair { currency, pair } in &self.rates {
            match price(&result, pair) {
                Ok(per_dollar) => quotes.rates.push(Rate { currency, per_dollar }),
                Err(reason) => quotes.unrated.push(RejectedRate { currency, reason }),
            }
        }
        Ok(quotes)
    }
}

/// Every field but `t` starts with a price. Kraken's names.
#[derive(Debug, Deserialize)]
struct Entry {
    /// The last trade.
    #[serde(default)]
    c: Vec<String>,
    /// The best bid.
    #[serde(default)]
    b: Vec<String>,
    /// The best ask.
    #[serde(default)]
    a: Vec<String>,
    /// How many trades there were today and in the last 24 hours.
    #[serde(default)]
    t: Vec<u64>,
}

/// The last trade, moved between the bid and the ask, since a thin market can trade far from both.
///
/// A market with no trade in a day, or without both sides of its book, has no price of today. As
/// absent, the last one it had keeps its age.
fn price(result: &BTreeMap<String, Entry>, pair: Pair) -> Result<Price, QuoteRejection> {
    let entry = pair.find(result).ok_or(QuoteRejection::Absent)?;
    let first = |prices: &[String]| Price::quote(prices.first().ok_or(QuoteRejection::Absent)?);
    let last = first(&entry.c)?;
    let (Ok(bid), Ok(ask), Some(1..)) = (first(&entry.b), first(&entry.a), entry.t.get(1)) else {
        return Err(QuoteRejection::Absent);
    };
    if bid > ask {
        return Err(QuoteRejection::Absent);
    }
    let quoted = last.clamp(bid, ask);
    match pair.listed {
        Listed::AsQuoted => Ok(quoted),
        Listed::Inverted => quoted.inverse().ok_or(QuoteRejection::Zero),
    }
}

#[derive(Debug)]
pub(crate) struct Quote {
    pub(crate) ticker: Ticker,
    pub(crate) usd: Price,
}

#[derive(Debug)]
pub(crate) struct RejectedQuote {
    pub(crate) ticker: Ticker,
    pub(crate) reason: QuoteRejection,
}

#[derive(Debug)]
pub(crate) struct Rate {
    pub(crate) currency: FiatCurrency,
    pub(crate) per_dollar: Price,
}

#[derive(Debug)]
pub(crate) struct RejectedRate {
    pub(crate) currency: FiatCurrency,
    pub(crate) reason: QuoteRejection,
}

#[derive(Debug, Default)]
pub(crate) struct Quotes {
    pub(crate) accepted: Vec<Quote>,
    pub(crate) rejected: Vec<RejectedQuote>,
    pub(crate) rates: Vec<Rate>,
    pub(crate) unrated: Vec<RejectedRate>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{kraken_key, kraken_rate_key, planned, rated_currencies};

    #[derive(Debug, Deserialize)]
    struct DecodeCase {
        name: String,
        tickers: Vec<String>,
        body: String,
        /// In base units.
        #[serde(default)]
        accepted: BTreeMap<String, String>,
        #[serde(default)]
        rejected: BTreeMap<String, String>,
        /// Units per dollar, in base units.
        #[serde(default)]
        rates: BTreeMap<String, String>,
        /// A currency in neither this nor `rates` is expected to be absent.
        #[serde(default)]
        unrated: BTreeMap<String, String>,
        error: Option<String>,
    }

    #[derive(Debug, Deserialize)]
    struct DecodeFixture {
        cases: Vec<DecodeCase>,
    }

    const KRAKEN_TICKER: &str = include_str!("../tests/fixtures/kraken_ticker.json");

    fn fixture() -> DecodeFixture {
        serde_json::from_str(KRAKEN_TICKER).expect("the fixture parses")
    }

    fn tickers(codes: &[String]) -> Vec<Ticker> {
        codes
            .iter()
            .map(|code| {
                Ticker::all().find(|ticker| ticker.coin().symbol() == code).expect("a known ticker")
            })
            .collect()
    }

    fn currency(code: &str) -> FiatCurrency {
        FiatCurrency::parse(code).expect("a known currency")
    }

    const fn error_name(error: &PriceError) -> &'static str {
        match *error {
            PriceError::Net(_) => "net",
            PriceError::Malformed { .. } => "malformed",
            PriceError::Refused => "refused",
            PriceError::Absent => "absent",
            PriceError::Clock(_) => "clock",
        }
    }

    fn check(case: &DecodeCase) {
        let wanted_tickers = tickers(&case.tickers);
        let quotes = match planned(&wanted_tickers).decode(&case.body) {
            Err(error) => {
                assert_eq!(Some(error_name(&error)), case.error.as_deref(), "{}", case.name);
                return;
            }
            Ok(quotes) => quotes,
        };
        assert_eq!(case.error, None, "{}: the body was accepted", case.name);

        assert_eq!(quotes.accepted.len(), case.accepted.len(), "{}: accepted count", case.name);
        for (code, expected) in &case.accepted {
            let found = quotes.accepted.iter().find(|quote| quote.ticker.coin().symbol() == code);
            match found {
                None => panic!("{}: {code} was not priced", case.name),
                Some(quote) => {
                    assert_eq!(quote.usd.to_string(), *expected, "{}: {code}", case.name);
                }
            }
        }

        assert_eq!(quotes.rejected.len(), case.rejected.len(), "{}: rejected count", case.name);
        for (code, expected) in &case.rejected {
            let found = quotes.rejected.iter().find(|quote| quote.ticker.coin().symbol() == code);
            match found {
                None => panic!("{}: {code} was not rejected", case.name),
                Some(quote) => {
                    assert_eq!(quote.reason.as_str(), *expected, "{}: {code}", case.name);
                }
            }
        }

        assert_eq!(quotes.rates.len(), case.rates.len(), "{}: rated count", case.name);
        for (code, expected) in &case.rates {
            let asked = currency(code);
            match quotes.rates.iter().find(|rate| rate.currency == asked) {
                None => panic!("{}: {code} was not rated", case.name),
                Some(rate) => {
                    assert_eq!(rate.per_dollar.to_string(), *expected, "{}: {code}", case.name);
                }
            }
        }

        for currency in rated_currencies() {
            let code = currency.as_str();
            let rates = quotes.rates.iter().filter(|rate| rate.currency == currency).count();
            let declined: Vec<QuoteRejection> = quotes
                .unrated
                .iter()
                .filter(|rate| rate.currency == currency)
                .map(|rate| rate.reason)
                .collect();
            assert_eq!(
                rates + declined.len(),
                1,
                "{}: {code} was accounted for twice or not at all",
                case.name
            );
            if let Some(reason) = declined.first() {
                let expected = case.unrated.get(code).map_or("absent", String::as_str);
                assert_eq!(reason.as_str(), expected, "{}: {code}", case.name);
            }
        }
    }

    #[test]
    fn every_recorded_body_decodes_to_its_expected_outcome() {
        let fixture = fixture();
        for case in &fixture.cases {
            check(case);
        }
    }

    #[test]
    fn every_rejection_appears_in_a_recorded_case() {
        let mut seen = BTreeSet::new();
        for case in fixture().cases {
            for reason in case.rejected.values().chain(case.unrated.values()) {
                let found = QuoteRejection::parse(reason)
                    .unwrap_or_else(|| panic!("{reason} is not a rejection"));
                seen.insert(found);
            }
        }
        assert_eq!(seen.len(), QuoteRejection::COUNT, "a rejection has no recorded body: {seen:?}");
    }

    #[test]
    fn one_request_asks_for_every_ticker_and_every_rate() {
        let all: Vec<Ticker> = Ticker::all().collect();
        let request = planned(&all);

        let coins = all.iter().map(|&ticker| kraken_key(ticker));
        let rates = rated_currencies().into_iter().filter_map(kraken_rate_key);
        let pairs: Vec<&str> = coins.chain(rates).collect();
        assert_eq!(
            request.request().url(),
            format!("https://api.kraken.com/0/public/Ticker?pair={}", pairs.join(","))
        );
    }

    #[test]
    fn a_market_that_stands_still_has_no_price_and_a_thin_one_stays_in_its_book() {
        let decoded = |bid: &str, ask: &str, trades: &str| {
            let body = format!(
                r#"{{"error":[],"result":{{"XXBTZUSD":{{"c":["100","1"],"b":{bid},"a":{ask},"t":{trades}}}}}}}"#
            );
            let quotes = planned(&tickers(&["BTC".to_owned()])).decode(&body).expect("a result");
            match (quotes.accepted.first(), quotes.rejected.first()) {
                (Some(quote), None) => Ok(quote.usd.to_string()),
                (None, Some(rejected)) => Err(rejected.reason),
                other => panic!("one ticker has one outcome: {other:?}"),
            }
        };
        let priced = |units: u64| Ok(format!("{units}000000000000"));
        for (bid, ask, trades, expected) in [
            (r#"["99"]"#, r#"["101"]"#, "[0,4]", priced(100)),
            (r#"["103"]"#, r#"["104"]"#, "[0,4]", priced(103)),
            (r#"["97"]"#, r#"["98"]"#, "[0,4]", priced(98)),
            (r#"["99"]"#, r#"["101"]"#, "[0,0]", Err(QuoteRejection::Absent)),
            (r#"["99"]"#, r#"["101"]"#, "[]", Err(QuoteRejection::Absent)),
            (r#"["101"]"#, r#"["99"]"#, "[1,1]", Err(QuoteRejection::Absent)),
            (r#"["0.00000"]"#, r#"["101"]"#, "[1,1]", Err(QuoteRejection::Absent)),
            ("[]", r#"["101"]"#, "[1,1]", Err(QuoteRejection::Absent)),
            (r#"["99"]"#, "[]", "[1,1]", Err(QuoteRejection::Absent)),
        ] {
            assert_eq!(decoded(bid, ask, trades), expected, "{bid} {ask} {trades}");
        }
    }
}
