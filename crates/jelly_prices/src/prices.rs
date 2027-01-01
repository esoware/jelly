use std::collections::BTreeSet;
use std::pin::Pin;
use std::sync::Arc;

use jelly_core::{AssetId, Clock, CustomToken, FiatCurrency};
use tokio::sync::watch;

use crate::book::{PriceBook, PriceSnapshot};
use crate::candle::CandleInterval;
use crate::chart::{PriceChart, PriceCharts};
use crate::feed::PriceFeed;
use crate::fetch::{Fetch, RestingFetch};
use crate::history::{PriceHistory, PriceHistoryLoader};
use crate::saved::SavedPrices;
use crate::switch::wait_until_disabled;
use crate::token_feed::TokenPoller;

const TARGET: &str = "jelly::prices";

type PriceLoop = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The loops `new` returns end once this drops.
#[derive(Debug)]
pub struct Prices {
    quotes: PriceFeed,
    history: watch::Receiver<PriceHistory>,
    charts: PriceCharts,
    switch: watch::Sender<bool>,
    network_returned: watch::Sender<()>,
}

impl Prices {
    /// `saved` is what [`Prices::saved`] returned to an earlier run, and is ignored if unusable.
    ///
    /// `tokens` are the custom ones to price. Their provider learns which, so the channel must
    /// hold only those an unlocked wallet shows.
    pub fn new(
        currency: FiatCurrency,
        is_enabled: bool,
        saved: Option<&[u8]>,
        tokens: watch::Receiver<BTreeSet<CustomToken>>,
        unlocked: watch::Receiver<bool>,
        fetch: Arc<dyn Fetch>,
        clock: Arc<dyn Clock>,
    ) -> (Self, [PriceLoop; 3]) {
        let (book, history) = if is_enabled
            && let Some(bytes) = saved
            && let Ok(now_unix_secs) = clock.now_secs()
            && let Some(saved) = SavedPrices::parse(bytes, now_unix_secs)
        {
            let history = PriceHistory::restored(&saved.closes, now_unix_secs);
            (PriceBook::restored(currency, &saved), history)
        } else {
            (PriceBook::new(currency), PriceHistory::default())
        };
        let fetch: Arc<dyn Fetch> = Arc::new(RestingFetch::new(fetch, Arc::clone(&clock)));
        let network_returned = watch::Sender::new(());
        let (history, history_loader) = PriceHistoryLoader::new(
            history,
            Arc::clone(&fetch),
            Arc::clone(&clock),
            network_returned.subscribe(),
        );
        let charts = PriceCharts::new(Arc::clone(&fetch), Arc::clone(&clock));
        let (quotes, poller) = PriceFeed::new(
            book,
            Arc::clone(&fetch),
            Arc::clone(&clock),
            network_returned.subscribe(),
        );
        let token_poller =
            TokenPoller::new(quotes.clone(), fetch, clock, network_returned.subscribe());
        let (switch, enabled) = watch::channel(is_enabled);
        let loops: [PriceLoop; 3] = [
            Box::pin(history_loader.run(enabled.clone())),
            Box::pin(token_poller.run(tokens, enabled.clone())),
            Box::pin(poller.run(enabled, unlocked)),
        ];
        (Self { quotes, history, charts, switch, network_returned }, loops)
    }

    pub fn snapshot(&self) -> PriceSnapshot {
        self.quotes.snapshot()
    }

    pub fn subscribe(&self) -> watch::Receiver<PriceBook> {
        self.quotes.subscribe()
    }

    pub fn history(&self) -> PriceHistory {
        self.history.borrow().clone()
    }

    pub fn subscribe_history(&self) -> watch::Receiver<PriceHistory> {
        self.history.clone()
    }

    /// `None` while the feed is off or holds nothing.
    pub fn saved(&self) -> Option<Vec<u8>> {
        if !*self.switch.borrow() {
            return None;
        }
        let saved = SavedPrices::new(&self.quotes.subscribe().borrow(), &self.history.borrow());
        if saved.is_empty() { None } else { serde_json::to_vec(&saved).ok() }
    }

    pub async fn chart(&self, asset: AssetId, interval: CandleInterval) -> Option<PriceChart> {
        let mut enabled = self.switch.subscribe();
        let loaded = tokio::select! {
            biased;
            _ = wait_until_disabled(&mut enabled) => return None,
            loaded = self.charts.chart(asset, interval, self.quotes.currency()) => loaded,
        };
        match loaded {
            Ok(chart) => Some(chart),
            Err(error) => {
                tracing::warn!(target: TARGET, %error, "a price chart wasn't loaded");
                None
            }
        }
    }

    pub fn set_enabled(&self, is_enabled: bool) {
        self.switch.send_replace(is_enabled);
    }

    pub fn set_currency(&self, currency: FiatCurrency) {
        self.quotes.set_currency(currency);
    }

    /// Wakes only the loops that wait out a failure.
    pub fn network_returned(&self) {
        self.network_returned.send_replace(());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use jelly_core::{ChainId, Token, TokenId, test_util::FakeClock};
    use serde_json::json;
    use tokio::sync::Semaphore;
    use tokio::task::yield_now;
    use tokio::time::sleep;

    use super::*;
    use crate::candle::CandleRequest;
    use crate::error::PriceError;
    use crate::fixtures::settle;
    use crate::llama::{TokenQuote, TokenQuoteRequest};
    use crate::price::Price;
    use crate::quote::QuoteRequest;

    const BTC: AssetId = AssetId::Native(ChainId::Bitcoin);
    const ETH: AssetId = AssetId::Native(ChainId::Ethereum);
    const WETH: AssetId = AssetId::Token(Token::Listed(TokenId::WethErc20));

    #[derive(Debug, Default)]
    struct RefusingFetch {
        quote_requests: AtomicUsize,
        candle_requests: AtomicUsize,
        token_requests: AtomicUsize,
        held_refusals: Option<Semaphore>,
    }

    #[async_trait]
    impl Fetch for RefusingFetch {
        async fn fetch_quotes(&self, _request: &QuoteRequest) -> Result<String, PriceError> {
            self.quote_requests.fetch_add(1, Ordering::SeqCst);
            Err(PriceError::Refused)
        }

        async fn fetch_candles(&self, _request: &CandleRequest) -> Result<String, PriceError> {
            // One dropped at its first poll is never sent.
            yield_now().await;
            self.candle_requests.fetch_add(1, Ordering::SeqCst);
            if let Some(held_refusals) = &self.held_refusals {
                let _permit = held_refusals.acquire().await.expect("the semaphore stays open");
            }
            Err(PriceError::Refused)
        }

        async fn fetch_tokens(&self, _request: &TokenQuoteRequest) -> Result<String, PriceError> {
            self.token_requests.fetch_add(1, Ordering::SeqCst);
            Err(PriceError::Refused)
        }
    }

    #[tokio::test]
    async fn a_chart_is_fetched_only_while_the_feed_is_on() {
        let fetch = Arc::new(RefusingFetch::default());
        let (prices, _loops) = Prices::new(
            FiatCurrency::Usd,
            false,
            None,
            watch::channel(BTreeSet::new()).1,
            watch::channel(true).1,
            Arc::<RefusingFetch>::clone(&fetch),
            Arc::new(FakeClock::default()),
        );
        assert!(prices.chart(BTC, CandleInterval::Day).await.is_none());
        assert_eq!(fetch.candle_requests.load(Ordering::SeqCst), 0, "fetched while off");

        prices.set_enabled(true);
        assert!(prices.chart(BTC, CandleInterval::Day).await.is_none(), "a refusal is no chart");
        assert_eq!(fetch.candle_requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bug_a_chart_waiting_its_turn_sends_nothing_once_the_feed_is_switched_off() {
        let fetch = Arc::new(RefusingFetch {
            held_refusals: Some(Semaphore::new(0)),
            ..RefusingFetch::default()
        });
        let (prices, _loops) = Prices::new(
            FiatCurrency::Usd,
            true,
            None,
            watch::channel(BTreeSet::new()).1,
            watch::channel(true).1,
            Arc::<RefusingFetch>::clone(&fetch),
            Arc::new(FakeClock::default()),
        );
        let switching_off = async {
            settle().await;
            let sent = fetch.candle_requests.load(Ordering::SeqCst);
            assert_eq!(sent, 1, "wrapped ether waits for the request it shares with ether");
            prices.set_enabled(false);
            settle().await;
            fetch.held_refusals.as_ref().expect("the refusals are held").add_permits(1);
        };
        tokio::join!(
            prices.chart(ETH, CandleInterval::Day),
            prices.chart(WETH, CandleInterval::Day),
            switching_off,
        );
        assert_eq!(fetch.candle_requests.load(Ordering::SeqCst), 1, "fetched while off");
    }

    #[tokio::test(start_paused = true)]
    async fn every_loop_that_failed_asks_again_once_the_network_returns() {
        // Two of these fit into the shortest backoff.
        const A_WHILE: Duration = Duration::from_secs(10);
        let fetch = Arc::new(RefusingFetch::default());
        let token = CustomToken::new(ChainId::Ethereum, &format!("0x{:040x}", 1), 18).unwrap();
        let (_tokens, in_use) = watch::channel(BTreeSet::from([token]));
        let (prices, loops) = Prices::new(
            FiatCurrency::Usd,
            true,
            None,
            in_use,
            watch::channel(true).1,
            Arc::<RefusingFetch>::clone(&fetch),
            Arc::new(FakeClock::default()),
        );
        for price_loop in loops {
            tokio::spawn(price_loop);
        }
        let asked = || {
            [&fetch.quote_requests, &fetch.candle_requests, &fetch.token_requests]
                .map(|requests| requests.load(Ordering::SeqCst))
        };
        sleep(A_WHILE).await;
        let [quotes, candles, tokens] = asked();
        assert!(quotes > 0 && candles > 0 && tokens > 0, "a loop never asked");

        prices.network_returned();
        sleep(A_WHILE).await;
        // A refused quote request is followed by one that names no pair.
        assert_eq!(asked(), [quotes + 2, candles + 1, tokens + 1]);
    }

    /// The fake clock's start, a UTC midnight.
    const NOW_UNIX_SECS: i64 = 1_767_225_600;
    const SAVED_UNIX_SECS: i64 = NOW_UNIX_SECS - 3_600;
    const BTC_PRICE: &str = "\"100000000000000\"";

    fn saved_prices(version: u32, btc_as_of_unix_secs: i64) -> String {
        json!({
            "version": version,
            "quotes": {
                "btc": { "value": "100000000000000", "as_of_unix_secs": btc_as_of_unix_secs },
                "eth": { "value": "4000000000000", "as_of_unix_secs": SAVED_UNIX_SECS },
            },
            "rates": { "eur": { "value": "500000000000", "as_of_unix_secs": SAVED_UNIX_SECS } },
            "closes": { "XXBTZUSD": [[NOW_UNIX_SECS - 86_400, "90000000000000"]] },
        })
        .to_string()
    }

    fn started_with(saved: &[u8], is_enabled: bool) -> Prices {
        let (prices, _loops) = Prices::new(
            FiatCurrency::Usd,
            is_enabled,
            Some(saved),
            watch::channel(BTreeSet::new()).1,
            watch::channel(true).1,
            Arc::new(RefusingFetch::default()),
            Arc::new(FakeClock::default()),
        );
        prices
    }

    #[test]
    fn a_saved_price_is_served_at_its_own_age_before_any_request() {
        let prices = started_with(saved_prices(1, SAVED_UNIX_SECS).as_bytes(), true);
        let snapshot = prices.snapshot();
        let btc = snapshot.get(BTC).expect("bitcoin was saved");
        assert_eq!(btc.price.to_string(), "100000000000000");
        assert_eq!(btc.as_of_unix_secs, SAVED_UNIX_SECS);
        let [ether, wrapped] = [ETH, WETH].map(|asset| snapshot.get(asset).unwrap().price);
        assert_eq!(ether, wrapped, "one saved quote prices every asset of its ticker");
        assert_ne!(prices.history(), PriceHistory::default());

        prices.set_currency(FiatCurrency::Eur);
        let in_euros = prices.snapshot().get(BTC).expect("the euro's rate was saved");
        assert_eq!(in_euros.price.to_string(), "50000000000000");
    }

    #[test]
    fn a_saved_price_from_the_future_is_dropped() {
        let prices = started_with(saved_prices(1, NOW_UNIX_SECS + 1).as_bytes(), true);
        assert_eq!(prices.snapshot().get(BTC), None);
        assert!(prices.snapshot().get(ETH).is_some());
    }

    #[test]
    fn unusable_saved_prices_are_ignored() {
        let usable = saved_prices(1, SAVED_UNIX_SECS);
        let above_the_ceiling = format!("\"{}\"", 10u128.pow(21) + 1);
        let mut unusable = vec!["not json".to_owned(), saved_prices(2, SAVED_UNIX_SECS)];
        unusable.extend(
            ["\"0\"", "\"-1\"", "\"0.5\"", "100", &above_the_ceiling]
                .map(|price| usable.replace(BTC_PRICE, price)),
        );
        for saved in unusable {
            let prices = started_with(saved.as_bytes(), true);
            assert!(prices.snapshot().is_empty(), "{saved}");
            assert_eq!(prices.history(), PriceHistory::default(), "{saved}");
            assert_eq!(prices.saved(), None, "{saved}");
        }
    }

    #[test]
    fn a_feed_that_is_off_neither_reads_nor_saves_a_price() {
        let saved = saved_prices(1, SAVED_UNIX_SECS);
        let off = started_with(saved.as_bytes(), false);
        assert!(off.snapshot().is_empty());
        assert_eq!(off.history(), PriceHistory::default());

        let switched_off = started_with(saved.as_bytes(), true);
        assert!(switched_off.saved().is_some());
        switched_off.set_enabled(false);
        assert_eq!(switched_off.saved(), None);
    }

    #[test]
    fn saved_prices_survive_a_restart() {
        let prices = started_with(saved_prices(1, SAVED_UNIX_SECS).as_bytes(), true);
        let saved = prices.saved().expect("prices are held");
        let restarted = started_with(&saved, true);
        assert_eq!(restarted.snapshot(), prices.snapshot());
        assert_eq!(restarted.history(), prices.history());
        assert_eq!(restarted.saved(), Some(saved));
    }

    #[test]
    fn a_custom_tokens_price_is_never_saved() {
        let token = CustomToken::new(ChainId::Ethereum, &format!("0x{:040x}", 1), 18).unwrap();
        let price = Price::quote("2").unwrap();
        let quote = TokenQuote { token, price, as_of_unix_secs: SAVED_UNIX_SECS };

        let prices = started_with(saved_prices(1, SAVED_UNIX_SECS).as_bytes(), true);
        let without_token = prices.saved();
        prices.quotes.publish_tokens(&[quote], NOW_UNIX_SECS);
        assert!(prices.snapshot().get(AssetId::Token(token.into())).is_some());
        assert_eq!(prices.saved(), without_token);

        let only_token = started_with(b"", true);
        only_token.quotes.publish_tokens(&[quote], NOW_UNIX_SECS);
        assert_eq!(only_token.snapshot().len(), 1);
        assert_eq!(only_token.saved(), None);
    }
}
