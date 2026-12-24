//! `CoinGecko` reviews a token before listing it, so a listing is a good sign.
//!
//! Keyless access allows about five calls a minute, searches and listings together.
//!
//! <https://docs.coingecko.com/docs/keyless-public-api>
//! <https://www.geckoterminal.com/dex-api>

use jelly_core::ChainId;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;

use crate::error::SearchError;
use crate::fetch::Question;
use crate::index::Candidate;

const HOST: &str = "api.geckoterminal.com";

#[derive(Debug, Deserialize)]
struct SearchAnswer {
    /// The tokens on either side of each pool found, each once.
    #[serde(default)]
    included: Vec<Token>,
}

#[derive(Debug, Deserialize)]
struct Token {
    attributes: TokenAttributes,
}

#[derive(Debug, Deserialize)]
struct TokenAttributes {
    address: String,
    name: Option<String>,
    symbol: Option<String>,
    image_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Answer {
    data: Data,
}

#[derive(Debug, Deserialize)]
struct Data {
    attributes: Attributes,
}

#[derive(Debug, Deserialize)]
struct Attributes {
    coingecko_coin_id: Option<String>,
    image_url: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) is_listed: bool,
    pub(crate) logo: Option<String>,
}

pub(crate) fn search_question(term: &str, network: &str) -> Question {
    let term = utf8_percent_encode(term, NON_ALPHANUMERIC);
    let path = format!(
        "/api/v2/search/pools?query={term}&network={network}&include=base_token,quote_token"
    );
    Question { host: HOST, path, body: None }
}

/// A pool matches when either of its tokens does, so the other one is left out here.
pub(crate) fn read_search(term: &str, answer: &str) -> Result<Vec<Candidate>, SearchError> {
    let SearchAnswer { included } = serde_json::from_str(answer)?;
    let wanted = term.to_lowercase();
    let is_match = |token: &TokenAttributes| {
        token.address == term
            || [&token.name, &token.symbol]
                .into_iter()
                .flatten()
                .any(|label| label.to_lowercase().contains(&wanted))
    };
    let candidates =
        included.into_iter().map(|token| token.attributes).filter(is_match).map(|token| {
            let TokenAttributes { address, name, symbol, image_url } = token;
            Candidate { contract: address, name, symbol, logo: image_url }
        });
    Ok(candidates.collect())
}

pub(crate) fn listing_question(chain: ChainId, contract: &str) -> Option<Question> {
    let network = network(chain)?;
    let path = format!("/api/v2/networks/{network}/tokens/{contract}");
    Some(Question { host: HOST, path, body: None })
}

pub(crate) fn read_listing(answer: &str) -> Result<Entry, SearchError> {
    let Attributes { coingecko_coin_id, image_url } =
        serde_json::from_str::<Answer>(answer)?.data.attributes;
    Ok(Entry { is_listed: coingecko_coin_id.is_some_and(|id| !id.is_empty()), logo: image_url })
}

const fn network(chain: ChainId) -> Option<&'static str> {
    match chain {
        ChainId::Ethereum => Some("eth"),
        ChainId::Arbitrum => Some("arbitrum"),
        ChainId::Base => Some("base"),
        ChainId::Optimism => Some("optimism"),
        ChainId::Bsc => Some("bsc"),
        ChainId::Polygon => Some("polygon_pos"),
        ChainId::Avalanche => Some("avax"),
        ChainId::Solana => Some("solana"),
        ChainId::Tron => Some("tron"),
        ChainId::Ton => Some("ton"),
        ChainId::Bitcoin
        | ChainId::Litecoin
        | ChainId::Dogecoin
        | ChainId::BitcoinCash
        | ChainId::Zcash
        | ChainId::Xrp
        | ChainId::Monero => None,
    }
}
