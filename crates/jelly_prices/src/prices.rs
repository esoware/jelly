use std::collections::BTreeSet;
use std::pin::Pin;
use std::sync::Arc;

use jelly_core::{AssetId, Clock, CustomToken, FiatCurrency};
use tokio::sync::watch;

use crate::book::{PriceBook, PriceSnapshot};
use crate::candle::CandleInterval;
use crate::chart::{PriceChart, PriceCharts};
use crate::config::PriceFeedConfig;
use crate::feed::PriceFeed;
use crate::fetch::{Fetch, RestingFetch};
use crate::history::{PriceHistory, PriceHistoryFeed};
use crate::switch::wait_until_disabled;
use crate::token_feed::TokenPoller;

const TARGET: &str = "jelly::prices";

type PriceLoop = Pin<Box<dyn Future<Output = ()> + Send>>;

/// The loops `new` returns end once this drops.
#[derive(Debug)]
pub struct Prices {
    quotes: PriceFeed,
    history: PriceHistoryFeed,
    charts: PriceCharts,
    switch: watch::Sender<bool>,
}

impl Prices {
    /// `tokens` are the custom ones to price. Their provider learns which, so the channel must
    /// hold only those an unlocked wallet shows.
    pub fn new(
        config: &PriceFeedConfig,
        currency: FiatCurrency,
        is_enabled: bool,
        tokens: watch::Receiver<BTreeSet<CustomToken>>,
        fetch: Arc<dyn Fetch>,
        clock: Arc<dyn Clock>,
    ) -> (Self, [PriceLoop; 3]) {
        let fetch: Arc<dyn Fetch> = Arc::new(RestingFetch::new(fetch, Arc::clone(&clock)));
        let (history, history_loader) =
            PriceHistoryFeed::new(config, Arc::clone(&fetch), Arc::clone(&clock));
        let charts = PriceCharts::new(config, Arc::clone(&fetch), Arc::clone(&clock));
        let (quotes, poller) =
            PriceFeed::new(config, currency, Arc::clone(&fetch), Arc::clone(&clock));
        let token_poller = TokenPoller::new(quotes.clone(), tokens, fetch, clock);
        let (switch, enabled) = watch::channel(is_enabled);
        let loops: [PriceLoop; 3] = [
            Box::pin(history_loader.run(enabled.clone())),
            Box::pin(token_poller.run(enabled.clone())),
            Box::pin(poller.run(enabled)),
        ];
        (Self { quotes, history, charts, switch }, loops)
    }

    pub fn snapshot(&self) -> PriceSnapshot {
        self.quotes.snapshot()
    }

    pub fn subscribe(&self) -> watch::Receiver<PriceBook> {
        self.quotes.subscribe()
    }

    pub fn history(&self) -> PriceHistory {
        self.history.snapshot()
    }

    pub fn subscribe_history(&self) -> watch::Receiver<PriceHistory> {
        self.history.subscribe()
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
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use jelly_core::{ChainId, Token, TokenId, test_util::FakeClock};
    use tokio::sync::Semaphore;
    use tokio::task::yield_now;

    use super::*;
    use crate::candle::CandleRequest;
    use crate::error::PriceError;
    use crate::fixtures::settle;
    use crate::llama::TokenQuoteRequest;
    use crate::quote::QuoteRequest;

    const BTC: AssetId = AssetId::Native(ChainId::Bitcoin);
    const ETH: AssetId = AssetId::Native(ChainId::Ethereum);
    const WETH: AssetId = AssetId::Token(Token::Listed(TokenId::WethErc20));

    #[derive(Debug, Default)]
    struct RefusingFetch {
        candle_requests: AtomicUsize,
        /// Each refusal waits for a permit and gives it back.
        held_refusals: Option<Semaphore>,
    }

    #[async_trait]
    impl Fetch for RefusingFetch {
        async fn fetch_quotes(&self, _request: &QuoteRequest) -> Result<String, PriceError> {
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
            Err(PriceError::Refused)
        }
    }

    #[tokio::test]
    async fn a_chart_is_fetched_only_while_the_feed_is_on() {
        let fetch = Arc::new(RefusingFetch::default());
        let (prices, _loops) = Prices::new(
            &PriceFeedConfig::default(),
            FiatCurrency::Usd,
            false,
            watch::channel(BTreeSet::new()).1,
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
            &PriceFeedConfig::default(),
            FiatCurrency::Usd,
            true,
            watch::channel(BTreeSet::new()).1,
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
}
