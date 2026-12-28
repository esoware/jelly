use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{Clock, Deadline, EndpointLabel};
use jelly_net::{HttpRequest, NetError, Network, RetryAfter};
use parking_lot::Mutex;

use crate::error::PriceError;
use crate::{kraken, llama};

const HEADERS: &[(&str, &str)] = &[("accept", "application/json")];

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Provider {
    Kraken,
    DefiLlama,
}

impl Provider {
    const fn host(self) -> &'static str {
        match self {
            Self::Kraken => kraken::HOST,
            Self::DefiLlama => llama::HOST,
        }
    }

    fn label(self) -> EndpointLabel {
        EndpointLabel::new("https", self.host(), None)
    }
}

#[derive(Debug, Clone)]
pub struct PriceRequest {
    provider: Provider,
    url: String,
    max_bytes: usize,
}

impl PriceRequest {
    pub(crate) fn new(provider: Provider, path: &str, max_bytes: usize) -> Self {
        Self { provider, url: format!("https://{}{path}", provider.host()), max_bytes }
    }

    #[cfg(test)]
    pub(crate) const fn provider(&self) -> Provider {
        self.provider
    }

    #[cfg(test)]
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

#[async_trait]
pub trait Fetch: Send + Sync + fmt::Debug {
    async fn fetch(&self, request: &PriceRequest) -> Result<String, PriceError>;
}

#[async_trait]
impl Fetch for Network {
    async fn fetch(&self, request: &PriceRequest) -> Result<String, PriceError> {
        let PriceRequest { provider, url, max_bytes } = request;
        let get = HttpRequest::get()
            .with_timeout(REQUEST_TIMEOUT)
            .with_headers(HEADERS)
            .with_max_bytes(*max_bytes);
        Ok(self.prices_http().send_to(&provider.label(), url, get).await?.into_body()?)
    }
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
}

#[async_trait]
impl Fetch for RestingFetch {
    async fn fetch(&self, request: &PriceRequest) -> Result<String, PriceError> {
        let rest = match request.provider {
            Provider::Kraken => &self.kraken_rest,
            Provider::DefiLlama => &self.llama_rest,
        };
        let remaining = rest.lock().remaining(self.clock.as_ref());
        if !remaining.is_zero() {
            let retry_after = Some(RetryAfter::After(remaining));
            let endpoint = request.provider.label();
            return Err(NetError::RateLimited { endpoint, retry_after }.into());
        }
        let answer = self.fetch.fetch(request).await;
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use jelly_core::{ChainId, Coin, CustomToken, test_util::FakeClock};

    use super::*;
    use crate::candle::{CandleInterval, CandleRequest};
    use crate::fixtures::{planned, rate_limited};
    use crate::llama::TokenQuoteRequest;
    use crate::ticker::Ticker;

    #[derive(Debug, Default)]
    struct LimitedFetch {
        kraken_requests: AtomicUsize,
        llama_requests: AtomicUsize,
    }

    const WAIT: Duration = Duration::from_mins(10);

    #[async_trait]
    impl Fetch for LimitedFetch {
        async fn fetch(&self, request: &PriceRequest) -> Result<String, PriceError> {
            let requests = match request.provider {
                Provider::Kraken => &self.kraken_requests,
                Provider::DefiLlama => &self.llama_requests,
            };
            requests.fetch_add(1, Ordering::SeqCst);
            if request.url.contains("/Ticker") {
                Err(rate_limited(WAIT))
            } else {
                Ok(String::new())
            }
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
        fetch.fetch(planned(&[bitcoin]).request()).await.unwrap_err();

        clock.advance(WAIT / 4);
        let refusal = fetch.fetch(candles.request()).await.unwrap_err();
        assert_eq!(refusal.retry_after(0), Some(WAIT * 3 / 4), "what is left of the wait");
        assert_eq!(limited.kraken_requests.load(Ordering::SeqCst), 1);

        let token = CustomToken::new(ChainId::Ethereum, &format!("0x{:040x}", 1), 18).unwrap();
        let tokens = TokenQuoteRequest::for_tokens(&[token].into());
        fetch.fetch(tokens[0].request()).await.expect("another provider set no wait");
        assert_eq!(limited.llama_requests.load(Ordering::SeqCst), 1);

        clock.advance(WAIT * 3 / 4);
        fetch.fetch(candles.request()).await.expect("the wait is over");
        assert_eq!(limited.kraken_requests.load(Ordering::SeqCst), 2);
    }
}
