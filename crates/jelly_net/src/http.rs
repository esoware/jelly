use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{EndpointLabel, FailureKind, ProxySetting};
use reqwest::IntoUrl;
use reqwest::header::CONTENT_TYPE;
use reqwest::redirect::Policy as RedirectPolicy;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use url::Url;

use crate::connect::{Connect, Identity, IdentityCheck};
use crate::endpoint::Endpoint;
use crate::error::NetError;
use crate::jsonrpc::{
    JsonRpcBatch, JsonRpcError, JsonRpcRequest, json_rpc_decode, json_rpc_decode_batch,
    json_rpc_refusal, json_rpc_result,
};
use crate::proxy::HttpRoute;
use crate::public_dns::PublicResolver;
use crate::retry_after::RetryAfter;
use crate::tls;

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

const USER_AGENT: &str = "jelly";

const DEFAULT_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Longer than any attempt of a pool, which is what ends a request with no timeout of its own.
const DEFAULT_TIMEOUT: Duration = Duration::from_mins(1);

#[derive(Clone)]
pub struct HttpClient {
    inner: reqwest::Client,
    /// Connects directly, and only to a public address.
    public: reqwest::Client,
    route: HttpRoute,
}

/// reqwest's own `Debug` prints the proxy host.
impl fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClient").finish_non_exhaustive()
    }
}

impl HttpClient {
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place the workspace builds a reqwest client"
    )]
    fn builder() -> Result<reqwest::ClientBuilder, NetError> {
        let config = tls::ca_validated_client_config()?;
        // Only the configured origin was vetted, so a redirect may not leave it.
        let hop_limit = RedirectPolicy::default();
        let redirect = RedirectPolicy::custom(move |attempt| {
            let is_same_origin = attempt
                .previous()
                .first()
                .is_some_and(|first| first.origin() == attempt.url().origin());
            if is_same_origin { hop_limit.redirect(attempt) } else { attempt.stop() }
        });
        Ok(reqwest::Client::builder()
            .tls_backend_preconfigured((*config).clone())
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(redirect))
    }

    pub fn new(proxy: Option<&ProxySetting>) -> Result<Self, NetError> {
        Self::routed(HttpRoute::of(proxy)?)
    }

    pub(crate) fn routed(route: HttpRoute) -> Result<Self, NetError> {
        let unbuilt = |source| NetError::config("the http client could not be built", source);
        let inner = route.apply(Self::builder()?).build().map_err(unbuilt)?;
        let public =
            Self::builder()?.no_proxy().dns_resolver(PublicResolver).build().map_err(unbuilt)?;
        Ok(Self { inner, public, route })
    }

    pub async fn send<'a>(
        &self,
        endpoint: &'a Endpoint,
        path: &str,
        request: HttpRequest<'_>,
    ) -> Result<HttpResponse<'a>, NetError> {
        let url = endpoint.join(path, "");
        self.send_to(endpoint.label(), &url, request).await
    }

    /// Takes a finished URL. A caller with an [`Endpoint`] uses [`HttpClient::send`],
    /// which keeps an API key in the endpoint's query.
    pub async fn send_to<'a>(
        &self,
        label: &'a EndpointLabel,
        url: &str,
        request: HttpRequest<'_>,
    ) -> Result<HttpResponse<'a>, NetError> {
        send_with(&self.inner, label, url, request).await
    }

    /// For a URL from someone with no standing. A proxy looks the host up on its own network, and
    /// a direct connection reaches only public addresses.
    pub(crate) async fn send_public<'a>(
        &self,
        label: &'a EndpointLabel,
        url: &Url,
        request: HttpRequest<'_>,
    ) -> Result<HttpResponse<'a>, NetError> {
        let client = if self.route.is_direct(url) { &self.public } else { &self.inner };
        send_with(client, label, url.clone(), request).await
    }
}

async fn send_with<'a>(
    client: &reqwest::Client,
    label: &'a EndpointLabel,
    url: impl IntoUrl,
    request: HttpRequest<'_>,
) -> Result<HttpResponse<'a>, NetError> {
    let mut builder = match request.method {
        HttpMethod::Get => client.get(url),
        HttpMethod::Post => client.post(url),
    };
    if let Some(HttpBody { content_type, bytes }) = request.body {
        builder = builder.header(CONTENT_TYPE, content_type).body(bytes.to_vec());
    }
    for (name, value) in request.headers {
        builder = builder.header(*name, *value);
    }
    let response = builder
        .timeout(request.timeout)
        .send()
        .await
        .map_err(|source| transport_error(label, request.timeout, source))?;

    let status = response.status().as_u16();
    let retry_after = RetryAfter::of(response.headers());
    let body = read_body(label, response, request.timeout, request.max_bytes).await?;
    Ok(HttpResponse { label, status, body, retry_after })
}

async fn read_body(
    label: &EndpointLabel,
    mut response: reqwest::Response,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, NetError> {
    let too_large = || NetError::TooLarge { endpoint: label.clone(), max_bytes };
    if response.content_length().is_some_and(|length| length > max_bytes as u64) {
        return Err(too_large());
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) =
        response.chunk().await.map_err(|source| transport_error(label, timeout, source))?
    {
        if body.len() + chunk.len() > max_bytes {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpMethod {
    Get,
    Post,
}

#[derive(Clone, Copy)]
struct HttpBody<'a> {
    content_type: &'static str,
    bytes: &'a [u8],
}

#[derive(Clone)]
pub struct HttpRequest<'a> {
    method: HttpMethod,
    body: Option<HttpBody<'a>>,
    headers: &'a [(&'a str, &'a str)],
    timeout: Duration,
    max_bytes: usize,
}

impl fmt::Debug for HttpRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header_names: Vec<&str> = self.headers.iter().map(|&(name, _)| name).collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("timeout", &self.timeout)
            .field("max_bytes", &self.max_bytes)
            .field("header_names", &header_names)
            .field("body_bytes", &self.body.map(|body| body.bytes.len()))
            .finish_non_exhaustive()
    }
}

impl<'a> HttpRequest<'a> {
    pub const fn get() -> Self {
        Self {
            method: HttpMethod::Get,
            body: None,
            headers: &[],
            timeout: DEFAULT_TIMEOUT,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }

    pub const fn post_json(body: &'a str) -> Self {
        Self::post_bytes("application/json", body.as_bytes())
    }

    pub const fn post_bytes(content_type: &'static str, body: &'a [u8]) -> Self {
        Self {
            method: HttpMethod::Post,
            body: Some(HttpBody { content_type, bytes: body }),
            headers: &[],
            timeout: DEFAULT_TIMEOUT,
            max_bytes: DEFAULT_MAX_BYTES,
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: impl Into<Option<Duration>>) -> Self {
        self.timeout = timeout.into().unwrap_or(DEFAULT_TIMEOUT);
        self
    }

    #[must_use]
    pub const fn with_headers(mut self, headers: &'a [(&'a str, &'a str)]) -> Self {
        self.headers = headers;
        self
    }

    #[must_use]
    pub const fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse<'a> {
    label: &'a EndpointLabel,
    status: u16,
    body: Vec<u8>,
    retry_after: Option<RetryAfter>,
}

impl<'a> HttpResponse<'a> {
    pub const fn status(&self) -> u16 {
        self.status
    }

    pub fn into_bytes(self) -> Result<Vec<u8>, NetError> {
        self.into_success().map(|(_, body)| body)
    }

    pub fn into_body(self) -> Result<String, NetError> {
        let (label, body) = self.into_success()?;
        String::from_utf8(body).map_err(|_| NetError::protocol(label, "the response is not utf-8"))
    }

    /// Some hosts send a JSON-RPC error under an HTTP status of its own, such as Pocket Network's
    /// 500 for what a node refused. The statuses left out say more than such a body would.
    fn into_rpc_body(self) -> Result<String, NetError> {
        if !matches!(self.status, 200..300 | 413 | 429 | 503)
            && let Some(error) = json_rpc_refusal(self.label, &self.body)
        {
            return Err(error);
        }
        self.into_body()
    }

    fn into_success(self) -> Result<(&'a EndpointLabel, Vec<u8>), NetError> {
        match self.status {
            200..300 => Ok((self.label, self.body)),
            429 => Err(NetError::RateLimited {
                endpoint: self.label.clone(),
                retry_after: self.retry_after,
                message: stated_reason(&self.body),
            }),
            status => Err(NetError::refused(self.label.clone(), status, self.retry_after)),
        }
    }
}

/// Sentio puts the message at the top, JSON-RPC in `error`.
fn stated_reason(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Refusal {
        message: Option<String>,
        error: Option<JsonRpcError>,
    }

    let Refusal { message, error } = serde_json::from_slice(body).ok()?;
    message.or_else(|| {
        error.map(|(JsonRpcError::Object { message, .. } | JsonRpcError::Message(message))| message)
    })
}

#[derive(Debug, Clone)]
pub struct HttpEndpoint {
    client: HttpClient,
    endpoint: Endpoint,
}

impl HttpEndpoint {
    pub const fn new(client: HttpClient, endpoint: Endpoint) -> Self {
        Self { client, endpoint }
    }

    pub const fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub const fn label(&self) -> &EndpointLabel {
        self.endpoint.label()
    }

    pub async fn send(
        &self,
        path: &str,
        request: HttpRequest<'_>,
    ) -> Result<HttpResponse<'_>, NetError> {
        self.client.send(&self.endpoint, path, request).await
    }

    pub async fn send_query(
        &self,
        path: &str,
        query: &str,
        request: HttpRequest<'_>,
    ) -> Result<HttpResponse<'_>, NetError> {
        let url = self.endpoint.join(path, query);
        self.client.send_to(self.label(), &url, request).await
    }

    pub async fn rpc<T: DeserializeOwned>(
        &self,
        request: &JsonRpcRequest,
        timeout: impl Into<Option<Duration>>,
    ) -> Result<T, NetError> {
        let request = HttpRequest::post_json(request.as_str()).with_timeout(timeout);
        json_rpc_decode(self.label(), &self.send("", request).await?.into_rpc_body()?)
    }

    pub async fn rpc_raw(
        &self,
        request: &JsonRpcRequest,
        timeout: impl Into<Option<Duration>>,
    ) -> Result<Box<RawValue>, NetError> {
        let request = HttpRequest::post_json(request.as_str()).with_timeout(timeout);
        let body = self.send("", request).await?.into_rpc_body()?;
        Ok(json_rpc_result(self.label(), &body)?.to_owned())
    }

    /// A call's own error stays with its element. A rate limit is the endpoint's, so it fails the
    /// batch.
    pub async fn rpc_batch(
        &self,
        batch: &JsonRpcBatch,
        timeout: impl Into<Option<Duration>>,
    ) -> Result<Vec<Result<Box<RawValue>, NetError>>, NetError> {
        let request = HttpRequest::post_json(batch.as_str()).with_timeout(timeout);
        let body = self.send("", request).await?.into_rpc_body()?;
        let borrowed = json_rpc_decode_batch(self.label(), &body, batch.ids())?;
        Ok(borrowed.into_iter().map(|answer| answer.map(RawValue::to_owned)).collect())
    }
}

#[derive(Debug, Clone)]
pub struct HttpConnector {
    client: HttpClient,
    check: Arc<dyn IdentityCheck<HttpEndpoint>>,
}

impl HttpConnector {
    pub const fn new(client: HttpClient, check: Arc<dyn IdentityCheck<HttpEndpoint>>) -> Self {
        Self { client, check }
    }
}

#[async_trait]
impl Connect<HttpEndpoint> for HttpConnector {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<HttpEndpoint>, NetError> {
        Ok(Arc::new(HttpEndpoint::new(self.client.clone(), endpoint.clone())))
    }

    async fn identify(
        &self,
        endpoint: &Endpoint,
        connection: &HttpEndpoint,
    ) -> Result<Identity, NetError> {
        self.check.identify(endpoint, connection).await
    }
}

/// A connect timeout is a connect failure before it is a timeout, since nothing was sent.
fn transport_error(label: &EndpointLabel, timeout: Duration, source: reqwest::Error) -> NetError {
    let kind = if source.is_connect() {
        // reqwest reports a failed TLS handshake as a connect failure.
        tls::failure_kind(&source).unwrap_or(FailureKind::Connect)
    } else if source.is_timeout() {
        return NetError::timed_out(label, timeout);
    } else {
        FailureKind::Transport
    };
    NetError::endpoint(label, kind, source.without_url())
}
