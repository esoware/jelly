use std::collections::BTreeMap;

use jelly_core::FiatCurrency;
use serde::Deserialize;

use crate::error::PriceError;
use crate::kraken::{self, Decimal, Listed, Pair, RatePair};
use crate::price::{Price, QuoteRejection};
use crate::ticker::Ticker;

#[derive(Debug)]
pub struct QuoteRequest {
    /// None of them asks for every pair Kraken lists.
    pairs: Vec<&'static str>,
    tickers: Vec<Ticker>,
}

impl QuoteRequest {
    /// All of Kraken's 1,500 pairs came to 412 kB in December 2026.
    pub(crate) const MAX_BYTES: usize = 4_194_304;

    /// Asks every rate, not just the shown currency's, so the request reveals nothing
    /// about the user.
    pub(crate) fn for_tickers(tickers: Vec<Ticker>) -> Self {
        let coins = tickers.iter().map(|&ticker| Pair::asset(ticker).canonical);
        let rates = RatePair::all().map(|rate| rate.pair.canonical);
        Self { pairs: coins.chain(rates).collect(), tickers }
    }

    pub(crate) fn for_every_pair(&self) -> Self {
        Self { pairs: Vec::new(), tickers: self.tickers.clone() }
    }

    #[cfg(test)]
    pub(crate) fn tickers(&self) -> &[Ticker] {
        &self.tickers
    }

    pub(crate) fn url(&self) -> String {
        let url = format!("https://{}/0/public/Ticker", kraken::HOST);
        if self.pairs.is_empty() { url } else { format!("{url}?pair={}", self.pairs.join(",")) }
    }

    pub(crate) fn decode(&self, body: &str) -> Result<Quotes, PriceError> {
        Ok(self.quotes_in(&kraken::result(body)?))
    }

    /// A pair missing from the answer for every pair is gone, so no later request names it.
    pub(crate) fn decode_every_pair(&mut self, body: &str) -> Result<Quotes, PriceError> {
        let result = kraken::result(body)?;
        self.pairs.retain(|&pair| result.contains_key(pair));
        Ok(self.quotes_in(&result))
    }

    fn quotes_in(&self, result: &BTreeMap<String, Entry<'_>>) -> Quotes {
        let mut quotes = Quotes::default();
        for &ticker in &self.tickers {
            match last_trade(result, Pair::asset(ticker)) {
                Ok(usd) => quotes.accepted.push(Quote { ticker, usd }),
                Err(reason) => quotes.rejected.push(RejectedQuote { ticker, reason }),
            }
        }
        for RatePair { currency, pair } in RatePair::all() {
            match last_trade(result, pair) {
                Ok(per_dollar) => quotes.rates.push(Rate { currency, per_dollar }),
                Err(reason) => quotes.unrated.push(RejectedRate { currency, reason }),
            }
        }
        quotes
    }
}

/// Every field but `t` starts with a price.
#[derive(Debug, Deserialize)]
struct Entry<'a> {
    /// The last trade.
    #[serde(borrow, default)]
    c: Vec<Decimal<'a>>,
    /// The best bid.
    #[serde(borrow, default)]
    b: Vec<Decimal<'a>>,
    /// The best ask.
    #[serde(borrow, default)]
    a: Vec<Decimal<'a>>,
    /// How many trades there were today, then in the last 24 hours.
    #[serde(default)]
    t: Vec<u64>,
}

fn last_trade(result: &BTreeMap<String, Entry<'_>>, pair: Pair) -> Result<Price, QuoteRejection> {
    // A trade older than a day is no current price.
    let entry = pair.find(result).filter(|entry| entry.t.get(1) != Some(&0));
    let entry = entry.ok_or(QuoteRejection::Absent)?;
    let first =
        |prices: &[Decimal<'_>]| Price::quote(&prices.first().ok_or(QuoteRejection::Absent)?.0);
    let (last, bid, ask) = (first(&entry.c)?, first(&entry.b)?, first(&entry.a)?);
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
    use std::collections::BTreeSet;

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
        assert_eq!(request.tickers(), all);

        let coins = all.iter().map(|&ticker| kraken_key(ticker));
        let rates = rated_currencies().into_iter().filter_map(kraken_rate_key);
        let pairs: Vec<&str> = coins.chain(rates).collect();
        assert_eq!(
            request.url(),
            format!("https://api.kraken.com/0/public/Ticker?pair={}", pairs.join(","))
        );
    }

    #[test]
    fn a_market_without_a_trade_in_a_day_has_no_price() {
        let body =
            r#"{"error":[],"result":{"XXBTZUSD":{"c":["100"],"b":["99"],"a":["101"],"t":[0,0]}}}"#;
        let quotes = planned(&tickers(&["BTC".to_owned()])).decode(body).expect("a result");
        assert_eq!(quotes.rejected[0].reason, QuoteRejection::Absent);
    }

    #[test]
    fn bug_a_last_trade_outside_the_book_is_not_the_price() {
        for (bid, ask, expected) in [
            ("99", "101", Ok("100")),
            ("103", "104", Ok("103")),
            ("97", "98", Ok("98")),
            ("101", "99", Err(QuoteRejection::Absent)),
            ("0.00000", "101", Err(QuoteRejection::Zero)),
        ] {
            let body = format!(
                r#"{{"error":[],"result":{{"XXBTZUSD":{{"c":["100"],"b":["{bid}"],"a":["{ask}"]}}}}}}"#
            );
            let quotes = planned(&tickers(&["BTC".to_owned()])).decode(&body).expect("a result");
            let priced = quotes
                .accepted
                .first()
                .map(|quote| quote.usd)
                .ok_or_else(|| quotes.rejected[0].reason);
            assert_eq!(priced, expected.and_then(Price::quote), "{bid} {ask}");
        }
    }
}
