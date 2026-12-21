//! <https://api.ston.fi/swagger-ui/>

use jelly_core::ChainId;
use serde::Deserialize;
use serde_json::json;

use crate::error::SearchError;
use crate::fetch::Question;
use crate::index::Candidate;

const HOST: &str = "api.ston.fi";
const LIMIT: u32 = 20;

#[derive(Debug, Deserialize)]
struct Answer {
    asset_list: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    contract_address: String,
    kind: String,
    meta: Option<Meta>,
}

#[derive(Debug, Default, Deserialize)]
struct Meta {
    symbol: Option<String>,
    display_name: Option<String>,
    image_url: Option<String>,
}

pub(crate) fn question(term: &str, chain: ChainId) -> Option<Question> {
    if chain != ChainId::Ton {
        return None;
    }
    // Without a condition it answers nothing.
    let body = json!({
        "search_terms": [term],
        "condition": "!asset:blacklisted",
        "sort_by": ["popularity_index:desc"],
        "limit": LIMIT,
    });
    let path = String::from("/v1/assets/query");
    Some(Question { host: HOST, path, body: Some(body.to_string()) })
}

pub(crate) fn read(answer: &str) -> Result<Vec<Candidate>, SearchError> {
    let Answer { asset_list } = serde_json::from_str(answer)?;
    let candidates = asset_list.into_iter().filter(|asset| asset.kind == "Jetton").map(|asset| {
        let Meta { symbol, display_name, image_url } = asset.meta.unwrap_or_default();
        Candidate { contract: asset.contract_address, name: display_name, symbol, logo: image_url }
    });
    Ok(candidates.collect())
}
