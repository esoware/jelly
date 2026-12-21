//! `CoinGecko` reviews a token before listing it, so a listing is a good sign.
//!
//! Keyless access allows about five calls a minute, so this is asked once for a token under
//! review and never while the user types.
//!
//! <https://docs.coingecko.com/docs/keyless-public-api>

use jelly_core::ChainId;
use serde::Deserialize;

use crate::error::SearchError;
use crate::fetch::Question;

const HOST: &str = "api.geckoterminal.com";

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

pub(crate) fn question(chain: ChainId, contract: &str) -> Option<Question> {
    let network = network(chain)?;
    let path = format!("/api/v2/networks/{network}/tokens/{contract}");
    Some(Question { host: HOST, path, body: None })
}

pub(crate) fn read(answer: &str) -> Result<Entry, SearchError> {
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
