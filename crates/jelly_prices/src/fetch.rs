use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel};
use jelly_net::{HttpRequest, NetError, Network, RetryAfter};
use parking_lot::Mutex;

use crate::candle::CandleRequest;
use crate::error::PriceError;
use crate::kraken;
use crate::llama::{self, TokenQuoteRequest};
use crate::quote::QuoteRequest;

const HEADERS: &[(&str, &str)] = &[("accept", "application/json")];

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[async_trait]
pub trait Fetch: Send + Sync + fmt::Debug {
    async fn fetch_quotes(&self, request: &QuoteRequest) -> Result<String, PriceError>;

    async fn fetch_candles(&self, request: &CandleRequest) -> Result<String, PriceError>;

    async fn fetch_tokens(&self, request: &TokenQuoteRequest) -> Result<String, PriceError>;
}

#[async_trait]
impl Fetch for Network {
    async fn fetch_quotes(&self, request: &QuoteRequest) -> Result<String, PriceError> {
        get(self, &kraken::label(), &request.url(), QuoteRequest::MAX_BYTES).await
    }

    async fn fetch_candles(&self, request: &CandleRequest) -> Result<String, PriceError> {
        get(self, &kraken::label(), &request.url(), CandleRequest::MAX_BYTES).await
    }

    async fn fetch_tokens(&self, request: &TokenQuoteRequest) -> Result<String, PriceError> {
        get(self, &llama::label(), request.url(), TokenQuoteRequest::MAX_BYTES).await
    }
}

async fn get(
    network: &Network,
    label: &EndpointLabel,
    url: &str,
    max_bytes: usize,
) -> Result<String, PriceError> {
    let request = HttpRequest::get()
        .with_timeout(REQUEST_TIMEOUT)
        .with_headers(HEADERS)
        .with_max_bytes(max_bytes);
    Ok(network.http().send_to(label, url, request).await?.into_body()?)
}

/// A provider's rate limit doesn't know which loop asked.
#[derive(Debug)]
pub(crate) struct RestingFetch {
    fetch: Arc<dyn Fetch>,
    clock: Arc<dyn Clock>,
    kraken_rest: Mutex<Deadline>,
    llama_rest: Mutex<Deadline>,
}

impl RestingFetch {
    pub(crate) fn new(fetch: Arc<dyn Fetch>, clock: Arc<dyn Clock>) -> Self {
        Self {
            fetch,
            clock,
            kraken_rest: Mutex::new(Deadline::EXPIRED),
            llama_rest: Mutex::new(Deadline::EXPIRED),
        }
    }

    async fn send(
        &self,
        rest: &Mutex<Deadline>,
        label: fn() -> EndpointLabel,
        request: impl Future<Output = Result<String, PriceError>> + Send,
    ) -> Result<String, PriceError> {
        let remaining = rest.lock().remaining(self.clock.as_ref());
        if !remaining.is_zero() {
            let retry_after = Some(RetryAfter::After(remaining));
            let resting = NetError::RateLimited { endpoint: label(), retry_after, message: None };
            return Err(resting.into());
        }
        let answer = request.await;
        if let Err(error) = &answer
            && let Ok(now_unix_secs) = self.clock.now_secs()
            && let Some(wait) = error.retry_after(now_unix_secs)
        {
            let asked = self.clock.deadline_in(wait);
            let mut resting_until = rest.lock();
            *resting_until = asked.max(*resting_until);
        }
        answer
    }
}

#[async_trait]
impl Fetch for RestingFetch {
    async fn fetch_quotes(&self, request: &QuoteRequest) -> Result<String, PriceError> {
        self.send(&self.kraken_rest, kraken::label, self.fetch.fetch_quotes(request)).await
    }

    async fn fetch_candles(&self, request: &CandleRequest) -> Result<String, PriceError> {
        self.send(&self.kraken_rest, kraken::label, self.fetch.fetch_candles(request)).await
    }

    async fn fetch_tokens(&self, request: &TokenQuoteRequest) -> Result<String, PriceError> {
        self.send(&self.llama_rest, llama::label, self.fetch.fetch_tokens(request)).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use jelly_core::{ChainId, Coin, CustomToken, test_util::FakeClock};

    use super::*;
    use crate::candle::CandleInterval;
    use crate::fixtures::{planned, rate_limited};
    use crate::ticker::Ticker;

    #[derive(Debug, Default)]
    struct LimitedFetch {
        kraken_requests: AtomicUsize,
        llama_requests: AtomicUsize,
    }

    const WAIT: Duration = Duration::from_mins(10);

    #[async_trait]
    impl Fetch for LimitedFetch {
        async fn fetch_quotes(&self, _request: &QuoteRequest) -> Result<String, PriceError> {
            self.kraken_requests.fetch_add(1, Ordering::SeqCst);
            Err(rate_limited(WAIT))
        }

        async fn fetch_candles(&self, _request: &CandleRequest) -> Result<String, PriceError> {
            self.kraken_requests.fetch_add(1, Ordering::SeqCst);
            Ok(String::new())
        }

        async fn fetch_tokens(&self, _request: &TokenQuoteRequest) -> Result<String, PriceError> {
            self.llama_requests.fetch_add(1, Ordering::SeqCst);
            Ok(String::new())
        }
    }

    #[tokio::test]
    async fn a_provider_that_asks_to_be_left_alone_gets_no_request_of_any_kind() {
        let limited = Arc::new(LimitedFetch::default());
        let clock = Arc::new(FakeClock::default());
        let fetch = RestingFetch::new(
            Arc::<LimitedFetch>::clone(&limited),
            Arc::<FakeClock>::clone(&clock),
        );
        let bitcoin = Ticker::of(Coin::Btc);
        let candles = CandleRequest::asset(bitcoin, CandleInterval::Day);
        fetch.fetch_quotes(&planned(&[bitcoin])).await.unwrap_err();

        clock.advance(WAIT / 4);
        let refusal = fetch.fetch_candles(&candles).await.unwrap_err();
        assert_eq!(refusal.retry_after(0), Some(WAIT * 3 / 4), "what is left of the wait");
        assert_eq!(limited.kraken_requests.load(Ordering::SeqCst), 1);

        let token = CustomToken::new(ChainId::Ethereum, &format!("0x{:040x}", 1), 18).unwrap();
        let tokens = TokenQuoteRequest::for_tokens(&[token].into());
        fetch.fetch_tokens(&tokens[0]).await.expect("another provider set no wait");
        assert_eq!(limited.llama_requests.load(Ordering::SeqCst), 1);

        clock.advance(WAIT * 3 / 4);
        fetch.fetch_candles(&candles).await.expect("the wait is over");
        assert_eq!(limited.kraken_requests.load(Ordering::SeqCst), 2);
    }
}
