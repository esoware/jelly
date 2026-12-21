use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::EndpointLabel;
use jelly_net::{HttpRequest, Network};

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
        get(self, &kraken::label(), request.url(), QuoteRequest::MAX_BYTES).await
    }

    async fn fetch_candles(&self, request: &CandleRequest) -> Result<String, PriceError> {
        get(self, &kraken::label(), request.url(), CandleRequest::MAX_BYTES).await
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
    let request = HttpRequest::get(REQUEST_TIMEOUT).with_headers(HEADERS).with_max_bytes(max_bytes);
    Ok(network.http().send_to(label, url, request).await?.into_body()?)
}
