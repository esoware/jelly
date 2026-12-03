use std::collections::{BTreeMap, BTreeSet};

use jelly_core::FiatCurrency;
use serde::Deserialize;

use crate::error::PriceError;
use crate::kraken::{self, Listed, Pair, RatePair};
use crate::price::{Price, QuoteRejection};
use crate::ticker::Ticker;

#[derive(Debug)]
pub struct QuoteRequest {
    url: String,
    tickers: Vec<Ticker>,
    rate_pairs: Vec<RatePair>,
}

impl QuoteRequest {
    /// Kraken's entry for one pair is a few hundred bytes.
    pub(crate) const MAX_BYTES: usize = 65_536;

    /// Asks every rate, not just the shown currency's, so the request reveals nothing
    /// about the user.
    pub(crate) fn for_tickers(tickers: &BTreeSet<Ticker>) -> Option<Self> {
        if tickers.is_empty() {
            return None;
        }
        let rate_pairs: Vec<RatePair> = RatePair::all().collect();
        let coins = tickers.iter().map(|&ticker| Pair::asset(ticker).canonical);
        let rates = rate_pairs.iter().map(|rate| rate.pair.canonical);
        let pairs: Vec<&str> = coins.chain(rates).collect();
        let url = format!("https://{}/0/public/Ticker?pair={}", kraken::HOST, pairs.join(","));
        Some(Self { url, tickers: tickers.iter().copied().collect(), rate_pairs })
    }

    pub(crate) fn tickers(&self) -> &[Ticker] {
        &self.tickers
    }

    #[cfg(test)]
    pub(crate) fn currencies(&self) -> Vec<FiatCurrency> {
        self.rate_pairs.iter().map(|rate| rate.currency).collect()
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn decode(&self, body: &str) -> Result<Quotes, PriceError> {
        let result = kraken::result::<Entry>(body)?;
        let mut quotes = Quotes::default();
        for &ticker in &self.tickers {
            match last_trade(&result, Pair::asset(ticker)) {
                Ok(usd) => quotes.accepted.push(Quote { ticker, usd }),
                Err(reason) => quotes.rejected.push(RejectedQuote { ticker, reason }),
            }
        }
        for &RatePair { currency, pair } in &self.rate_pairs {
            match last_trade(&result, pair) {
                Ok(per_dollar) => quotes.rates.push(Rate { currency, per_dollar }),
                Err(reason) => quotes.unrated.push(RejectedRate { currency, reason }),
            }
        }
        Ok(quotes)
    }
}

#[derive(Debug, Deserialize)]
struct Entry {
    /// The last trade, as price then lot volume.
    #[serde(default)]
    c: Vec<String>,
}

fn last_trade(result: &BTreeMap<String, Entry>, pair: Pair) -> Result<Price, QuoteRejection> {
    let last = pair.find(result).and_then(|entry| entry.c.first()).ok_or(QuoteRejection::Absent)?;
    let quoted = Price::quote(last)?;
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
        #[serde(default)]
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

        for &ticker in &wanted_tickers {
            let accepted = quotes.accepted.iter().filter(|quote| quote.ticker == ticker).count();
            let rejected = quotes.rejected.iter().filter(|quote| quote.ticker == ticker).count();
            assert_eq!(
                accepted + rejected,
                1,
                "{}: {ticker:?} was accounted for twice or not at all",
                case.name
            );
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
        assert_eq!(fixture.cases.len(), 26, "the fixture lost or gained a case");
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
        assert_eq!(request.tickers(), all);
        assert_eq!(request.currencies(), rated_currencies());

        let coins = all.iter().map(|&ticker| kraken_key(ticker));
        let rates = rated_currencies().into_iter().filter_map(kraken_rate_key);
        let pairs: Vec<&str> = coins.chain(rates).collect();
        assert_eq!(
            request.url(),
            format!("https://api.kraken.com/0/public/Ticker?pair={}", pairs.join(","))
        );
    }

    #[test]
    fn nothing_wanted_plans_no_request() {
        assert!(QuoteRequest::for_tickers(&BTreeSet::new()).is_none());
    }
}
