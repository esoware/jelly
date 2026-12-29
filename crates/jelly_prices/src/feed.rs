use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{Clock, CustomToken, FiatCurrency};
use tokio::sync::watch;
use tokio::time::sleep;

use crate::book::{PriceBook, PriceSnapshot, Published};
use crate::error::PriceError;
use crate::fetch::Fetch;
use crate::llama::TokenQuote;
use crate::quote::{QuoteRequest, Quotes};
use crate::schedule::{CLOCK_CHECK_INTERVAL, Schedule};
use crate::switch::{wait_until_disabled, wait_until_enabled};
use crate::ticker::Ticker;

const TARGET: &str = "jelly::prices::feed";

#[derive(Debug, Clone)]
pub(crate) struct PriceFeed {
    book: watch::Sender<PriceBook>,
}

impl PriceFeed {
    pub(crate) fn new(
        currency: FiatCurrency,
        fetch: Arc<dyn Fetch>,
        clock: Arc<dyn Clock>,
    ) -> (Self, PricePoller) {
        let feed = Self { book: watch::Sender::new(PriceBook::new(currency)) };
        let poller = PricePoller {
            feed: feed.clone(),
            request: QuoteRequest::for_tickers(&Ticker::all().collect()),
            fetch,
            clock,
            schedule: Schedule::default(),
        };
        (feed, poller)
    }

    pub(crate) fn snapshot(&self) -> PriceSnapshot {
        self.book.borrow().snapshot()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<PriceBook> {
        self.book.subscribe()
    }

    pub(crate) fn currency(&self) -> FiatCurrency {
        self.book.borrow().currency()
    }

    pub(crate) fn set_currency(&self, currency: FiatCurrency) {
        self.book.send_if_modified(|book| book.set_currency(currency));
    }

    fn clear(&self) {
        self.book.send_if_modified(PriceBook::clear);
    }

    fn publish(&self, quotes: &Quotes, now_unix_secs: i64) -> Published {
        let mut published = Published::default();
        self.book.send_if_modified(|book| {
            published = book.apply_pass(quotes, now_unix_secs);
            published.has_changes()
        });
        published
    }

    pub(crate) fn publish_tokens(&self, quotes: &[TokenQuote], now_unix_secs: i64) {
        self.book.send_if_modified(|book| book.apply_tokens(quotes, now_unix_secs).has_changes());
    }

    pub(crate) fn keep_tokens(&self, tokens: &BTreeSet<CustomToken>) {
        self.book.send_if_modified(|book| book.keep_tokens(tokens));
    }

    fn expire(&self, now_unix_secs: i64) -> usize {
        let mut discarded = 0;
        self.book.send_if_modified(|book| {
            discarded = book.expire(now_unix_secs);
            discarded > 0
        });
        discarded
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PassOutcome {
    #[default]
    Failed,
    Answered,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PassReport {
    pub(crate) outcome: PassOutcome,
    pub(crate) quoted: usize,
    pub(crate) rejected: usize,
    pub(crate) rated: usize,
    pub(crate) unrated: usize,
    pub(crate) moved: usize,
    pub(crate) refreshed: usize,
    pub(crate) retry_after: Option<Duration>,
}

impl PassReport {
    pub(crate) const fn is_failure(&self) -> bool {
        self.quoted == 0 && (matches!(self.outcome, PassOutcome::Failed) || self.rejected > 0)
    }
}

#[derive(Debug)]
pub(crate) struct PricePoller {
    feed: PriceFeed,
    request: QuoteRequest,
    fetch: Arc<dyn Fetch>,
    clock: Arc<dyn Clock>,
    schedule: Schedule,
}

impl PricePoller {
    pub(crate) async fn run(mut self, mut enabled: watch::Receiver<bool>) {
        loop {
            if !*enabled.borrow_and_update() {
                self.feed.clear();
                if !wait_until_enabled(&mut enabled).await {
                    return;
                }
            }
            let is_running = tokio::select! {
                biased;
                is_running = wait_until_disabled(&mut enabled) => is_running,
                () = async {
                    let report = self.poll_once().await;
                    let delay = self.schedule.next_delay(report);
                    self.expire_during(delay).await;
                } => true,
            };
            if !is_running {
                return;
            }
        }
    }

    async fn poll_once(&mut self) -> PassReport {
        let now_unix_secs = match self.clock.now_secs() {
            Ok(now_unix_secs) => now_unix_secs,
            Err(error) => {
                tracing::warn!(target: TARGET, %error, "the price pass didn't run");
                return PassReport { outcome: PassOutcome::Failed, ..PassReport::default() };
            }
        };
        let answer = self.fetch.fetch_quotes(&self.request).await;
        let mut decoded = answer.and_then(|body| self.request.decode(&body));
        if matches!(decoded, Err(PriceError::Refused)) {
            decoded = self.ask_for_every_pair().await;
        }
        let (outcome, quotes, retry_after) = match decoded {
            Ok(quotes) => {
                log_rejections(&quotes);
                (PassOutcome::Answered, quotes, None)
            }
            Err(error) => {
                let retry_after = error.retry_after(now_unix_secs);
                tracing::warn!(target: TARGET, %error, "a price request failed");
                (PassOutcome::Failed, Quotes::default(), retry_after)
            }
        };

        let published = self.feed.publish(&quotes, now_unix_secs);
        let report = PassReport {
            outcome,
            quoted: quotes.accepted.len(),
            rejected: quotes.rejected.len(),
            rated: quotes.rates.len(),
            unrated: quotes.unrated.len(),
            moved: published.moved,
            refreshed: published.refreshed,
            retry_after,
        };
        log_pass(&report);
        report
    }

    /// Kraken reports an unlisted pair and an outage the same way. Only an answer here means that a
    /// pair is gone.
    async fn ask_for_every_pair(&mut self) -> Result<Quotes, PriceError> {
        let body = self.fetch.fetch_quotes(&self.request.for_every_pair()).await?;
        let quotes = self.request.decode(&body)?;
        self.request.drop_pairs_missing_in(&body);
        Ok(quotes)
    }

    /// The token poller publishes into the same book, which can bring the next expiry closer.
    async fn expire_during(&self, delay: Duration) {
        let mut book = self.feed.subscribe();
        let waiting = sleep(delay);
        tokio::pin!(waiting);
        loop {
            let until_check = self
                .clock
                .now_secs()
                .ok()
                .and_then(|now_unix_secs| book.borrow_and_update().until_expiry(now_unix_secs))
                .map(|until_expiry| until_expiry.min(CLOCK_CHECK_INTERVAL));
            tokio::select! {
                () = &mut waiting => return,
                Ok(()) = book.changed() => {}
                () = sleep(until_check.unwrap_or_default()), if until_check.is_some() => {
                    if let Ok(now_unix_secs) = self.clock.now_secs() {
                        let discarded = self.feed.expire(now_unix_secs);
                        if discarded > 0 {
                            tracing::debug!(
                                target: TARGET,
                                discarded,
                                "prices too old to show were dropped"
                            );
                        }
                    }
                }
            }
        }
    }
}

fn log_rejections(quotes: &Quotes) {
    for rejected in &quotes.rejected {
        tracing::debug!(
            target: TARGET,
            ticker = rejected.ticker.coin().as_str(),
            reason = rejected.reason.as_str(),
            "a quote wasn't usable"
        );
    }
    for unrated in &quotes.unrated {
        tracing::debug!(
            target: TARGET,
            currency = unrated.currency.as_str(),
            reason = unrated.reason.as_str(),
            "a rate wasn't usable"
        );
    }
}

fn log_pass(report: &PassReport) {
    if report.is_failure() {
        tracing::warn!(
            target: TARGET,
            outcome = ?report.outcome,
            rejected = report.rejected,
            "no price was updated"
        );
        return;
    }
    tracing::debug!(
        target: TARGET,
        outcome = ?report.outcome,
        quoted = report.quoted,
        rated = report.rated,
        unrated = report.unrated,
        moved = report.moved,
        refreshed = report.refreshed,
        rejected = report.rejected,
        "a price pass finished"
    );
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::future::pending;
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};

    use async_trait::async_trait;
    use jelly_core::{
        AssetId, ChainId, Coin, FailureKind, duration_millis,
        test_util::{FailingClock, FakeClock, endpoint},
    };
    use jelly_net::NetError;
    use parking_lot::Mutex;
    use tokio::task::yield_now;
    use tokio::time::{advance, timeout};

    use super::*;
    use crate::book::DISCARD_AFTER;
    use crate::candle::CandleRequest;
    use crate::fixtures::{kraken_key, kraken_rate_key, rate_limited, rated_currencies, settle};
    use crate::llama::TokenQuoteRequest;

    const BTC: AssetId = AssetId::Native(ChainId::Bitcoin);
    const ETH: AssetId = AssetId::Native(ChainId::Ethereum);

    const PRICED_ASSETS: usize = AssetId::COUNT;

    const RATED_CURRENCIES: usize = FiatCurrency::COUNT - 1;

    const fn assert_send_sync<T: Send + Sync>() {}

    const _: () = assert_send_sync::<PriceFeed>();
    const _: () = assert_send_sync::<PricePoller>();

    fn answering_everything() -> Harness {
        harness(ScriptedFetch::new(everything_at("100.0")))
    }

    #[tokio::test]
    async fn one_pass_prices_every_asset() {
        let mut harness = answering_everything();
        let report = harness.poller.poll_once().await;

        assert_eq!(report.outcome, PassOutcome::Answered);
        assert_eq!(report.quoted, Ticker::all().count(), "every ticker was priced");
        assert_eq!(report.rated, RATED_CURRENCIES);
        assert_eq!(report.unrated, 0);
        assert_eq!(report.moved, PRICED_ASSETS + RATED_CURRENCIES);
        assert!(!report.is_failure());

        let snapshot = harness.feed.snapshot();
        assert_eq!(snapshot.currency(), FiatCurrency::Usd);
        assert_eq!(snapshot.len(), PRICED_ASSETS);
        let btc = snapshot.get(BTC).expect("bitcoin is priced");
        assert_eq!(btc.price.to_string(), "100000000000000");
        assert_eq!(btc.as_of_unix_secs, harness.started_unix_secs);
    }

    const UNKNOWN_PAIR: &str = r#"{"error":["EQuery:Unknown asset pair"],"result":{}}"#;

    /// Kraken at a time when it no longer lists `pair`.
    fn without(pair: &'static str) -> impl Fn(&QuoteRequest) -> Reply + Send + Sync {
        let script = everything_at("100.0");
        move |request| {
            if request.url().contains(pair) {
                return Reply::Body(UNKNOWN_PAIR.to_owned());
            }
            let Reply::Body(body) = script(request) else { unreachable!("it always answers") };
            Reply::Body(body.replace(pair, "OTHERUSD"))
        }
    }

    #[tokio::test]
    async fn bug_one_unlisted_pair_costs_one_price() {
        for (coin, chain) in [(Coin::Gram, ChainId::Ton), (Coin::Pol, ChainId::Polygon)] {
            let mut harness = harness(ScriptedFetch::new(without(kraken_key(Ticker::of(coin)))));
            harness.poller.poll_once().await;
            let snapshot = harness.feed.snapshot();
            assert!(snapshot.get(BTC).is_some(), "{coin:?} silenced bitcoin");
            assert_eq!(snapshot.get(AssetId::Native(chain)), None);
            assert_eq!(snapshot.len(), PRICED_ASSETS - 1);
            assert_eq!(harness.fetch.count(), 2);

            harness.poller.poll_once().await;
            assert_eq!(harness.fetch.count(), 3, "the pair that is gone was named again");
        }
    }

    #[tokio::test]
    async fn a_rate_kraken_no_longer_lists_costs_only_that_currency() {
        let franc = kraken_rate_key(FiatCurrency::Chf).expect("a pair");
        let mut harness = harness(ScriptedFetch::new(without(franc)));
        for (currency, count) in [(FiatCurrency::Eur, PRICED_ASSETS), (FiatCurrency::Chf, 0)] {
            harness.poller.poll_once().await;
            harness.feed.set_currency(currency);
            assert_eq!(harness.feed.snapshot().len(), count, "{currency:?}");
        }
        assert_eq!(harness.fetch.count(), 3, "the pair that is gone was named again");
    }

    #[tokio::test]
    async fn an_outage_kraken_reports_like_an_unlisted_pair_changes_no_request() {
        let is_down = Arc::new(AtomicBool::new(true));
        let script = everything_at("100.0");
        let mut harness = harness(ScriptedFetch::new({
            let is_down = Arc::clone(&is_down);
            move |request| {
                if is_down.load(Ordering::SeqCst) {
                    return Reply::Body(r#"{"error":["EService:Unavailable"]}"#.to_owned());
                }
                script(request)
            }
        }));
        assert!(harness.poller.poll_once().await.is_failure());
        is_down.store(false, Ordering::SeqCst);
        harness.poller.poll_once().await;
        assert_eq!(harness.feed.snapshot().len(), PRICED_ASSETS, "a pair was left out");
        assert_eq!(harness.fetch.count(), 3, "the pairs are still named");
    }

    #[tokio::test]
    async fn a_pass_sends_one_request_for_every_ticker() {
        let mut harness = answering_everything();
        harness.poller.poll_once().await;

        assert_eq!(harness.fetch.calls(), [Call { tickers: Ticker::all().collect() }]);
    }

    #[tokio::test]
    async fn a_price_in_another_currency_is_the_dollar_price_times_the_rate() {
        let mut harness = answering_everything();
        harness.poller.poll_once().await;

        let cases = [
            (FiatCurrency::Eur, "50000000000000"),
            (FiatCurrency::Jpy, "200000000000000"),
            (FiatCurrency::Usd, "100000000000000"),
        ];
        for (currency, expected) in cases {
            harness.feed.set_currency(currency);
            let snapshot = harness.feed.snapshot();
            assert_eq!(snapshot.currency(), currency);
            assert_eq!(snapshot.len(), PRICED_ASSETS, "{currency}");
            assert_eq!(
                snapshot.get(BTC).map(|record| record.price.to_string()),
                Some(expected.to_owned()),
                "{currency}"
            );
        }
    }

    #[tokio::test]
    async fn switching_currency_reprices_at_once_without_a_request() {
        let mut harness = answering_everything();
        harness.poller.poll_once().await;
        let mut watcher = harness.feed.subscribe();
        watcher.borrow_and_update();

        harness.feed.set_currency(FiatCurrency::Gbp);
        assert!(watcher.has_changed().expect("the feed is alive"), "the switch was not published");
        assert_eq!(watcher.borrow_and_update().currency(), FiatCurrency::Gbp);
        assert_eq!(harness.fetch.count(), 1, "the switch sent a request");

        harness.feed.set_currency(FiatCurrency::Gbp);
        assert!(
            !watcher.has_changed().expect("the feed is alive"),
            "the same currency is not news"
        );
    }

    #[tokio::test]
    async fn without_its_rate_a_currency_shows_no_price_at_all() {
        let mut harness = harness(ScriptedFetch::new(|_| {
            Reply::Body(kraken_body(&[(Ticker::of(Coin::Btc), "100.0")]))
        }));
        let report = harness.poller.poll_once().await;
        assert_eq!(report.rated, 0);
        assert_eq!(report.unrated, RATED_CURRENCIES);
        assert!(!report.is_failure(), "a pass that priced a coin is not an outage");

        harness.feed.set_currency(FiatCurrency::Chf);
        let snapshot = harness.feed.snapshot();
        assert_eq!(snapshot.currency(), FiatCurrency::Chf);
        assert!(snapshot.is_empty(), "a dollar price was shown as francs");

        harness.feed.set_currency(FiatCurrency::Usd);
        assert!(harness.feed.snapshot().get(BTC).is_some());
    }

    #[tokio::test]
    async fn a_converted_price_is_as_old_as_its_older_quote() {
        let is_rating = Arc::new(AtomicBool::new(true));
        let script = everything_at("100.0");
        let mut harness = harness(ScriptedFetch::new({
            let is_rating = Arc::clone(&is_rating);
            move |request| {
                if is_rating.load(Ordering::SeqCst) {
                    script(request)
                } else {
                    Reply::Body(kraken_body(&[(Ticker::of(Coin::Btc), "100.0")]))
                }
            }
        }));
        harness.feed.set_currency(FiatCurrency::Aud);
        harness.poller.poll_once().await;

        is_rating.store(false, Ordering::SeqCst);
        harness.clock.advance(Duration::from_secs(60));
        harness.poller.poll_once().await;

        let btc =
            harness.feed.snapshot().get(BTC).expect("bitcoin is priced in australian dollars");
        assert_eq!(
            btc.as_of_unix_secs, harness.started_unix_secs,
            "the rate is a minute older than the price"
        );
        let book = harness.feed.subscribe().borrow().clone();
        let usd = book.usd_prices().get(&BTC).expect("a dollar price");
        assert_eq!(usd.as_of_unix_secs, harness.started_unix_secs + 60);
    }

    #[tokio::test]
    async fn a_partial_answer_prices_only_what_it_names() {
        let mut harness = harness(ScriptedFetch::new(|_| {
            Reply::Body(kraken_body(&[(Ticker::of(Coin::Eth), "4218.07")]))
        }));

        let report = harness.poller.poll_once().await;
        assert_eq!(report.outcome, PassOutcome::Answered);
        assert_eq!(report.quoted, 1);
        assert_eq!(report.rejected, Ticker::all().count() - 1);
        assert!(!report.is_failure());

        let snapshot = harness.feed.snapshot();
        assert_eq!(
            snapshot.len(),
            Ticker::of(Coin::Eth).assets().count(),
            "one quote prices ether everywhere"
        );
        assert!(snapshot.get(BTC).is_none(), "bitcoin wore ether's price");
        assert_eq!(
            snapshot.get(ETH).map(|record| record.price.to_string()),
            Some("4218070000000000".into())
        );
    }

    #[tokio::test]
    async fn a_repeated_price_refreshes_the_record_and_a_moved_one_changes_it() {
        let dial = Dial::new("1.0");
        let mut harness = harness(ScriptedFetch::new(dial.script()));
        let mut watcher = harness.feed.subscribe();

        harness.poller.poll_once().await;
        assert!(watcher.has_changed().expect("the feed is alive"));
        watcher.borrow_and_update();

        let again = harness.poller.poll_once().await;
        assert_eq!(again.moved, 0);
        assert_eq!(again.refreshed, 0, "the same quote at the same second is not news");
        assert!(!watcher.has_changed().expect("the feed is alive"));

        harness.clock.advance(Duration::from_secs(60));
        let later = harness.poller.poll_once().await;
        assert_eq!(later.moved, 0);
        assert_eq!(later.refreshed, PRICED_ASSETS + RATED_CURRENCIES);
        assert!(watcher.has_changed().expect("the feed is alive"), "the age of a price is news");
        let refreshed =
            watcher.borrow_and_update().snapshot().get(BTC).map(|record| record.as_of_unix_secs);
        assert_eq!(refreshed, Some(harness.started_unix_secs + 60));

        dial.set("2.0");
        harness.clock.advance(Duration::from_secs(60));
        let moved = harness.poller.poll_once().await;
        assert_eq!(moved.moved, PRICED_ASSETS);
        assert_eq!(moved.refreshed, RATED_CURRENCIES, "the rates held still");
        assert_eq!(
            harness.feed.snapshot().get(BTC).map(|record| record.price.to_string()),
            Some("2000000000000".into())
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_too_old_to_show_is_dropped() {
        let mut harness = answering_everything();
        harness.poller.poll_once().await;
        assert_eq!(harness.feed.snapshot().len(), PRICED_ASSETS);

        harness.fetch.mute();
        harness.clock.advance(Duration::from_hours(25));
        let report = harness.poller.poll_once().await;
        harness.poller.expire_during(Duration::from_secs(30)).await;

        assert!(report.is_failure());
        assert!(harness.feed.snapshot().is_empty(), "a day-old price is worse than none");
        assert!(harness.feed.subscribe().borrow().rates().is_empty(), "a day-old rate was kept");
    }

    #[tokio::test]
    async fn a_pass_that_answered_nothing_leaves_what_is_known_alone() {
        let mut harness = answering_everything();
        harness.poller.poll_once().await;
        let held = harness.feed.snapshot();

        harness.fetch.mute();
        harness.clock.advance(Duration::from_secs(60));
        let report = harness.poller.poll_once().await;

        assert_eq!(report.outcome, PassOutcome::Failed);
        assert_eq!(report.quoted, 0);
        assert!(report.is_failure());
        assert_eq!(harness.feed.snapshot(), held, "a failed pass disturbed what was known");
    }

    #[tokio::test(start_paused = true)]
    async fn the_switch_suspends_the_task_without_ending_it() {
        let harness = answering_everything();
        let (switch, enabled) = watch::channel(false);
        let fetch = Arc::clone(&harness.fetch);
        let mut watcher = harness.feed.subscribe();
        let task = tokio::spawn(harness.poller.run(enabled));

        yield_now().await;
        assert_eq!(fetch.count(), 0, "a suspended feed sent a request");

        switch.send_replace(true);
        watcher.changed().await.expect("the feed publishes its first pass");
        assert!(fetch.count() > 0);

        drop(switch);
        task.await.expect("the task ends when the switch is dropped");
    }

    #[tokio::test]
    async fn a_pass_that_cannot_read_the_clock_fails_without_a_request() {
        let fetch = ScriptedFetch::new(everything_at("100.0"));
        let (feed, mut poller) = PriceFeed::new(
            FiatCurrency::Usd,
            Arc::<ScriptedFetch>::clone(&fetch),
            Arc::new(FailingClock),
        );

        let report = poller.poll_once().await;
        assert_eq!(report.outcome, PassOutcome::Failed);
        assert!(report.is_failure(), "the schedule did not back off");
        assert_eq!(fetch.count(), 0);
        assert!(feed.snapshot().is_empty());
    }

    #[tokio::test]
    async fn a_body_that_prices_nothing_asked_for_leaves_the_snapshot_alone() {
        let mut harness = harness(ScriptedFetch::new(|_| Reply::Body(kraken_body(&[]))));

        let report = harness.poller.poll_once().await;
        assert_eq!(report.outcome, PassOutcome::Answered);
        assert_eq!(report.quoted, 0);
        assert_eq!(report.rejected, Ticker::all().count());
        assert!(report.is_failure(), "a request spent for nothing usable is an outage");
        assert!(harness.feed.snapshot().is_empty());
    }

    #[tokio::test]
    async fn the_newest_quote_wins_after_the_wall_clock_steps_back() {
        let dial = Dial::new("1.0");
        let mut harness = harness(ScriptedFetch::new(dial.script()));
        harness.poller.poll_once().await;

        let corrected_millis = FakeClock::DEFAULT_UNIX_MILLIS - 3_600_000;
        harness.clock.set_unix_millis(corrected_millis);
        dial.set("2.0");
        let report = harness.poller.poll_once().await;
        assert_eq!(report.quoted, Ticker::all().count());

        let btc = harness.feed.snapshot().get(BTC).expect("bitcoin is priced");
        assert_eq!(btc.price.to_string(), "2000000000000", "the newest quote was dropped");
        assert_eq!(btc.as_of_unix_secs, harness.clock.now_secs().expect("a sane fake clock"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_feed_resting_on_a_long_retry_after_still_drops_what_grew_too_old() {
        let is_limiting = Arc::new(AtomicBool::new(false));
        let script = everything_at("100.0");
        let harness = harness(ScriptedFetch::new({
            let is_limiting = Arc::clone(&is_limiting);
            move |request| {
                if is_limiting.load(Ordering::SeqCst) {
                    Reply::RateLimited(Duration::from_hours(48))
                } else {
                    script(request)
                }
            }
        }));
        let (switch, enabled) = watch::channel(true);
        let fetch = Arc::clone(&harness.fetch);
        let clock = Arc::clone(&harness.clock);
        let feed = harness.feed.clone();
        let mut watcher = feed.subscribe();
        let task = tokio::spawn(harness.poller.run(enabled));

        watcher.changed().await.expect("the feed publishes its first pass");
        is_limiting.store(true, Ordering::SeqCst);
        // The longest jittered cadence is 75 seconds.
        advance(Duration::from_secs(76)).await;
        settle().await;
        assert_eq!(fetch.count(), 2, "the second pass was not sent");

        let resting_for = DISCARD_AFTER + Duration::from_hours(1);
        clock.advance(resting_for);
        advance(resting_for).await;
        settle().await;
        assert_eq!(fetch.count(), 2, "the provider's wait was not honored");
        assert!(feed.snapshot().is_empty(), "a resting feed served a price older than a day");
        assert!(feed.subscribe().borrow().rates().is_empty(), "a day-old rate was kept");

        drop(switch);
        task.await.expect("the task ends when the switch is dropped");
    }

    #[tokio::test(start_paused = true)]
    async fn bug_a_price_too_old_to_show_is_dropped_soon_after_the_machine_wakes() {
        let mut harness = answering_everything();
        harness.poller.poll_once().await;
        let waiting = harness.poller.expire_during(Duration::from_mins(15));
        tokio::pin!(waiting);
        timeout(Duration::from_secs(1), &mut waiting).await.unwrap_err();
        assert_eq!(harness.feed.snapshot().len(), PRICED_ASSETS);

        let suspended_millis = duration_millis(Duration::from_hours(25));
        harness.clock.set_unix_millis(FakeClock::DEFAULT_UNIX_MILLIS + suspended_millis);
        timeout(Duration::from_mins(2), &mut waiting).await.unwrap_err();
        assert!(harness.feed.snapshot().is_empty(), "a day-old price is shown after waking");
    }

    #[tokio::test(start_paused = true)]
    async fn a_switched_off_feed_serves_no_price_until_it_is_switched_on_again() {
        let harness = answering_everything();
        let (switch, enabled) = watch::channel(true);
        let fetch = Arc::clone(&harness.fetch);
        let clock = Arc::clone(&harness.clock);
        let feed = harness.feed.clone();
        let mut watcher = feed.subscribe();
        let task = tokio::spawn(harness.poller.run(enabled));

        watcher.changed().await.expect("the feed publishes its first pass");
        assert!(feed.snapshot().get(BTC).is_some(), "bitcoin is priced");

        switch.send_replace(false);
        watcher.changed().await.expect("switching off is published");
        assert!(feed.snapshot().is_empty(), "a switched-off feed served a price");
        let sent = fetch.count();

        let switched_off_for = Duration::from_hours(1);
        clock.advance(switched_off_for);
        advance(switched_off_for).await;
        settle().await;
        assert_eq!(fetch.count(), sent, "a switched-off feed sent a request");

        feed.set_currency(FiatCurrency::Eur);
        assert!(feed.snapshot().is_empty(), "a currency change brought a price back");
        let book = feed.subscribe().borrow().clone();
        assert!(book.usd_prices().is_empty(), "a switched-off feed kept a price");
        assert!(book.rates().is_empty(), "a switched-off feed kept a rate");

        switch.send_replace(true);
        watcher.wait_for(|book| !book.snapshot().is_empty()).await.expect("the feed is alive");
        assert_eq!(fetch.count(), sent + 1, "switching on polls at once");

        drop(switch);
        task.await.expect("the task ends when the switch is dropped");
    }

    #[tokio::test(start_paused = true)]
    async fn bug_switching_off_during_a_request_withdraws_the_prices_at_once() {
        let is_stalling = Arc::new(AtomicBool::new(false));
        let script = everything_at("100.0");
        let harness = harness(ScriptedFetch::new({
            let is_stalling = Arc::clone(&is_stalling);
            move |request| {
                if is_stalling.load(Ordering::SeqCst) { Reply::Stalled } else { script(request) }
            }
        }));
        let (switch, enabled) = watch::channel(true);
        let fetch = Arc::clone(&harness.fetch);
        let feed = harness.feed.clone();
        let mut watcher = feed.subscribe();
        tokio::spawn(harness.poller.run(enabled));

        watcher.changed().await.expect("the feed publishes its first pass");
        is_stalling.store(true, Ordering::SeqCst);
        // The longest jittered cadence is 75 seconds.
        advance(Duration::from_secs(76)).await;
        settle().await;
        assert_eq!(fetch.count(), 2, "the second request is waiting for its answer");

        switch.send_replace(false);
        settle().await;
        assert!(feed.snapshot().is_empty(), "a switched-off feed served a price");
    }

    /// Kraken lists the euro, pound, and Australian dollar in dollars, so a dollar buys
    /// half of each and two of every other currency.
    const PAIR_PRICE: &str = "2.0";

    fn kraken_body(quotes: &[(Ticker, &str)]) -> String {
        kraken_answer(quotes, &[])
    }

    fn kraken_answer(quotes: &[(Ticker, &str)], rates: &[(FiatCurrency, &str)]) -> String {
        let coins = quotes.iter().map(|&(ticker, price)| (kraken_key(ticker), price));
        let pairs = rates
            .iter()
            .filter_map(|&(currency, price)| kraken_rate_key(currency).map(|key| (key, price)));
        let entries: Vec<String> = coins
            .chain(pairs)
            .map(|(key, price)| {
                format!(r#""{key}":{{"c":["{price}"],"b":["{price}"],"a":["{price}"]}}"#)
            })
            .collect();
        format!("{{\"error\":[],\"result\":{{{}}}}}", entries.join(","))
    }

    #[derive(Debug, Clone)]
    enum Reply {
        Body(String),
        RateLimited(Duration),
        Unreachable,
        Stalled,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Call {
        tickers: Vec<Ticker>,
    }

    struct ScriptedFetch {
        reply: Box<dyn Fn(&QuoteRequest) -> Reply + Send + Sync>,
        calls: Mutex<Vec<Call>>,
        is_muted: AtomicBool,
    }

    impl fmt::Debug for ScriptedFetch {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("ScriptedFetch")
                .field("calls", &self.calls.lock().len())
                .finish_non_exhaustive()
        }
    }

    impl ScriptedFetch {
        fn new(reply: impl Fn(&QuoteRequest) -> Reply + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Self {
                reply: Box::new(reply),
                calls: Mutex::new(Vec::new()),
                is_muted: AtomicBool::new(false),
            })
        }

        fn mute(&self) {
            self.is_muted.store(true, Ordering::SeqCst);
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().clone()
        }

        fn count(&self) -> usize {
            self.calls.lock().len()
        }
    }

    #[async_trait]
    impl Fetch for ScriptedFetch {
        async fn fetch_candles(&self, _request: &CandleRequest) -> Result<String, PriceError> {
            Err(PriceError::Refused)
        }

        async fn fetch_quotes(&self, request: &QuoteRequest) -> Result<String, PriceError> {
            self.calls.lock().push(Call { tickers: request.tickers().to_vec() });
            let reply = if self.is_muted.load(Ordering::SeqCst) {
                Reply::Unreachable
            } else {
                (self.reply)(request)
            };
            match reply {
                Reply::Body(body) => Ok(body),
                Reply::RateLimited(wait) => Err(rate_limited(wait)),
                Reply::Unreachable => Err(PriceError::Net(NetError::endpoint(
                    &endpoint(),
                    FailureKind::Connect,
                    io::Error::other("refused by the test"),
                ))),
                Reply::Stalled => pending().await,
            }
        }

        async fn fetch_tokens(&self, _request: &TokenQuoteRequest) -> Result<String, PriceError> {
            Err(PriceError::Refused)
        }
    }

    #[derive(Debug, Clone)]
    struct Dial(Arc<Mutex<String>>);

    impl Dial {
        fn new(price: &str) -> Self {
            Self(Arc::new(Mutex::new(price.to_owned())))
        }

        fn set(&self, price: &str) {
            price.clone_into(&mut self.0.lock());
        }

        fn script(&self) -> impl Fn(&QuoteRequest) -> Reply + Send + Sync + use<> {
            let price = Arc::clone(&self.0);
            move |request| {
                let amount = price.lock().clone();
                answer(request, &amount)
            }
        }
    }

    fn answer(request: &QuoteRequest, amount: &str) -> Reply {
        let quotes: Vec<(Ticker, &str)> =
            request.tickers().iter().map(|&ticker| (ticker, amount)).collect();
        let rates: Vec<(FiatCurrency, &str)> =
            rated_currencies().into_iter().map(|currency| (currency, PAIR_PRICE)).collect();
        Reply::Body(kraken_answer(&quotes, &rates))
    }

    fn everything_at(amount: &'static str) -> impl Fn(&QuoteRequest) -> Reply + Send + Sync {
        move |request| answer(request, amount)
    }

    #[derive(Debug)]
    struct Harness {
        feed: PriceFeed,
        poller: PricePoller,
        fetch: Arc<ScriptedFetch>,
        clock: Arc<FakeClock>,
        started_unix_secs: i64,
    }

    fn harness(fetch: Arc<ScriptedFetch>) -> Harness {
        let clock = Arc::new(FakeClock::default());
        let started_unix_secs = clock.now_secs().expect("a sane fake clock");
        let (feed, poller) = PriceFeed::new(
            FiatCurrency::Usd,
            Arc::<ScriptedFetch>::clone(&fetch),
            Arc::<FakeClock>::clone(&clock),
        );
        Harness { feed, poller, fetch, clock, started_unix_secs }
    }
}
