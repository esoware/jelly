use jelly_core::{ChainId, Transport};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct DefaultEndpoint {
    pub url: String,
    pub transport: Transport,
    pub note: Option<String>,
    /// For a host that takes requests from a caller without a key only this far apart.
    pub min_interval_millis: Option<u64>,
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
