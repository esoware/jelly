//! Lists trading pairs, so one token comes back once for each pool, among pairs that only quote it.
//!
//! <https://docs.dexscreener.com/api/reference>

use jelly_core::ChainId;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;

use crate::error::SearchError;
use crate::fetch::Question;
use crate::index::Candidate;

const HOST: &str = "api.dexscreener.com";
const TRON: &str = "tron";

#[derive(Debug, Deserialize)]
struct Answer {
    /// `null` when nothing matches.
    pairs: Option<Vec<Pair>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pair {
    chain_id: String,
    base_token: BaseToken,
    info: Option<Info>,
}

#[derive(Debug, Deserialize)]
struct BaseToken {
    address: String,
    name: Option<String>,
    symbol: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Info {
    image_url: Option<String>,
}

pub(crate) fn question(term: &str, chain: ChainId) -> Option<Question> {
    if chain != ChainId::Tron {
        return None;
    }
    let term = utf8_percent_encode(term, NON_ALPHANUMERIC);
    Some(Question { host: HOST, path: format!("/latest/dex/search?q={term}"), body: None })
}

pub(crate) fn read(term: &str, answer: &str) -> Result<Vec<Candidate>, SearchError> {
    let Answer { pairs } = serde_json::from_str(answer)?;
    let wanted = term.to_lowercase();
    let is_match = |token: &BaseToken| {
        token.address == term
            || [&token.name, &token.symbol]
                .into_iter()
                .flatten()
                .any(|label| label.to_lowercase().contains(&wanted))
    };
    let candidates = pairs
        .unwrap_or_default()
        .into_iter()
        .filter(|pair| pair.chain_id == TRON && is_match(&pair.base_token))
        .map(|pair| Candidate {
            contract: pair.base_token.address,
            name: pair.base_token.name,
            symbol: pair.base_token.symbol,
            logo: pair.info.and_then(|info| info.image_url),
        });
    Ok(candidates.collect())
}
