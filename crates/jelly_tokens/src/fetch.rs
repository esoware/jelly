use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::EndpointLabel;
use jelly_net::{HttpRequest, NetError, Network, PublicLink};

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ANSWER_BYTES: usize = 1_048_576;
const HEADERS: &[(&str, &str)] = &[("accept", "application/json")];

/// Goes to one of the fixed hosts this crate names, never to one an answer names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub(crate) host: &'static str,
    pub(crate) path: String,
    pub(crate) body: Option<String>,
}

impl Question {
    pub const fn host(&self) -> &'static str {
        self.host
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn body(&self) -> Option<&str> {
        self.body.as_deref()
    }
}

#[async_trait]
pub trait Fetch: Send + Sync + fmt::Debug {
    async fn ask(&self, question: &Question) -> Result<String, NetError>;

    async fn image(&self, link: &PublicLink, max_bytes: usize) -> Result<Vec<u8>, NetError>;
}

#[async_trait]
impl Fetch for Network {
    async fn ask(&self, question: &Question) -> Result<String, NetError> {
        let Question { host, path, body } = question;
        let request = match body {
            Some(body) => HttpRequest::post_json(body, TIMEOUT),
            None => HttpRequest::get(TIMEOUT),
        };
        let request = request.with_headers(HEADERS).with_max_bytes(MAX_ANSWER_BYTES);
        let label = EndpointLabel::new("https", host, None);
        self.http().send_to(&label, &format!("https://{host}{path}"), request).await?.into_body()
    }

    async fn image(&self, link: &PublicLink, max_bytes: usize) -> Result<Vec<u8>, NetError> {
        self.http().fetch(link, TIMEOUT, max_bytes).await
    }
}
