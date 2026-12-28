use std::time::Duration;

use jelly_core::{Coin, FiatCurrency, test_util::endpoint};
use jelly_net::{NetError, RetryAfter};
use serde_json::json;
use tokio::task::yield_now;

use crate::candle::{CandleInterval, Market};
use crate::error::PriceError;
use crate::fetch::PriceRequest;
use crate::quote::QuoteRequest;
use crate::ticker::Ticker;

pub(crate) fn planned(tickers: &[Ticker]) -> QuoteRequest {
    QuoteRequest::for_tickers(&tickers.iter().copied().collect())
}

pub(crate) fn rate_limited(wait: Duration) -> PriceError {
    let retry_after = Some(RetryAfter::After(wait));
    NetError::RateLimited { endpoint: endpoint(), retry_after }.into()
}

pub(crate) async fn settle() {
    for _ in 0..16 {
        yield_now().await;
    }
}

pub(crate) fn rated_currencies() -> Vec<FiatCurrency> {
    FiatCurrency::ALL.into_iter().filter(|&currency| currency != FiatCurrency::Usd).collect()
}

pub(crate) fn ohlc_body(pair: &str, rows: &[(i64, [&str; 4])]) -> String {
    let candles: Vec<_> = rows
        .iter()
        .map(|&(open_unix_secs, [open, high, low, close])| {
            json!([open_unix_secs, open, high, low, close, "1.5", "20.25", 300])
        })
        .collect();
    let last_unix_secs = rows.last().map_or(0, |&(open_unix_secs, _)| open_unix_secs);
    json!({ "error": [], "result": { pair: candles, "last": last_unix_secs } }).to_string()
}

/// `None` for a request that isn't for candles.
pub(crate) fn candles_asked(request: &PriceRequest) -> Option<(Market, CandleInterval)> {
    let (_, query) = request.url().split_once("/OHLC?pair=")?;
    let (pair, minutes) = query.split_once("&interval=").expect("an interval");
    let assets = Ticker::all().map(Market::Asset);
    let market = assets
        .chain(rated_currencies().into_iter().map(Market::Rate))
        .find(|&market| kraken_market_key(market) == pair)
        .expect("a pair of the table");
    let interval = CandleInterval::ALL
        .into_iter()
        .find(|interval| (interval.secs() / 60).to_string() == minutes)
        .expect("a known interval");
    Some((market, interval))
}

pub(crate) fn kraken_market_key(market: Market) -> &'static str {
    match market {
        Market::Asset(ticker) => kraken_key(ticker),
        Market::Rate(currency) => kraken_rate_key(currency).expect("only the dollar has no pair"),
    }
}

/// Duplicates the crate's pair table on purpose, so a change has to be made twice.
pub(crate) const fn kraken_key(ticker: Ticker) -> &'static str {
    match ticker.coin() {
        Coin::Btc => "XXBTZUSD",
        Coin::Ltc => "XLTCZUSD",
        Coin::Doge => "XDGUSD",
        Coin::Bch => "BCHUSD",
        Coin::Zec => "XZECZUSD",
        Coin::Eth | Coin::Weth => "XETHZUSD",
        Coin::Bnb => "BNBUSD",
        Coin::Pol => "POLUSD",
        Coin::Avax => "AVAXUSD",
        Coin::Sol => "SOLUSD",
        Coin::Trx => "TRXUSD",
        Coin::Xrp => "XXRPZUSD",
        Coin::Gram => "TONUSD",
        Coin::Xmr => "XXMRZUSD",
        Coin::Link => "LINKUSD",
        Coin::Wbtc => "WBTCUSD",
        Coin::Uni => "UNIUSD",
        Coin::Shib => "SHIBUSD",
        Coin::Ena => "ENAUSD",
        Coin::Aave => "AAVEUSD",
        Coin::Ondo => "ONDOUSD",
        Coin::Pepe => "PEPEUSD",
        Coin::Arb => "ARBUSD",
        Coin::Op => "OPUSD",
        Coin::Pump => "PUMPUSD",
        Coin::Jup => "JUPUSD",
        Coin::Usdt => "USDTZUSD",
        Coin::Usdc => "USDCUSD",
        Coin::Usds => "USDSUSD",
        Coin::Dai => "DAIUSD",
        Coin::Usdg => "USDGUSD",
        Coin::Pyusd => "PYUSDUSD",
        Coin::Xaut => "XAUTUSD",
        Coin::Paxg => "PAXGUSD",
    }
}

pub(crate) const fn kraken_rate_key(currency: FiatCurrency) -> Option<&'static str> {
    match currency {
        FiatCurrency::Usd => None,
        FiatCurrency::Eur => Some("ZEURZUSD"),
        FiatCurrency::Gbp => Some("ZGBPZUSD"),
        FiatCurrency::Aud => Some("AUDUSD"),
        FiatCurrency::Cad => Some("ZUSDZCAD"),
        FiatCurrency::Jpy => Some("ZUSDZJPY"),
        FiatCurrency::Chf => Some("USDCHF"),
    }
}
