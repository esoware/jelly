use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{AssetId, Clock, FiatCurrency};
use serde::Serialize;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::candle::{Candle, CandleInterval, CandleRequest, Market};
use crate::config::PriceFeedConfig;
use crate::error::PriceError;
use crate::fetch::Fetch;
use crate::kraken::{self, RatePair};
use crate::price::Price;
use crate::schedule::Schedule;
use crate::switch::{wait_until_disabled, wait_until_enabled};
use crate::ticker::Ticker;

const TARGET: &str = "jelly::prices::history";

const DAY_SECS: i64 = CandleInterval::Day.secs();
/// Kraken's OHLC endpoint returns at most 720 candles.
const HISTORY_SECS: i64 = 720 * DAY_SECS;
/// Kraken closes a day by its own clock, so a local clock running a little fast would
/// otherwise ask for a day that hasn't closed.
const CLOSE_MARGIN: Duration = Duration::from_mins(1);
const CLOCK_CHECK_INTERVAL: Duration = Duration::from_mins(1);

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct DailyPrice {
    day_unix_secs: i64,
    price: Price,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct AssetHistory {
    assets: Vec<AssetId>,
    prices: Vec<DailyPrice>,
}

/// Units of `currency` per US dollar.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RateHistory {
    currency: FiatCurrency,
    prices: Vec<DailyPrice>,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PriceHistory {
    prices: Vec<AssetHistory>,
    rates: Vec<RateHistory>,
}

#[derive(Debug, Clone)]
pub(crate) struct PriceHistoryFeed {
    history: watch::Sender<PriceHistory>,
}

impl PriceHistoryFeed {
    pub(crate) fn new(
        config: &PriceFeedConfig,
        fetch: Arc<dyn Fetch>,
        clock: Arc<dyn Clock>,
    ) -> (Self, PriceHistoryLoader) {
        let feed = Self { history: watch::Sender::new(PriceHistory::default()) };
        let schedule = Schedule::seeded(clock.as_ref());
        let loader = PriceHistoryLoader {
            feed: feed.clone(),
            requests: daily_requests(&config.tickers),
            fetch,
            clock,
            schedule,
        };
        (feed, loader)
    }

    pub(crate) fn snapshot(&self) -> PriceHistory {
        self.history.borrow().clone()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<PriceHistory> {
        self.history.subscribe()
    }
}

#[derive(Debug)]
pub(crate) struct PriceHistoryLoader {
    feed: PriceHistoryFeed,
    requests: Vec<CandleRequest>,
    fetch: Arc<dyn Fetch>,
    clock: Arc<dyn Clock>,
    schedule: Schedule,
}

impl PriceHistoryLoader {
    pub(crate) async fn run(self, mut enabled: watch::Receiver<bool>) {
        loop {
            if !wait_until_enabled(&mut enabled).await {
                return;
            }
            let is_running = tokio::select! {
                never = self.load_daily() => never,
                is_running = wait_until_disabled(&mut enabled) => is_running,
            };
            if !is_running {
                return;
            }
            self.feed.history.send_if_modified(|history| {
                let is_held = !history.prices.is_empty() || !history.rates.is_empty();
                *history = PriceHistory::default();
                is_held
            });
        }
    }

    /// A load keeps only finished days, so every series is loaded again after each UTC
    /// midnight, including one that passed while a load was still retrying.
    async fn load_daily(&self) -> ! {
        loop {
            let another_day = self.wait_for_another_day();
            tokio::pin!(another_day);
            tokio::select! {
                () = &mut another_day => continue,
                () = self.load_all() => {}
            }
            another_day.await;
        }
    }

    /// Reads the clock again and again, since a timer stands still while a Linux or macOS
    /// machine is suspended.
    async fn wait_for_another_day(&self) {
        let mut first_day = None;
        loop {
            if let Ok(now_unix_secs) = self.clock.now_secs() {
                let day = now_unix_secs / DAY_SECS;
                if day != *first_day.get_or_insert(day) {
                    break;
                }
            }
            sleep(CLOCK_CHECK_INTERVAL).await;
        }
        sleep(CLOSE_MARGIN).await;
    }

    async fn load_all(&self) {
        let mut missing = self.requests.clone();
        let mut schedule = self.schedule.clone();
        loop {
            let retry_after = self.load(&mut missing).await;
            if missing.is_empty() {
                return;
            }
            sleep(schedule.backoff(retry_after)).await;
        }
    }

    async fn load(&self, missing: &mut Vec<CandleRequest>) -> Option<Duration> {
        let mut in_flight = JoinSet::new();
        for request in &*missing {
            let request = request.clone();
            let fetch = Arc::clone(&self.fetch);
            let clock = Arc::clone(&self.clock);
            in_flight.spawn(async move {
                let body = fetch.fetch_candles(&request).await?;
                let now_unix_secs = clock.now_secs()?;
                let mut candles = request.decode(&body, now_unix_secs)?;
                let last_closed_unix_secs = kraken::last_closed_unix_secs(&body)?;
                candles.retain(|candle| candle.open_unix_secs <= last_closed_unix_secs);
                Ok::<_, PriceError>(LoadedSeries {
                    market: request.market(),
                    prices: daily_closes(&candles, now_unix_secs),
                    has_every_day: last_closed_unix_secs / DAY_SECS >= now_unix_secs / DAY_SECS - 1,
                })
            });
        }

        let mut loaded = Vec::new();
        let mut retry_after = None;
        while let Some(answered) = in_flight.join_next().await {
            match answered {
                Ok(Ok(series)) => loaded.push(series),
                Ok(Err(error)) => {
                    tracing::warn!(target: TARGET, %error, "a price history request failed");
                    let asked = self
                        .clock
                        .now_secs()
                        .ok()
                        .and_then(|now_unix_secs| error.retry_after(now_unix_secs));
                    retry_after = retry_after.max(asked);
                }
                Err(error) => {
                    tracing::warn!(target: TARGET, %error, "a price history task didn't finish");
                }
            }
        }
        missing.retain(|request| {
            !loaded.iter().any(|series| series.has_every_day && series.market == request.market())
        });
        if !loaded.is_empty() {
            self.feed.history.send_modify(|history| {
                for LoadedSeries { market, prices, .. } in loaded {
                    match market {
                        Market::Asset(ticker) => {
                            let assets: Vec<AssetId> = ticker.assets().collect();
                            history.prices.retain(|series| series.assets != assets);
                            history.prices.push(AssetHistory { assets, prices });
                        }
                        Market::Rate(currency) => {
                            history.rates.retain(|series| series.currency != currency);
                            history.rates.push(RateHistory { currency, prices });
                        }
                    }
                }
            });
        }
        retry_after
    }
}

#[derive(Debug)]
struct LoadedSeries {
    market: Market,
    prices: Vec<DailyPrice>,
    /// False while the local clock is past a day that Kraken hasn't closed.
    has_every_day: bool,
}

fn daily_requests(tickers: &BTreeSet<Ticker>) -> Vec<CandleRequest> {
    if tickers.is_empty() {
        return Vec::new();
    }
    let assets = tickers.iter().map(|&ticker| CandleRequest::asset(ticker, CandleInterval::Day));
    let rates = RatePair::all().map(|rate| CandleRequest::rate(rate, CandleInterval::Day));
    assets.chain(rates).collect()
}

fn daily_closes(candles: &[Candle], now_unix_secs: i64) -> Vec<DailyPrice> {
    let today_unix_secs = now_unix_secs / DAY_SECS * DAY_SECS;
    let oldest_unix_secs = today_unix_secs - HISTORY_SECS;
    candles
        .iter()
        .filter(|candle| (oldest_unix_secs..today_unix_secs).contains(&candle.open_unix_secs))
        .map(|candle| DailyPrice { day_unix_secs: candle.open_unix_secs, price: candle.close })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use jelly_core::{ChainId, Coin, TokenId, duration_millis, test_util::FakeClock};
    use tokio::sync::Barrier;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use super::*;
    use crate::fetch::RestingFetch;
    use crate::fixtures::{kraken_market_key, ohlc_body, rate_limited};
    use crate::llama::TokenQuoteRequest;
    use crate::quote::QuoteRequest;

    /// The fake clock's start, a UTC midnight.
    const TODAY_UNIX_SECS: i64 = 1_767_225_600;
    const YESTERDAY_UNIX_SECS: i64 = TODAY_UNIX_SECS - DAY_SECS;

    fn body(pair: &str, days: &[(i64, &str)]) -> String {
        let rows: Vec<_> =
            days.iter().map(|&(day_unix_secs, close)| (day_unix_secs, [close; 4])).collect();
        ohlc_body(pair, &rows)
    }

    fn closes(request: &CandleRequest, body: &str, now_unix_secs: i64) -> Vec<DailyPrice> {
        daily_closes(&request.decode(body, now_unix_secs).unwrap(), now_unix_secs)
    }

    fn bitcoin_request() -> CandleRequest {
        daily_requests(&BTreeSet::from([Ticker::of(Coin::Btc)]))
            .into_iter()
            .next()
            .expect("the asset is planned first")
    }

    #[test]
    fn one_daily_request_per_ticker_and_rate_never_per_chain() {
        let requests = daily_requests(&Ticker::all().collect());
        assert_eq!(requests.len(), Ticker::all().count() + FiatCurrency::COUNT - 1);
        let urls: BTreeSet<_> = requests.iter().map(CandleRequest::url).collect();
        assert_eq!(urls.len(), requests.len());
        for url in urls {
            assert!(url.starts_with("https://api.kraken.com/0/public/OHLC?pair="));
            assert!(url.ends_with("&interval=1440"));
            assert!(!url.contains(','));
        }
        assert_eq!(
            daily_requests(&BTreeSet::from([Ticker::of(Coin::Btc)])).len(),
            FiatCurrency::COUNT
        );
        assert!(daily_requests(&BTreeSet::new()).is_empty());
    }

    #[test]
    fn todays_unfinished_candle_and_days_out_of_the_window_are_excluded() {
        let request = bitcoin_request();
        let oldest_unix_secs = TODAY_UNIX_SECS - HISTORY_SECS;
        let days = [
            (oldest_unix_secs - DAY_SECS, "1"),
            (oldest_unix_secs, "2"),
            (YESTERDAY_UNIX_SECS, "3"),
            (YESTERDAY_UNIX_SECS + 1, "4"),
            (TODAY_UNIX_SECS, "5"),
            (TODAY_UNIX_SECS + DAY_SECS, "6"),
        ];
        let prices = closes(&request, &body("XXBTZUSD", &days), TODAY_UNIX_SECS + 3600);
        assert_eq!(
            prices.iter().map(|price| price.day_unix_secs).collect::<Vec<_>>(),
            vec![oldest_unix_secs, YESTERDAY_UNIX_SECS]
        );
        assert_eq!(prices[1].price.to_string(), "3000000000000");
    }

    #[test]
    fn a_721_candle_response_keeps_all_720_completed_days() {
        let request = bitcoin_request();
        let days: Vec<_> =
            (0..=720).rev().map(|days_ago| (TODAY_UNIX_SECS - days_ago * DAY_SECS, "1")).collect();
        let prices = closes(&request, &body("XXBTZUSD", &days), TODAY_UNIX_SECS);
        assert_eq!(prices.len(), 720);
        assert_eq!(prices.first().unwrap().day_unix_secs, TODAY_UNIX_SECS - HISTORY_SECS);
        assert_eq!(prices.last().unwrap().day_unix_secs, YESTERDAY_UNIX_SECS);
    }

    #[test]
    fn historical_exchange_rates_use_the_same_days_close_and_correct_direction() {
        let requests = daily_requests(&BTreeSet::from([Ticker::of(Coin::Btc)]));
        for (currency, pair, expected) in [
            (FiatCurrency::Eur, "ZEURZUSD", "500000000000"),
            (FiatCurrency::Jpy, "ZUSDZJPY", "2000000000000"),
        ] {
            let request = requests
                .iter()
                .find(|request| request.market() == Market::Rate(currency))
                .expect("every currency but the dollar has a rate");
            let prices =
                closes(request, &body(pair, &[(YESTERDAY_UNIX_SECS, "2")]), TODAY_UNIX_SECS);
            assert_eq!(prices.len(), 1);
            assert_eq!(prices[0].day_unix_secs, YESTERDAY_UNIX_SECS);
            assert_eq!(prices[0].price.to_string(), expected);
        }
    }

    fn market_count() -> usize {
        Ticker::all().count() + FiatCurrency::COUNT - 1
    }

    #[derive(Debug, Default)]
    struct HistoryFetch {
        call_count: AtomicUsize,
        barrier: Option<Barrier>,
        btc_refusals: AtomicUsize,
        retry_after: Option<Duration>,
        last_committed_unix_secs: Option<i64>,
    }

    #[async_trait]
    impl Fetch for HistoryFetch {
        async fn fetch_quotes(&self, _request: &QuoteRequest) -> Result<String, PriceError> {
            Err(PriceError::Refused)
        }

        async fn fetch_candles(&self, request: &CandleRequest) -> Result<String, PriceError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if let Some(barrier) = &self.barrier {
                barrier.wait().await;
            }
            if let Some(wait) = self.retry_after {
                return Err(rate_limited(wait));
            }
            if request.market() == Market::Asset(Ticker::of(Coin::Btc))
                && self
                    .btc_refusals
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1))
                    .is_ok()
            {
                return Err(PriceError::Refused);
            }
            let pair = kraken_market_key(request.market());
            let answer = body(pair, &[(YESTERDAY_UNIX_SECS, "2"), (TODAY_UNIX_SECS, "3")]);
            let Some(last_unix_secs) = self.last_committed_unix_secs else { return Ok(answer) };
            let mut answer: serde_json::Value = serde_json::from_str(&answer)?;
            answer["result"]["last"] = last_unix_secs.into();
            Ok(answer.to_string())
        }

        async fn fetch_tokens(&self, _request: &TokenQuoteRequest) -> Result<String, PriceError> {
            Err(PriceError::Refused)
        }
    }

    fn loader_on(fetch: &Arc<HistoryFetch>) -> (PriceHistoryFeed, PriceHistoryLoader) {
        loader_at(fetch, &Arc::new(FakeClock::default()))
    }

    fn loader_at(
        fetch: &Arc<HistoryFetch>,
        clock: &Arc<FakeClock>,
    ) -> (PriceHistoryFeed, PriceHistoryLoader) {
        PriceHistoryFeed::new(
            &PriceFeedConfig::default(),
            Arc::<HistoryFetch>::clone(fetch),
            Arc::<FakeClock>::clone(clock),
        )
    }

    fn is_complete(history: &PriceHistory) -> bool {
        history.prices.len() == Ticker::all().count()
            && history.rates.len() == FiatCurrency::COUNT - 1
    }

    #[tokio::test(start_paused = true)]
    async fn a_load_requests_every_market_in_parallel_and_publishes_once() {
        let count = market_count();
        let fetch = Arc::new(HistoryFetch {
            barrier: Some(Barrier::new(count)),
            ..HistoryFetch::default()
        });
        let (feed, loader) = loader_on(&fetch);
        let mut changes = feed.subscribe();
        timeout(Duration::from_secs(2), loader.load_all()).await.unwrap();
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), count);
        assert!(changes.has_changed().unwrap());
        let history = changes.borrow_and_update().clone();
        assert_eq!(history.prices.len(), Ticker::all().count());
        assert_eq!(history.rates.len(), FiatCurrency::COUNT - 1);
        assert!(!changes.has_changed().unwrap());
        let stablecoin = history
            .prices
            .iter()
            .find(|series| series.assets.contains(&AssetId::Token(TokenId::UsdtErc20.into())))
            .unwrap();
        assert_eq!(stablecoin.assets, Ticker::of(Coin::Usdt).assets().collect::<Vec<_>>());
        assert_eq!(stablecoin.prices.len(), 1);
        let encoded = serde_json::to_value(&stablecoin.prices[0]).unwrap();
        assert_eq!(encoded["price"], "2000000000000");
        assert_eq!(encoded["dayUnixSecs"], YESTERDAY_UNIX_SECS);
    }

    #[tokio::test]
    async fn one_market_failure_does_not_discard_successful_markets() {
        let fetch =
            Arc::new(HistoryFetch { btc_refusals: AtomicUsize::new(1), ..HistoryFetch::default() });
        let (feed, loader) = loader_on(&fetch);
        let mut missing = loader.requests.clone();
        loader.load(&mut missing).await;
        let history = feed.snapshot();
        assert_eq!(history.prices.len(), Ticker::all().count() - 1);
        assert_eq!(history.rates.len(), FiatCurrency::COUNT - 1);
        assert!(
            !history
                .prices
                .iter()
                .any(|series| series.assets.contains(&AssetId::Native(ChainId::Bitcoin)))
        );
        let still_missing: Vec<Market> = missing.iter().map(CandleRequest::market).collect();
        assert_eq!(still_missing, [Market::Asset(Ticker::of(Coin::Btc))]);
    }

    #[tokio::test]
    async fn no_configured_tickers_means_no_history_requests_including_rates() {
        let config = PriceFeedConfig { tickers: BTreeSet::new() };
        let fetch = Arc::new(HistoryFetch::default());
        let (feed, loader) = PriceHistoryFeed::new(
            &config,
            Arc::<HistoryFetch>::clone(&fetch),
            Arc::new(FakeClock::default()),
        );
        loader.load_all().await;
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), 0);
        assert_eq!(feed.snapshot(), PriceHistory::default());
    }

    #[tokio::test(start_paused = true)]
    async fn history_waits_until_switched_on_and_loads_once_a_day() {
        let fetch = Arc::new(HistoryFetch::default());
        let (feed, loader) = loader_on(&fetch);
        let mut changes = feed.subscribe();
        let (switch, enabled) = watch::channel(false);
        let task = tokio::spawn(loader.run(enabled));
        yield_now().await;
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), 0);
        switch.send_replace(true);
        timeout(Duration::from_secs(2), changes.wait_for(is_complete)).await.unwrap().unwrap();

        sleep(Duration::from_mins(20)).await;
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), market_count());
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_series_that_failed_is_asked_for_again_until_it_loads() {
        let fetch =
            Arc::new(HistoryFetch { btc_refusals: AtomicUsize::new(2), ..HistoryFetch::default() });
        let (feed, loader) = loader_on(&fetch);
        let mut changes = feed.subscribe();
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));

        let waited = Duration::from_mins(15);
        timeout(waited, changes.wait_for(is_complete)).await.unwrap().unwrap();
        assert_eq!(
            fetch.call_count.load(Ordering::SeqCst),
            market_count() + 2,
            "only the series that failed was asked for again"
        );
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_series_that_keeps_failing_is_asked_for_less_often_up_to_a_ceiling() {
        let fetch = Arc::new(HistoryFetch {
            btc_refusals: AtomicUsize::new(usize::MAX),
            ..HistoryFetch::default()
        });
        let (_feed, mut loader) = loader_on(&fetch);
        loader.schedule = Schedule::new(7);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));

        let mut asked_by_minute = Vec::new();
        for _ in 0..360 {
            sleep(Duration::from_mins(1)).await;
            let asked = fetch.call_count.load(Ordering::SeqCst) - (market_count() - 1);
            asked_by_minute.push(asked);
        }
        assert!(asked_by_minute[0] >= 2, "the first retry comes within a minute");
        let quiet_minutes: Vec<usize> =
            asked_by_minute.chunk_by(|left, right| left == right).map(<[usize]>::len).collect();
        assert!(quiet_minutes.iter().all(|&minutes| minutes <= 15), "{quiet_minutes:?}");
        assert!(quiet_minutes.iter().any(|&minutes| minutes >= 10), "{quiet_minutes:?}");
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_day_a_utc_midnight_ends_is_loaded_after_it() {
        let fetch = Arc::new(HistoryFetch::default());
        let clock = Arc::new(FakeClock::default());
        let (feed, loader) = PriceHistoryFeed::new(
            &PriceFeedConfig::default(),
            Arc::<HistoryFetch>::clone(&fetch),
            Arc::<FakeClock>::clone(&clock),
        );
        let mut changes = feed.subscribe();
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));
        timeout(Duration::from_secs(2), changes.wait_for(is_complete)).await.unwrap().unwrap();
        let has_today = |history: &PriceHistory| {
            let assets = history.prices.iter().map(|series| &series.prices);
            let mut series = assets.chain(history.rates.iter().map(|series| &series.prices));
            is_complete(history)
                && series
                    .all(|prices| prices.iter().any(|day| day.day_unix_secs == TODAY_UNIX_SECS))
        };
        assert!(!has_today(&feed.snapshot()), "the day has not ended yet");

        sleep(Duration::from_hours(23)).await;
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), market_count());
        clock.advance(Duration::from_hours(24));
        timeout(Duration::from_hours(2), changes.wait_for(has_today)).await.unwrap().unwrap();
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), market_count() * 2);
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    fn has_day(history: &PriceHistory, asset: AssetId, day_unix_secs: i64) -> bool {
        history
            .prices
            .iter()
            .filter(|series| series.assets.contains(&asset))
            .any(|series| series.prices.iter().any(|day| day.day_unix_secs == day_unix_secs))
    }

    #[tokio::test(start_paused = true)]
    async fn bug_a_series_that_never_loads_does_not_keep_the_others_from_the_next_day() {
        let ether = AssetId::Native(ChainId::Ethereum);
        let fetch = Arc::new(HistoryFetch {
            btc_refusals: AtomicUsize::new(usize::MAX),
            ..HistoryFetch::default()
        });
        let clock = Arc::new(FakeClock::default());
        let (feed, loader) = loader_at(&fetch, &clock);
        let mut changes = feed.subscribe();
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));

        sleep(Duration::from_hours(23)).await;
        assert!(has_day(&feed.snapshot(), ether, YESTERDAY_UNIX_SECS), "ether loaded at once");
        clock.advance(Duration::from_hours(25));
        let reloaded = timeout(
            Duration::from_hours(2),
            changes.wait_for(|history| has_day(history, ether, TODAY_UNIX_SECS)),
        )
        .await;
        assert!(reloaded.is_ok(), "ether's finished day waits on bitcoin, which keeps failing");
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn bug_a_day_that_ends_while_the_machine_sleeps_is_loaded_soon_after_it_wakes() {
        let bitcoin = AssetId::Native(ChainId::Bitcoin);
        let fetch = Arc::new(HistoryFetch::default());
        let clock = Arc::new(FakeClock::default());
        let (feed, loader) = loader_at(&fetch, &clock);
        let mut changes = feed.subscribe();
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));
        timeout(Duration::from_secs(2), changes.wait_for(is_complete)).await.unwrap().unwrap();

        // `Instant`, which tokio's timers run on, stands still during a suspend on Linux and macOS.
        let suspended_millis = duration_millis(Duration::from_hours(25));
        clock.set_unix_millis(FakeClock::DEFAULT_UNIX_MILLIS + suspended_millis);
        let reloaded = timeout(
            Duration::from_hours(2),
            changes.wait_for(|history| has_day(history, bitcoin, TODAY_UNIX_SECS)),
        )
        .await;
        assert!(reloaded.is_ok(), "the finished day is still missing two hours after waking");
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn bug_a_day_kraken_has_not_closed_has_no_closing_price_on_a_fast_clock() {
        let bitcoin = AssetId::Native(ChainId::Bitcoin);
        // Kraken's `last` is the start of the last committed candle, the one before the open one.
        let fetch = Arc::new(HistoryFetch {
            last_committed_unix_secs: Some(YESTERDAY_UNIX_SECS),
            ..HistoryFetch::default()
        });
        let clock = Arc::new(FakeClock::default());
        clock.advance(Duration::from_hours(25));
        let (feed, loader) = loader_at(&fetch, &clock);
        loader.load(&mut loader.requests.clone()).await;
        let history = feed.snapshot();
        assert!(has_day(&history, bitcoin, YESTERDAY_UNIX_SECS), "the committed day is kept");
        assert!(
            !has_day(&history, bitcoin, TODAY_UNIX_SECS),
            "a price from the middle of the day was published as its close"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn switching_off_withdraws_the_history_and_switching_on_loads_it_again() {
        let fetch = Arc::new(HistoryFetch::default());
        let (feed, loader) = loader_on(&fetch);
        let mut changes = feed.subscribe();
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));
        timeout(Duration::from_secs(2), changes.wait_for(is_complete)).await.unwrap().unwrap();

        switch.send_replace(false);
        let is_withdrawn = |history: &PriceHistory| *history == PriceHistory::default();
        timeout(Duration::from_secs(2), changes.wait_for(is_withdrawn)).await.unwrap().unwrap();
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), market_count());

        switch.send_replace(true);
        timeout(Duration::from_secs(2), changes.wait_for(is_complete)).await.unwrap().unwrap();
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), market_count() * 2);
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn switching_on_again_still_waits_as_long_as_the_provider_asked() {
        let resting_for = Duration::from_hours(1);
        let fetch =
            Arc::new(HistoryFetch { retry_after: Some(resting_for), ..HistoryFetch::default() });
        let clock = Arc::new(FakeClock::default());
        let resting =
            RestingFetch::new(Arc::<HistoryFetch>::clone(&fetch), Arc::<FakeClock>::clone(&clock));
        let (_feed, loader) = PriceHistoryFeed::new(
            &PriceFeedConfig::default(),
            Arc::new(resting),
            Arc::<FakeClock>::clone(&clock),
        );
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));
        sleep(Duration::from_mins(1)).await;
        let asked = fetch.call_count.load(Ordering::SeqCst);
        assert!(asked > 0, "the first load asked");
        for is_enabled in [false, true] {
            switch.send_replace(is_enabled);
            sleep(Duration::from_mins(1)).await;
        }
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), asked, "the wait was not honored");

        clock.advance(resting_for);
        sleep(resting_for).await;
        assert!(fetch.call_count.load(Ordering::SeqCst) > asked, "the wait expired");
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn switching_off_cancels_an_inflight_load_without_publishing_it() {
        let count = market_count();
        let fetch = Arc::new(HistoryFetch {
            barrier: Some(Barrier::new(count + 1)),
            ..HistoryFetch::default()
        });
        let (feed, loader) = loader_on(&fetch);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));
        timeout(Duration::from_secs(2), async {
            while fetch.call_count.load(Ordering::SeqCst) < count {
                yield_now().await;
            }
        })
        .await
        .unwrap();
        switch.send_replace(false);
        yield_now().await;
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert_eq!(feed.snapshot(), PriceHistory::default());
    }
}
