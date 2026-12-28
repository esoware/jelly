use std::num::NonZeroU64;

use jelly_core::{ChainId, SpkiPin, Transport};
use serde::{Deserialize, Deserializer, de::Error as _};

#[derive(Debug, Deserialize)]
pub struct DefaultEndpoint {
    pub url: String,
    pub transport: Transport,
    pub note: Option<String>,
    /// For a host that takes requests from a caller without a key only this far apart.
    pub min_interval_millis: Option<NonZeroU64>,
    /// As `openssl x509 -pubkey | openssl pkey -pubin -outform der | sha256sum` prints it.
    #[serde(default, deserialize_with = "spki_pin")]
    pub spki_sha256: Option<SpkiPin>,
}

fn spki_pin<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<SpkiPin>, D::Error> {
    let text = String::deserialize(deserializer)?;
    SpkiPin::parse(&text)
        .map(Some)
        .ok_or_else(|| D::Error::custom("the key hash is not 32 bytes of hex"))
}

/// A chain's `endpoints.json`.
#[derive(Debug, Deserialize)]
pub struct DefaultEndpoints {
    pub chain: ChainId,
    pub endpoints: Vec<DefaultEndpoint>,
}

impl DefaultEndpoints {
    pub(crate) fn parse(chain: ChainId, raw: &str) -> Self {
        let file: Self = serde_json::from_str(raw).expect("a compiled-in endpoint file parses");
        assert_eq!(file.chain, chain, "the file declares another chain");
        assert!(!file.endpoints.is_empty(), "the file for {chain:?} lists no endpoint");
        file
    }
}
