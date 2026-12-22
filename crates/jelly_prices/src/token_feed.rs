use std::collections::BTreeSet;
use std::sync::Arc;

use jelly_core::{Clock, CustomToken, Deadline};
use tokio::sync::watch;
use tokio::time::sleep;

use crate::feed::{PassOutcome, PassReport, PriceFeed};
use crate::fetch::Fetch;
use crate::llama::TokenQuoteRequest;
use crate::schedule::Schedule;
use crate::switch::{wait_until_disabled, wait_until_enabled};

const TARGET: &str = "jelly::prices::tokens";

/// Shares the book with the main poller, which also expires what this one publishes.
#[derive(Debug)]
pub(crate) struct TokenPoller {
    feed: PriceFeed,
    tokens: watch::Receiver<BTreeSet<CustomToken>>,
    fetch: Arc<dyn Fetch>,
    clock: Arc<dyn Clock>,
    schedule: Schedule,
    resting_until: Deadline,
}

impl TokenPoller {
    pub(crate) fn new(
        feed: PriceFeed,
        tokens: watch::Receiver<BTreeSet<CustomToken>>,
        fetch: Arc<dyn Fetch>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let schedule = Schedule::seeded(clock.as_ref());
        Self { feed, tokens, fetch, clock, schedule, resting_until: Deadline::EXPIRED }
    }

    pub(crate) async fn run(mut self, mut enabled: watch::Receiver<bool>) {
        loop {
            if !*enabled.borrow_and_update() {
                self.feed.keep_tokens(&BTreeSet::new());
                if !wait_until_enabled(&mut enabled).await {
                    return;
                }
            }
            let tokens = self.tokens.borrow_and_update().clone();
            self.feed.keep_tokens(&tokens);
            let requests = TokenQuoteRequest::for_tokens(&tokens);
            let delay = if requests.is_empty() {
                None
            } else {
                let report = self.poll_once(&requests).await;
                Some(self.schedule.next_delay(report))
            };
            let is_running = tokio::select! {
                () = sleep(delay.unwrap_or_default()), if delay.is_some() => true,
                changed = self.tokens.changed() => changed.is_ok(),
                is_running = wait_until_disabled(&mut enabled) => is_running,
            };
            if !is_running {
                return;
            }
        }
    }

    async fn poll_once(&mut self, requests: &[TokenQuoteRequest]) -> PassReport {
        if !self.resting_until.is_expired(self.clock.as_ref()) {
            return PassReport { outcome: PassOutcome::Resting, ..PassReport::default() };
        }
        let failed = PassReport { outcome: PassOutcome::Failed, ..PassReport::default() };
        let mut report = PassReport { outcome: PassOutcome::Answered, ..PassReport::default() };
        let now_unix_secs = match self.clock.now_secs() {
            Ok(now_unix_secs) => now_unix_secs,
            Err(error) => {
                tracing::warn!(target: TARGET, %error, "the token price pass didn't run");
                return failed;
            }
        };
        for request in requests {
            let answer = self.fetch.fetch_tokens(request).await;
            match answer.and_then(|body| request.decode(&body)) {
                Ok(prices) => {
                    report.quoted += prices.len();
                    report.missing += request.len() - prices.len();
                    self.feed.publish_tokens(&prices, now_unix_secs);
                }
                Err(error) => {
                    let retry_after = error.retry_after(now_unix_secs);
                    if let Some(wait) = retry_after {
                        self.resting_until = self.clock.deadline_in(wait);
                    }
                    tracing::warn!(target: TARGET, %error, "a token price request failed");
                    return PassReport { retry_after, ..failed };
                }
            }
        }
        tracing::debug!(
            target: TARGET,
            quoted = report.quoted,
            missing = report.missing,
            "a token price pass finished"
        );
        report
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use async_trait::async_trait;
    use jelly_core::{AssetId, ChainId, FiatCurrency, test_util::FakeClock};
    use jelly_net::{NetError, RetryAfter};
    use parking_lot::Mutex;
    use tokio::task::yield_now;
    use tokio::time::advance;

    use super::*;
    use crate::candle::CandleRequest;
    use crate::config::PriceFeedConfig;
    use crate::error::PriceError;
    use crate::llama;
    use crate::prices::Prices;
    use crate::quote::QuoteRequest;

    fn token(byte: u8) -> CustomToken {
        CustomToken::new(ChainId::Ethereum, &format!("0x{byte:040x}"), 18).unwrap()
    }

    #[derive(Debug, Default)]
    struct TokenFetch {
        asked: Mutex<Vec<String>>,
        is_failing: Mutex<bool>,
        retry_after: Mutex<Option<Duration>>,
        /// How long ago the provider last saw the tokens trade.
        price_age_secs: Mutex<i64>,
    }

    impl TokenFetch {
        fn asked(&self) -> usize {
            self.asked.lock().len()
        }
    }

    #[async_trait]
    impl Fetch for TokenFetch {
        async fn fetch_quotes(&self, _request: &QuoteRequest) -> Result<String, PriceError> {
            Err(PriceError::Refused)
        }

        async fn fetch_candles(&self, _request: &CandleRequest) -> Result<String, PriceError> {
            Err(PriceError::Refused)
        }

        async fn fetch_tokens(&self, request: &TokenQuoteRequest) -> Result<String, PriceError> {
            self.asked.lock().push(request.url().to_owned());
            if *self.is_failing.lock() {
                return Err(PriceError::Refused);
            }
            let asked = *self.retry_after.lock();
            if let Some(wait) = asked {
                let retry_after = Some(RetryAfter::After(wait));
                return Err(NetError::RateLimited { endpoint: llama::label(), retry_after }.into());
            }
            let timestamp = now_unix_secs() - *self.price_age_secs.lock();
            let keys = request.url().rsplit_once('/').unwrap().1;
            let coins: Vec<String> = keys
                .split(',')
                .map(|key| {
                    format!(r#""{key}":{{"price":2,"timestamp":{timestamp},"confidence":0.99}}"#)
                })
                .collect();
            Ok(format!(r#"{{"coins":{{{}}}}}"#, coins.join(",")))
        }
    }

    fn now_unix_secs() -> i64 {
        FakeClock::default().now_secs().unwrap()
    }

    async fn settle() {
        for _ in 0..16 {
            yield_now().await;
        }
    }

    fn started(
        is_enabled: bool,
    ) -> (Prices, watch::Sender<BTreeSet<CustomToken>>, Arc<TokenFetch>) {
        started_at(is_enabled, Arc::new(FakeClock::default()))
    }

    fn started_at(
        is_enabled: bool,
        clock: Arc<FakeClock>,
    ) -> (Prices, watch::Sender<BTreeSet<CustomToken>>, Arc<TokenFetch>) {
        let fetch = Arc::new(TokenFetch::default());
        let (tokens, in_use) = watch::channel(BTreeSet::new());
        let (prices, loops) = Prices::new(
            &PriceFeedConfig { tickers: BTreeSet::new() },
            FiatCurrency::Usd,
            is_enabled,
            in_use,
            Arc::<TokenFetch>::clone(&fetch),
            clock,
        );
        for price_loop in loops {
            tokio::spawn(price_loop);
        }
        (prices, tokens, fetch)
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_tokens_in_use_are_asked_about_and_priced() {
        let (prices, tokens, fetch) = started(true);
        settle().await;
        assert_eq!(fetch.asked(), 0, "nobody is asked about nothing");

        tokens.send_replace([token(1), token(2)].into());
        settle().await;
        assert_eq!(prices.snapshot().len(), 2);
        assert!(prices.snapshot().get(AssetId::Token(token(1).into())).is_some());

        tokens.send_replace([token(2)].into());
        settle().await;
        assert_eq!(prices.snapshot().len(), 1, "a token no longer used loses its price");
        assert!(!fetch.asked.lock().last().unwrap().contains(token(1).contract()));

        tokens.send_replace(BTreeSet::new());
        settle().await;
        assert!(prices.snapshot().is_empty());
        let asked = fetch.asked();
        advance(Duration::from_hours(1)).await;
        settle().await;
        assert_eq!(fetch.asked(), asked, "a locked wallet asks nothing");
    }

    #[tokio::test(start_paused = true)]
    async fn a_price_is_as_old_as_the_provider_says_and_one_past_a_day_is_none() {
        for (age_secs, as_of_unix_secs) in [
            (3 * 3_600, Some(now_unix_secs() - 3 * 3_600)),
            (-60, Some(now_unix_secs())),
            (25 * 3_600, None),
        ] {
            let (prices, tokens, fetch) = started(true);
            *fetch.price_age_secs.lock() = age_secs;
            tokens.send_replace([token(1)].into());
            settle().await;
            let snapshot = prices.snapshot();
            let record = snapshot.get(AssetId::Token(token(1).into()));
            assert_eq!(record.map(|record| record.as_of_unix_secs), as_of_unix_secs, "{age_secs}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_asked_while_the_feed_is_off() {
        let (prices, tokens, fetch) = started(false);
        tokens.send_replace([token(1)].into());
        settle().await;
        assert_eq!(fetch.asked(), 0);

        prices.set_enabled(true);
        settle().await;
        assert_eq!((fetch.asked(), prices.snapshot().len()), (1, 1));

        prices.set_enabled(false);
        settle().await;
        assert!(prices.snapshot().is_empty(), "a price is dropped with the feed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_pass_keeps_the_last_price_and_asks_again() {
        let (prices, tokens, fetch) = started(true);
        tokens.send_replace([token(1)].into());
        settle().await;
        *fetch.is_failing.lock() = true;
        advance(Duration::from_secs(76)).await;
        settle().await;
        assert_eq!((fetch.asked(), prices.snapshot().len()), (2, 1));
        *fetch.is_failing.lock() = false;
        advance(Duration::from_mins(15)).await;
        settle().await;
        assert!(fetch.asked() > 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_that_asks_to_be_left_alone_is_left_alone_whatever_the_user_changes() {
        let clock = Arc::new(FakeClock::default());
        let (prices, tokens, fetch) = started_at(true, Arc::clone(&clock));
        tokens.send_replace([token(1), token(2)].into());
        settle().await;
        let resting_for = Duration::from_mins(10);
        *fetch.retry_after.lock() = Some(resting_for);
        advance(Duration::from_secs(76)).await;
        settle().await;
        assert_eq!((fetch.asked(), prices.snapshot().len()), (2, 2));

        tokens.send_replace([token(2), token(3)].into());
        settle().await;
        assert_eq!(prices.snapshot().len(), 1, "a token no longer used still loses its price");
        prices.set_enabled(false);
        settle().await;
        prices.set_enabled(true);
        settle().await;
        assert_eq!(fetch.asked(), 2, "the wait was not honored");

        *fetch.retry_after.lock() = None;
        clock.advance(resting_for);
        advance(Duration::from_secs(76)).await;
        settle().await;
        assert_eq!((fetch.asked(), prices.snapshot().len()), (3, 2), "the wait expired");
    }
}
