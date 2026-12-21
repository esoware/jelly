//! Relay ranks what it finds, so its order is kept. Its `verified` flag has no documented meaning
//! and marks copies too, so nothing reads it.
//!
//! <https://docs.relay.link/references/api/get-currencies-v2>

use jelly_core::ChainId;
use serde::Deserialize;
use serde_json::json;

use crate::error::SearchError;
use crate::fetch::Question;
use crate::index::Candidate;

const HOST: &str = "api.relay.link";
const LIMIT: u32 = 30;

const CHAIN_IDS: [(ChainId, u64); 8] = [
    (ChainId::Ethereum, 1),
    (ChainId::Optimism, 10),
    (ChainId::Bsc, 56),
    (ChainId::Polygon, 137),
    (ChainId::Base, 8_453),
    (ChainId::Arbitrum, 42_161),
    (ChainId::Avalanche, 43_114),
    (ChainId::Solana, 792_703_809),
];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Currency {
    chain_id: u64,
    address: String,
    symbol: Option<String>,
    name: Option<String>,
    metadata: Option<Metadata>,
}

#[derive(Debug, Deserialize)]
struct Metadata {
    #[serde(rename = "logoURI")]
    logo_uri: Option<String>,
}

fn chain_id(chain: ChainId) -> Option<u64> {
    CHAIN_IDS.into_iter().find(|(known, _)| *known == chain).map(|(_, id)| id)
}

/// Its `term` matches only names and tickers, so a contract goes in `address`.
pub(crate) fn question(term: &str, is_contract: bool, chain: ChainId) -> Option<Question> {
    let chain_id = chain_id(chain)?;
    let field = if is_contract { "address" } else { "term" };
    let body = json!({ "chainIds": [chain_id], field: term, "limit": LIMIT }).to_string();
    Some(Question { host: HOST, path: String::from("/currencies/v2"), body: Some(body) })
}

pub(crate) fn read(chain: ChainId, answer: &str) -> Result<Vec<Candidate>, SearchError> {
    let currencies: Vec<Currency> = serde_json::from_str(answer)?;
    let is_wanted = |currency: &Currency| Some(currency.chain_id) == chain_id(chain);
    let candidates = currencies.into_iter().filter(is_wanted).map(|currency| Candidate {
        contract: currency.address,
        name: currency.name,
        symbol: currency.symbol,
        logo: currency.metadata.and_then(|metadata| metadata.logo_uri),
    });
    Ok(candidates.collect())
}
