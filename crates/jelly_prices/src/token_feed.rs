use std::collections::BTreeSet;
use std::sync::Arc;

use jelly_core::{Clock, CustomToken};
use tokio::sync::watch;
use tokio::time::sleep;

use crate::feed::{PassOutcome, PassReport, PriceFeed};
use crate::fetch::Fetch;
use crate::llama::TokenQuoteRequest;
use crate::schedule::Schedule;
use crate::switch::{wait_until_disabled, wait_until_enabled};

const TARGET: &str = "jelly::prices::tokens";

#[derive(Debug)]
pub(crate) struct TokenPoller {
    feed: PriceFeed,
    fetch: Arc<dyn Fetch>,
    clock: Arc<dyn Clock>,
    network_returned: watch::Receiver<()>,
    schedule: Schedule,
}

impl TokenPoller {
    pub(crate) fn new(
        feed: PriceFeed,
        fetch: Arc<dyn Fetch>,
        clock: Arc<dyn Clock>,
        network_returned: watch::Receiver<()>,
    ) -> Self {
        Self { feed, fetch, clock, network_returned, schedule: Schedule::default() }
    }

    pub(crate) async fn run(
        mut self,
        mut tokens: watch::Receiver<BTreeSet<CustomToken>>,
        mut enabled: watch::Receiver<bool>,
    ) {
        loop {
            if !*enabled.borrow_and_update() {
                self.feed.keep_tokens(&BTreeSet::new());
                if !wait_until_enabled(&mut enabled).await {
                    return;
                }
            }
            let requests = {
                let in_use = tokens.borrow_and_update();
                self.feed.keep_tokens(&in_use);
                TokenQuoteRequest::for_tokens(&in_use)
            };
            // Cuts a pass short, since its next request could name a token no longer in use.
            let is_running = tokio::select! {
                biased;
                is_running = wait_until_disabled(&mut enabled) => is_running,
                changed = tokens.changed() => changed.is_ok(),
                () = async {
                    self.network_returned.mark_unchanged();
                    let report = self.poll_once(&requests).await;
                    let delay = self.schedule.next_delay(report);
                    tokio::select! {
                        Ok(()) = self.network_returned.changed(), if report.is_failure() => {}
                        () = sleep(delay) => {}
                    }
                }, if !requests.is_empty() => true,
            };
            if !is_running {
                return;
            }
        }
    }

    async fn poll_once(&self, requests: &[TokenQuoteRequest]) -> PassReport {
        let failed = PassReport { outcome: PassOutcome::Failed, ..PassReport::default() };
        let mut report = PassReport { outcome: PassOutcome::Answered, ..PassReport::default() };
        let mut missing = 0;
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
                    missing += request.len() - prices.len();
                    self.feed.publish_tokens(&prices, now_unix_secs);
                }
                Err(error) => {
                    let retry_after = error.retry_after(now_unix_secs);
                    tracing::warn!(target: TARGET, %error, "a token price request failed");
                    return PassReport { retry_after, ..failed };
                }
            }
        }
        tracing::debug!(
            target: TARGET,
            quoted = report.quoted,
            missing,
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
    use parking_lot::Mutex;
    use tokio::sync::Notify;
    use tokio::time::advance;

    use super::*;
    use crate::candle::CandleRequest;
    use crate::error::PriceError;
    use crate::fixtures::{rate_limited, settle};
    use crate::prices::Prices;
    use crate::quote::QuoteRequest;

    fn token(byte: u8) -> CustomToken {
        CustomToken::new(ChainId::Ethereum, &format!("0x{byte:040x}"), 18).unwrap()
    }

    #[derive(Debug, Default)]
    struct TokenFetch {
        asked: Mutex<Vec<String>>,
        is_failing: Mutex<bool>,
        is_naming_nothing: Mutex<bool>,
        retry_after: Mutex<Option<Duration>>,
        /// How long ago the provider last saw the tokens trade.
        price_age_secs: Mutex<i64>,
        held_answer: Mutex<Option<Arc<Notify>>>,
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
            let held_answer = self.held_answer.lock().take();
            if let Some(held_answer) = held_answer {
                held_answer.notified().await;
            }
            if *self.is_failing.lock() {
                return Err(PriceError::Refused);
            }
            let asked = *self.retry_after.lock();
            if let Some(wait) = asked {
                return Err(rate_limited(wait));
            }
            if *self.is_naming_nothing.lock() {
                return Ok(r#"{"coins":{}}"#.to_owned());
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
            FiatCurrency::Usd,
            is_enabled,
            None,
            in_use,
            watch::channel(true).1,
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
    async fn a_price_is_as_old_as_the_provider_says() {
        for (age_secs, as_of_unix_secs) in
            [(3 * 3_600, now_unix_secs() - 3 * 3_600), (-60, now_unix_secs())]
        {
            let (prices, tokens, fetch) = started(true);
            *fetch.price_age_secs.lock() = age_secs;
            tokens.send_replace([token(1)].into());
            settle().await;
            let snapshot = prices.snapshot();
            let record = snapshot.get(AssetId::Token(token(1).into()));
            assert_eq!(record.unwrap().as_of_unix_secs, as_of_unix_secs, "{age_secs}");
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
    async fn a_token_left_out_of_an_answer_keeps_its_dated_price() {
        let clock = Arc::new(FakeClock::default());
        let (prices, tokens, fetch) = started_at(true, Arc::clone(&clock));
        tokens.send_replace([token(1)].into());
        settle().await;

        *fetch.is_naming_nothing.lock() = true;
        clock.advance(Duration::from_mins(16));
        advance(Duration::from_mins(16)).await;
        settle().await;
        assert_eq!(fetch.asked(), 2);
        let snapshot = prices.snapshot();
        let record = snapshot.get(AssetId::Token(token(1).into())).expect("the last price stands");
        assert_eq!(record.as_of_unix_secs, now_unix_secs(), "it is as old as it was");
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
        advance(resting_for).await;
        settle().await;
        assert_eq!((fetch.asked(), prices.snapshot().len()), (3, 2), "the wait expired");
    }

    #[tokio::test(start_paused = true)]
    async fn a_returning_network_does_not_shorten_the_wait_a_provider_asked_for() {
        let (prices, tokens, fetch) = started(true);
        *fetch.retry_after.lock() = Some(Duration::from_mins(10));
        tokens.send_replace([token(1)].into());
        settle().await;
        assert_eq!(fetch.asked(), 1);

        prices.network_returned();
        sleep(Duration::from_secs(1)).await;
        assert_eq!(fetch.asked(), 1, "the wait was not honored");
    }

    #[tokio::test(start_paused = true)]
    async fn bug_a_pass_sends_no_further_request_once_the_feed_is_switched_off() {
        let (prices, tokens, fetch) = started(true);
        let answer = Arc::new(Notify::new());
        *fetch.held_answer.lock() = Some(Arc::clone(&answer));
        // One more than fits in a request.
        tokens.send_replace((0..51).map(token).collect());
        settle().await;
        assert_eq!(fetch.asked(), 1, "the first request is waiting for its answer");

        prices.set_enabled(false);
        settle().await;
        answer.notify_one();
        settle().await;
        assert_eq!(fetch.asked(), 1, "a switched-off feed asked about the remaining token");
    }
}
