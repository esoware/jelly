use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{AssetId, Clock, FiatCurrency};
use serde::Serialize;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::sleep;

use crate::candle::{Candle, CandleInterval, CandleRequest, Market};
use crate::error::PriceError;
use crate::fetch::Fetch;
use crate::kraken::{self, RatePair};
use crate::price::Price;
use crate::saved::{SavedClose, SavedCloses};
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
/// A timer stands still while Linux or macOS is suspended, so the wait for another day rereads the
/// clock this often.
const CLOCK_CHECK_INTERVAL: Duration = Duration::from_mins(1);
/// More at once share a slow link so thinly that every one of them times out.
const REQUESTS_AT_ONCE: usize = 8;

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

impl PriceHistory {
    pub(crate) fn restored(saved: &SavedCloses, now_unix_secs: i64) -> Self {
        let days = finished_days(now_unix_secs);
        let mut history = Self::default();
        for request in daily_requests() {
            let closes = saved.get(request.pair_name()).into_iter().flatten();
            let prices: Vec<_> = closes
                .filter(|close| days.contains(&close.0))
                .map(|&SavedClose(day_unix_secs, price)| DailyPrice { day_unix_secs, price })
                .collect();
            if !prices.is_empty() {
                history.replace(request.market(), prices);
            }
        }
        history
    }

    pub(crate) fn saved_closes(&self) -> SavedCloses {
        let mut saved = SavedCloses::new();
        for request in daily_requests() {
            let days = self.closes(request.market());
            if !days.is_empty() {
                let closes = days.iter().map(|day| SavedClose(day.day_unix_secs, day.price));
                saved.insert(request.pair_name().to_owned(), closes.collect());
            }
        }
        saved
    }

    fn closes(&self, market: Market) -> &[DailyPrice] {
        let held = match market {
            Market::Asset(ticker) => self
                .prices
                .iter()
                .find(|held| held.assets.iter().copied().eq(ticker.assets()))
                .map(|held| held.prices.as_slice()),
            Market::Rate(currency) => self
                .rates
                .iter()
                .find(|held| held.currency == currency)
                .map(|held| held.prices.as_slice()),
        };
        held.unwrap_or_default()
    }

    /// Whether that changed anything.
    fn replace(&mut self, market: Market, prices: Vec<DailyPrice>) -> bool {
        match market {
            Market::Asset(ticker) => {
                let series = AssetHistory { assets: ticker.assets().collect(), prices };
                if self.prices.contains(&series) {
                    return false;
                }
                self.prices.retain(|held| held.assets != series.assets);
                self.prices.push(series);
            }
            Market::Rate(currency) => {
                let series = RateHistory { currency, prices };
                if self.rates.contains(&series) {
                    return false;
                }
                self.rates.retain(|held| held.currency != currency);
                self.rates.push(series);
            }
        }
        true
    }
}

#[derive(Debug)]
pub(crate) struct PriceHistoryLoader {
    history: watch::Sender<PriceHistory>,
    requests: Vec<CandleRequest>,
    fetch: Arc<dyn Fetch>,
    clock: Arc<dyn Clock>,
    network_returned: watch::Receiver<()>,
}

impl PriceHistoryLoader {
    pub(crate) fn new(
        history: PriceHistory,
        fetch: Arc<dyn Fetch>,
        clock: Arc<dyn Clock>,
        network_returned: watch::Receiver<()>,
    ) -> (watch::Receiver<PriceHistory>, Self) {
        let (history, changes) = watch::channel(history);
        (changes, Self { history, requests: daily_requests(), fetch, clock, network_returned })
    }

    pub(crate) async fn run(self, mut enabled: watch::Receiver<bool>) {
        loop {
            if !*enabled.borrow_and_update() {
                self.history.send_if_modified(|history| {
                    let is_held = !history.prices.is_empty() || !history.rates.is_empty();
                    *history = PriceHistory::default();
                    is_held
                });
                if !wait_until_enabled(&mut enabled).await {
                    return;
                }
            }
            let is_running = tokio::select! {
                never = self.load_daily() => never,
                is_running = wait_until_disabled(&mut enabled) => is_running,
            };
            if !is_running {
                return;
            }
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
        if let Ok(now_unix_secs) = self.clock.now_secs() {
            let yesterday_unix_secs = finished_days(now_unix_secs).end - DAY_SECS;
            let history = self.history.borrow();
            missing.retain(|request| {
                let mut days = history.closes(request.market()).iter();
                days.all(|day| day.day_unix_secs != yesterday_unix_secs)
            });
        }
        let mut schedule = Schedule::default();
        let mut network_returned = self.network_returned.clone();
        let mut is_stuck = false;
        loop {
            network_returned.mark_unchanged();
            let asked_count = if is_stuck { 1 } else { missing.len() };
            let mut asked: Vec<_> = missing.drain(..asked_count).collect();
            let retry_after = self.load(&mut asked).await;
            let has_progressed = asked.len() < asked_count;
            // At the end, so a series Kraken no longer lists isn't the only one asked for.
            missing.append(&mut asked);
            if missing.is_empty() {
                return;
            }
            let has_recovered = is_stuck && has_progressed;
            is_stuck = !has_progressed;
            if !has_recovered {
                tokio::select! {
                    Ok(()) = network_returned.changed() => {}
                    () = sleep(schedule.backoff(retry_after)) => {}
                }
            }
        }
    }

    async fn load(&self, missing: &mut Vec<CandleRequest>) -> Option<Duration> {
        let turns = Arc::new(Semaphore::new(REQUESTS_AT_ONCE));
        let mut in_flight = JoinSet::new();
        for &request in &*missing {
            let turns = Arc::clone(&turns);
            let fetch = Arc::clone(&self.fetch);
            let clock = Arc::clone(&self.clock);
            in_flight.spawn(async move {
                let _turn = turns.acquire().await.expect("the semaphore is never closed");
                let body = fetch.fetch_candles(&request).await?;
                let now_unix_secs = clock.now_secs()?;
                let result = kraken::result(&body)?;
                let mut candles = request.candles_in(&result, now_unix_secs)?;
                let last_closed_unix_secs = kraken::last_closed_unix_secs(&result)?;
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
        // A series without its newest day is asked for again and usually comes back unchanged.
        self.history.send_if_modified(|history| {
            let mut has_changed = false;
            for LoadedSeries { market, prices, .. } in loaded {
                has_changed |= history.replace(market, prices);
            }
            has_changed
        });
        retry_after
    }
}

#[derive(Debug)]
struct LoadedSeries {
    market: Market,
    prices: Vec<DailyPrice>,
    has_every_day: bool,
}

fn daily_requests() -> Vec<CandleRequest> {
    let assets = Ticker::all().map(|ticker| CandleRequest::asset(ticker, CandleInterval::Day));
    let rates = RatePair::all().map(|rate| CandleRequest::rate(rate, CandleInterval::Day));
    assets.chain(rates).collect()
}

/// When each of them opened.
const fn finished_days(now_unix_secs: i64) -> Range<i64> {
    let today_unix_secs = now_unix_secs / DAY_SECS * DAY_SECS;
    today_unix_secs - HISTORY_SECS..today_unix_secs
}

fn daily_closes(candles: &[Candle], now_unix_secs: i64) -> Vec<DailyPrice> {
    let days = finished_days(now_unix_secs);
    candles
        .iter()
        .filter(|candle| days.contains(&candle.open_unix_secs))
        .map(|candle| DailyPrice { day_unix_secs: candle.open_unix_secs, price: candle.close })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use jelly_core::{ChainId, Coin, TokenId, duration_millis, test_util::FakeClock};
    use parking_lot::Mutex;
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
        CandleRequest::asset(Ticker::of(Coin::Btc), CandleInterval::Day)
    }

    #[test]
    fn one_daily_request_per_ticker_and_rate_never_per_chain() {
        let requests = daily_requests();
        assert_eq!(requests.len(), Ticker::all().count() + FiatCurrency::COUNT - 1);
        let urls: BTreeSet<_> = requests.iter().map(CandleRequest::url).collect();
        assert_eq!(urls.len(), requests.len());
        for url in urls {
            assert!(url.starts_with("https://api.kraken.com/0/public/OHLC?pair="));
            assert!(url.ends_with("&interval=1440"));
            assert!(!url.contains(','));
        }
    }

    #[test]
    fn todays_unfinished_candle_and_days_out_of_the_window_are_excluded() {
        let request = bitcoin_request();
        let oldest_unix_secs = TODAY_UNIX_SECS - 720 * DAY_SECS;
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
    fn historical_exchange_rates_use_the_same_days_close_and_correct_direction() {
        let requests = daily_requests();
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
        asked: Mutex<Vec<Market>>,
        in_flight: AtomicUsize,
        most_in_flight: AtomicUsize,
        /// How long an answer takes alone on the link, which those in flight share.
        transfer_time: Duration,
        is_down: AtomicBool,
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
            self.asked.lock().push(request.market());
            if self.is_down.load(Ordering::SeqCst) {
                return Err(PriceError::Refused);
            }
            let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_in_flight.fetch_max(in_flight, Ordering::SeqCst);
            let transfer = sleep(self.transfer_time * u32::try_from(in_flight).unwrap());
            let has_arrived = timeout(Duration::from_secs(10), transfer).await.is_ok();
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if !has_arrived {
                return Err(PriceError::Refused);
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

    fn loader_on(fetch: &Arc<HistoryFetch>) -> (watch::Receiver<PriceHistory>, PriceHistoryLoader) {
        loader_at(fetch, &Arc::new(FakeClock::default()))
    }

    fn loader_at(
        fetch: &Arc<HistoryFetch>,
        clock: &Arc<FakeClock>,
    ) -> (watch::Receiver<PriceHistory>, PriceHistoryLoader) {
        loader_from(PriceHistory::default(), fetch, clock)
    }

    fn loader_from(
        history: PriceHistory,
        fetch: &Arc<HistoryFetch>,
        clock: &Arc<FakeClock>,
    ) -> (watch::Receiver<PriceHistory>, PriceHistoryLoader) {
        PriceHistoryLoader::new(
            history,
            Arc::<HistoryFetch>::clone(fetch),
            Arc::<FakeClock>::clone(clock),
            watch::channel(()).1,
        )
    }

    fn is_complete(history: &PriceHistory) -> bool {
        history.prices.len() == Ticker::all().count()
            && history.rates.len() == FiatCurrency::COUNT - 1
    }

    #[tokio::test(start_paused = true)]
    async fn a_load_requests_every_market_a_few_at_a_time_and_publishes_once() {
        let count = market_count();
        let fetch = Arc::new(HistoryFetch {
            transfer_time: Duration::from_millis(10),
            ..HistoryFetch::default()
        });
        let (mut changes, loader) = loader_on(&fetch);
        timeout(Duration::from_secs(2), loader.load_all()).await.unwrap();
        assert_eq!(fetch.most_in_flight.load(Ordering::SeqCst), REQUESTS_AT_ONCE);
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), count);
        assert_eq!(fetch.asked.lock().iter().collect::<BTreeSet<_>>().len(), count);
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

    #[tokio::test(start_paused = true)]
    async fn every_series_loads_in_one_round_over_a_slow_link() {
        let fetch = Arc::new(HistoryFetch {
            transfer_time: Duration::from_secs(1),
            ..HistoryFetch::default()
        });
        let (changes, loader) = loader_on(&fetch);
        loader.load_all().await;
        assert!(is_complete(&changes.borrow()));
        assert_eq!(
            fetch.call_count.load(Ordering::SeqCst),
            market_count(),
            "a request timed out and was sent again"
        );
    }

    #[tokio::test]
    async fn one_market_failure_does_not_discard_successful_markets() {
        let fetch =
            Arc::new(HistoryFetch { btc_refusals: AtomicUsize::new(1), ..HistoryFetch::default() });
        let (changes, loader) = loader_on(&fetch);
        let mut missing = loader.requests.clone();
        loader.load(&mut missing).await;
        let history = changes.borrow().clone();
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
    async fn a_series_that_comes_back_unchanged_is_not_published_again() {
        let (mut changes, loader) = loader_on(&Arc::new(HistoryFetch::default()));
        for is_news in [true, false] {
            loader.load(&mut loader.requests.clone()).await;
            assert_eq!(changes.has_changed().unwrap(), is_news);
            assert!(is_complete(&changes.borrow_and_update()));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn history_waits_until_switched_on_and_loads_once_a_day() {
        let fetch = Arc::new(HistoryFetch::default());
        let (mut changes, loader) = loader_on(&fetch);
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
        let (mut changes, loader) = loader_on(&fetch);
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
        let (_changes, loader) = loader_on(&fetch);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));

        sleep(Duration::from_secs(1)).await;
        let mut asked_by_minute = Vec::new();
        for _ in 0..360 {
            sleep(Duration::from_mins(1)).await;
            let asked = fetch.call_count.load(Ordering::SeqCst) - (market_count() - 1);
            asked_by_minute.push(asked);
        }
        assert!(asked_by_minute[0] >= 2, "the first retry comes within a minute");
        let quiet_minutes: Vec<usize> =
            asked_by_minute.chunk_by(|left, right| left == right).map(<[usize]>::len).collect();
        assert!(quiet_minutes.iter().all(|&minutes| minutes <= 2), "{quiet_minutes:?}");
        assert!(quiet_minutes.contains(&2), "{quiet_minutes:?}");
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    /// The markets that a load asks for after a first pass that completed none.
    async fn probed_markets(fetch: &HistoryFetch) -> Vec<Market> {
        sleep(Duration::from_secs(1)).await;
        let mut asked_count = fetch.call_count.load(Ordering::SeqCst);
        assert_eq!(asked_count, market_count(), "the first pass asks for every series");
        for _ in 0..30 {
            // Shorter than the shortest backoff, so at most one pass fits.
            sleep(Duration::from_secs(29)).await;
            let asked_so_far = fetch.call_count.load(Ordering::SeqCst);
            assert!(asked_so_far <= asked_count + 1, "a pass asked for more than one series");
            asked_count = asked_so_far;
        }
        fetch.asked.lock()[market_count()..].to_vec()
    }

    #[tokio::test(start_paused = true)]
    async fn an_outage_is_probed_with_one_series_at_a_time_until_an_answer_brings_the_rest() {
        let fetch =
            Arc::new(HistoryFetch { is_down: AtomicBool::new(true), ..HistoryFetch::default() });
        let (mut changes, loader) = loader_on(&fetch);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));

        let probed = probed_markets(&fetch).await;
        assert!(probed.len() >= 7, "the backoff never exceeds two minutes: {probed:?}");
        let distinct: BTreeSet<_> = probed.iter().collect();
        assert_eq!(distinct.len(), probed.len(), "a market was probed again: {probed:?}");

        fetch.is_down.store(false, Ordering::SeqCst);
        let asked = fetch.call_count.load(Ordering::SeqCst);
        let has_any = |history: &PriceHistory| *history != PriceHistory::default();
        timeout(Duration::from_secs(121), changes.wait_for(has_any)).await.unwrap().unwrap();
        timeout(Duration::from_secs(1), changes.wait_for(is_complete)).await.unwrap().unwrap();
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), asked + market_count());
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_day_kraken_has_not_closed_is_probed_with_one_series_at_a_time() {
        let fetch = Arc::new(HistoryFetch {
            last_committed_unix_secs: Some(YESTERDAY_UNIX_SECS),
            ..HistoryFetch::default()
        });
        let clock = Arc::new(FakeClock::default());
        clock.advance(Duration::from_hours(25));
        let (changes, loader) = loader_at(&fetch, &clock);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));

        assert!(!probed_markets(&fetch).await.is_empty());
        assert!(is_complete(&changes.borrow()), "the days that Kraken has closed are shown");
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn the_day_a_utc_midnight_ends_is_loaded_after_it() {
        let fetch = Arc::new(HistoryFetch::default());
        let clock = Arc::new(FakeClock::default());
        let (mut changes, loader) = loader_at(&fetch, &clock);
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
        assert!(!has_today(&changes.borrow()), "the day has not ended yet");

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
        let (mut changes, loader) = loader_at(&fetch, &clock);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));

        sleep(Duration::from_hours(23)).await;
        assert!(has_day(&changes.borrow(), ether, YESTERDAY_UNIX_SECS), "ether loaded at once");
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
        let (mut changes, loader) = loader_at(&fetch, &clock);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));
        timeout(Duration::from_secs(2), changes.wait_for(is_complete)).await.unwrap().unwrap();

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
        let fetch = Arc::new(HistoryFetch {
            last_committed_unix_secs: Some(YESTERDAY_UNIX_SECS),
            ..HistoryFetch::default()
        });
        let clock = Arc::new(FakeClock::default());
        clock.advance(Duration::from_hours(25));
        let (changes, loader) = loader_at(&fetch, &clock);
        loader.load(&mut loader.requests.clone()).await;
        let history = changes.borrow().clone();
        assert!(has_day(&history, bitcoin, YESTERDAY_UNIX_SECS), "the committed day is kept");
        assert!(
            !has_day(&history, bitcoin, TODAY_UNIX_SECS),
            "a price from the middle of the day was published as its close"
        );
    }

    #[test]
    fn saved_days_that_are_unfinished_in_the_future_or_out_of_the_window_are_dropped() {
        let price = Price::quote("2").unwrap();
        let oldest_unix_secs = TODAY_UNIX_SECS - HISTORY_SECS;
        let days = [
            oldest_unix_secs - DAY_SECS,
            oldest_unix_secs,
            YESTERDAY_UNIX_SECS,
            TODAY_UNIX_SECS,
            TODAY_UNIX_SECS + DAY_SECS,
        ];
        let saved = SavedCloses::from([
            ("XXBTZUSD".to_owned(), days.map(|day| SavedClose(day, price)).to_vec()),
            ("XETHZUSD".to_owned(), vec![SavedClose(TODAY_UNIX_SECS, price)]),
            ("UNLISTEDUSD".to_owned(), vec![SavedClose(YESTERDAY_UNIX_SECS, price)]),
        ]);
        let kept = PriceHistory::restored(&saved, TODAY_UNIX_SECS + 3600).saved_closes();
        let finished = [oldest_unix_secs, YESTERDAY_UNIX_SECS].map(|day| SavedClose(day, price));
        assert_eq!(kept, SavedCloses::from([("XXBTZUSD".to_owned(), finished.to_vec())]));
    }

    async fn closes_loaded_at(clock: &Arc<FakeClock>) -> SavedCloses {
        let (changes, loader) = loader_at(&Arc::new(HistoryFetch::default()), clock);
        loader.load_all().await;
        let saved = changes.borrow().saved_closes();
        assert_eq!(saved.len(), market_count());
        saved
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_saved_series_without_yesterday_is_asked_for() {
        let clock = Arc::new(FakeClock::default());
        let complete = closes_loaded_at(&clock).await;
        let mut saved = complete.clone();
        saved.remove("ZEURZUSD").unwrap();
        saved.get_mut("XXBTZUSD").unwrap()[0].0 -= DAY_SECS;

        let fetch = Arc::new(HistoryFetch::default());
        let history = PriceHistory::restored(&saved, TODAY_UNIX_SECS);
        let (changes, loader) = loader_from(history, &fetch, &clock);
        assert_eq!(changes.borrow().saved_closes(), saved, "readable before any request");
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), 0);

        let lacking =
            BTreeSet::from([Market::Asset(Ticker::of(Coin::Btc)), Market::Rate(FiatCurrency::Eur)]);
        for _ in 0..2 {
            loader.load_all().await;
            assert_eq!(fetch.call_count.load(Ordering::SeqCst), lacking.len());
        }
        assert_eq!(fetch.asked.lock().iter().copied().collect::<BTreeSet<_>>(), lacking);
        assert_eq!(changes.borrow().saved_closes(), complete);
    }

    #[tokio::test(start_paused = true)]
    async fn every_saved_series_is_asked_for_and_replaced_once_its_day_has_passed() {
        let bitcoin = AssetId::Native(ChainId::Bitcoin);
        let clock = Arc::new(FakeClock::default());
        let mut saved = closes_loaded_at(&clock).await;
        for close in saved.values_mut().flatten() {
            close.1 = Price::quote("9").unwrap();
        }
        let fetch = Arc::new(HistoryFetch::default());
        let history = PriceHistory::restored(&saved, TODAY_UNIX_SECS);
        let (mut changes, loader) = loader_from(history, &fetch, &clock);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));
        sleep(Duration::from_hours(1)).await;
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), 0, "the day has not passed yet");

        clock.advance(Duration::from_hours(24));
        let has_reloaded = timeout(
            Duration::from_hours(2),
            changes.wait_for(|history| has_day(history, bitcoin, TODAY_UNIX_SECS)),
        )
        .await
        .is_ok();
        assert!(has_reloaded, "the finished day was not loaded");
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), market_count());
        let fresh = closes_loaded_at(&clock).await;
        assert_eq!(changes.borrow().saved_closes(), fresh, "a saved price outlived the load");
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_loader_that_starts_switched_off_withdraws_a_saved_history() {
        let clock = Arc::new(FakeClock::default());
        let history = PriceHistory::restored(&closes_loaded_at(&clock).await, TODAY_UNIX_SECS);
        let fetch = Arc::new(HistoryFetch::default());
        let (changes, loader) = loader_from(history, &fetch, &clock);
        let (switch, enabled) = watch::channel(false);
        let task = tokio::spawn(loader.run(enabled));
        yield_now().await;
        assert_eq!(*changes.borrow(), PriceHistory::default());
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert_eq!(fetch.call_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn switching_off_withdraws_the_history_and_switching_on_loads_it_again() {
        let fetch = Arc::new(HistoryFetch::default());
        let (mut changes, loader) = loader_on(&fetch);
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
        let resting_for = Duration::from_mins(10);
        let fetch =
            Arc::new(HistoryFetch { retry_after: Some(resting_for), ..HistoryFetch::default() });
        let clock = Arc::new(FakeClock::default());
        let resting =
            RestingFetch::new(Arc::<HistoryFetch>::clone(&fetch), Arc::<FakeClock>::clone(&clock));
        let (_changes, loader) = PriceHistoryLoader::new(
            PriceHistory::default(),
            Arc::new(resting),
            Arc::<FakeClock>::clone(&clock),
            watch::channel(()).1,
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
        let fetch = Arc::new(HistoryFetch {
            transfer_time: Duration::from_secs(1),
            ..HistoryFetch::default()
        });
        let (changes, loader) = loader_on(&fetch);
        let (switch, enabled) = watch::channel(true);
        let task = tokio::spawn(loader.run(enabled));
        timeout(Duration::from_secs(2), async {
            while fetch.call_count.load(Ordering::SeqCst) < REQUESTS_AT_ONCE {
                yield_now().await;
            }
        })
        .await
        .unwrap();
        switch.send_replace(false);
        yield_now().await;
        drop(switch);
        timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
        assert_eq!(*changes.borrow(), PriceHistory::default());
        assert_eq!(
            fetch.call_count.load(Ordering::SeqCst),
            REQUESTS_AT_ONCE,
            "a request that waited its turn was still sent"
        );
    }
}
