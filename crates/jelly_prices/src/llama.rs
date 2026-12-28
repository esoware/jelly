//! Kraken lists no market for a token a user adds, so `DefiLlama`, which prices one from its
//! pools, answers for those.

use std::collections::{BTreeMap, BTreeSet};

use jelly_core::{ChainId, CustomToken};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::error::PriceError;
use crate::fetch::{PriceRequest, Provider};
use crate::price::Price;

pub(crate) const HOST: &str = "coins.llama.fi";

/// `DefiLlama`'s own site shows no price it is less sure of. The rest are thin pools anyone can
/// push.
const MIN_CONFIDENCE: &str = "0.9";

/// Keeps a URL of TON addresses under four kilobytes.
const TOKENS_PER_REQUEST: usize = 50;

#[derive(Debug, Clone)]
pub(crate) struct TokenQuoteRequest {
    request: PriceRequest,
    tokens: Vec<(String, CustomToken)>,
}

impl TokenQuoteRequest {
    /// An entry is about two hundred bytes.
    const MAX_BYTES: usize = 65_536;

    pub(crate) fn for_tokens(tokens: &BTreeSet<CustomToken>) -> Vec<Self> {
        let keyed: Vec<(String, CustomToken)> = tokens
            .iter()
            .filter_map(|token| {
                let network = network(token.chain())?;
                Some((format!("{network}:{}", token.contract()), *token))
            })
            .collect();
        keyed
            .chunks(TOKENS_PER_REQUEST)
            .map(|chunk| {
                let keys: Vec<&str> = chunk.iter().map(|(key, _)| key.as_str()).collect();
                let path = format!("/prices/current/{}", keys.join(","));
                let request = PriceRequest::new(Provider::DefiLlama, &path, Self::MAX_BYTES);
                Self { request, tokens: chunk.to_vec() }
            })
            .collect()
    }

    pub(crate) const fn request(&self) -> &PriceRequest {
        &self.request
    }

    pub(crate) const fn len(&self) -> usize {
        self.tokens.len()
    }

    /// Leaves out a token the answer has no usable price for, which is ordinary.
    pub(crate) fn decode(&self, body: &str) -> Result<Vec<TokenQuote>, PriceError> {
        let answer: Answer = serde_json::from_str(body)?;
        let priced = self.tokens.iter().filter_map(|(key, token)| {
            let coin = answer.coins.get(key).filter(|coin| coin.is_usable(*token))?;
            let price = price(coin.price.get())?;
            Some(TokenQuote { token: *token, price, as_of_unix_secs: coin.timestamp })
        });
        Ok(priced.collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TokenQuote {
    pub(crate) token: CustomToken,
    pub(crate) price: Price,
    pub(crate) as_of_unix_secs: i64,
}

#[derive(Debug, Deserialize)]
struct Answer {
    coins: BTreeMap<String, Coin>,
}

/// The numbers stay text, so no price passes through a float.
#[derive(Debug, Deserialize)]
struct Coin {
    price: Box<RawValue>,
    /// When a rarely traded token last had a price, which can be hours ago.
    timestamp: i64,
    confidence: Option<Box<RawValue>>,
    decimals: Option<u8>,
}

impl Coin {
    fn is_usable(&self, token: CustomToken) -> bool {
        let is_confident = self
            .confidence
            .as_deref()
            .is_some_and(|confidence| price(confidence.get()) >= price(MIN_CONFIDENCE));
        is_confident && self.decimals.is_none_or(|decimals| decimals == token.decimals())
    }
}

fn price(number: &str) -> Option<Price> {
    Price::quote(&plain_decimal(number)?).ok()
}

/// JSON writes a small number as `2.08e-10`, which [`Price::quote`] refuses.
fn plain_decimal(number: &str) -> Option<String> {
    let Some((mantissa, exponent)) = number.split_once(['e', 'E']) else {
        return Some(number.to_owned());
    };
    let exponent: i32 = exponent.parse().ok()?;
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if whole.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let digits = format!("{whole}{fraction}");
    let point = i32::try_from(whole.len()).ok()?.checked_add(exponent)?;
    // Past any price kept, in either direction.
    if !(-40..=40).contains(&point) {
        return None;
    }
    let width = i32::try_from(digits.len()).ok()?;
    let plain = if point <= 0 {
        let zeros = "0".repeat(usize::try_from(-point).ok()?);
        format!("0.{zeros}{digits}")
    } else if point >= width {
        let zeros = "0".repeat(usize::try_from(point - width).ok()?);
        format!("{digits}{zeros}")
    } else {
        let (whole, fraction) = digits.split_at(usize::try_from(point).ok()?);
        format!("{whole}.{fraction}")
    };
    Some(plain)
}

const fn network(chain: ChainId) -> Option<&'static str> {
    match chain {
        ChainId::Ethereum => Some("ethereum"),
        ChainId::Arbitrum => Some("arbitrum"),
        ChainId::Base => Some("base"),
        ChainId::Optimism => Some("optimism"),
        ChainId::Bsc => Some("bsc"),
        ChainId::Polygon => Some("polygon"),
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

#[cfg(test)]
mod tests {
    use jelly_core::{Coin as Dollar, TokenId};
    use jelly_net::test_util::direct_network;

    use super::*;
    use crate::fetch::Fetch as _;

    /// Recorded from the endpoint on 2026-12-21.
    const RECORDED: &str = include_str!("../tests/fixtures/llama_current.json");

    fn token(chain: ChainId, contract: &str, decimals: u8) -> CustomToken {
        CustomToken::new(chain, contract, decimals).unwrap()
    }

    fn ape(decimals: u8) -> CustomToken {
        token(ChainId::Ethereum, "0x4d224452801ACEd8B2F0aebE155379bb5D594381", decimals)
    }

    fn sole_request(tokens: &[CustomToken]) -> TokenQuoteRequest {
        let [request] =
            TokenQuoteRequest::for_tokens(&tokens.iter().copied().collect()).try_into().unwrap();
        request
    }

    #[test]
    fn one_request_prices_tokens_on_every_kind_of_chain() {
        let tokens = [
            ape(18),
            token(ChainId::Base, "0x532f27101965dd16442E59d40670FaF5eBB142E4", 18),
            token(ChainId::Solana, "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263", 5),
            token(ChainId::Tron, "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz", 18),
            token(ChainId::Ton, "EQAvlWFDxGF2lXm67y4yzC17wYKD9A0guwPkMs1gOsM__NOT", 9),
        ];
        let request = sole_request(&tokens);
        assert!(
            request
                .request()
                .url()
                .starts_with("https://coins.llama.fi/prices/current/ethereum:0x4d22")
        );
        let prices: Vec<String> = request
            .decode(RECORDED)
            .unwrap()
            .into_iter()
            .map(|quote| format!("{} {}", quote.token.chain(), quote.price))
            .collect();
        assert_eq!(
            prices,
            [
                "ethereum 48150353999",
                "base 2489433239",
                "solana 1889052",
                "tron 995545529207",
                "ton 273418088"
            ]
        );
    }

    #[test]
    fn a_price_that_is_unsure_misscaled_or_missing_is_left_out() {
        let key = format!("ethereum:{}", ape(18).contract());
        let decoded = |coin: &str| {
            let body = format!(r#"{{"coins":{{"{key}":{coin}}}}}"#);
            sole_request(&[ape(18)]).decode(&body).unwrap().len()
        };
        assert_eq!(decoded(r#"{"price":1.5,"timestamp":7,"confidence":0.9,"decimals":18}"#), 1);
        assert_eq!(
            decoded(r#"{"price":1.5,"timestamp":7,"confidence":1}"#),
            1,
            "decimals are optional"
        );
        for unusable in [
            r#"{"price":1.5,"timestamp":7,"confidence":0.89,"decimals":18}"#,
            r#"{"price":1.5,"timestamp":7,"decimals":18}"#,
            r#"{"price":1.5,"timestamp":7,"confidence":0.99,"decimals":6}"#,
            r#"{"price":0,"timestamp":7,"confidence":0.99}"#,
            r#"{"price":"1.5","timestamp":7,"confidence":0.99}"#,
            r#"{"price":-1,"timestamp":7,"confidence":0.99}"#,
        ] {
            assert_eq!(decoded(unusable), 0, "{unusable}");
        }
        assert!(sole_request(&[ape(18)]).decode(r#"{"coins":{}}"#).unwrap().is_empty());
        sole_request(&[ape(18)]).decode("<html>").unwrap_err();
    }

    #[test]
    fn a_number_with_an_exponent_is_written_out_exactly() {
        for (number, plain) in [
            ("1.25", "1.25"),
            ("2.0882200459844501e-10", "0.00000000020882200459844501"),
            ("5e-7", "0.0000005"),
            ("1.5E3", "1500"),
            ("1.2345e+2", "123.45"),
            ("12.5e0", "12.5"),
        ] {
            assert_eq!(plain_decimal(number).as_deref(), Some(plain), "{number}");
        }
        for refused in ["1e999999", "1e-999999", "e5", "-1e5", "1.2.3e4", "1e2.5"] {
            assert_eq!(plain_decimal(refused), None, "{refused}");
        }
    }

    #[test]
    fn a_long_list_is_split_and_a_chain_without_tokens_is_never_asked_about() {
        let many = (0..120).map(|index| token(ChainId::Ethereum, &format!("0x{index:040x}"), 18));
        let requests = TokenQuoteRequest::for_tokens(&many.collect());
        assert_eq!(requests.iter().map(TokenQuoteRequest::len).collect::<Vec<_>>(), [50, 50, 20]);
        assert!(requests.iter().all(|request| request.request().url().len() < 4_096));
        let bitcoin = token(ChainId::Bitcoin, "abc", 8);
        assert!(TokenQuoteRequest::for_tokens(&[bitcoin].into()).is_empty());
        assert!(TokenQuoteRequest::for_tokens(&BTreeSet::new()).is_empty());
    }

    #[tokio::test]
    #[ignore = "Asks DefiLlama for the price of one stablecoin on every network."]
    async fn live_defillama_prices_a_dollar_on_every_network() {
        let dollars: BTreeSet<CustomToken> = ChainId::ALL
            .into_iter()
            .filter(|&chain| network(chain).is_some())
            .map(|chain| {
                let listed = TokenId::ALL.into_iter().find(|listed| {
                    listed.chain() == chain && matches!(listed.coin(), Dollar::Usdt | Dollar::Usdc)
                });
                let listed = listed.expect("every network has a dollar");
                token(chain, listed.contract(), listed.decimals())
            })
            .collect();
        for request in TokenQuoteRequest::for_tokens(&dollars) {
            let body = direct_network(&[]).fetch(request.request()).await.expect("it answers");
            let quotes = request.decode(&body).expect("the documented shape");
            let priced: BTreeSet<CustomToken> = quotes.iter().map(|quote| quote.token).collect();
            assert_eq!(priced, dollars);
        }
    }
}
