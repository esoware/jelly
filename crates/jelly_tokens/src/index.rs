use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use jelly_core::{ChainId, ChainTable, TokenFacts, TokenLogo, clean_label};
use jelly_net::{NetError, PublicLink};
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tokio::task::spawn_blocking;

use crate::error::{LogoError, SearchError};
use crate::fetch::Fetch;
use crate::logo;
use crate::{gecko, relay, stonfi};

const TARGET: &str = "jelly::tokens";

const MAX_RESULTS: usize = 40;
const MAX_TERM_CHARS: usize = 100;

/// A pasted seed phrase has more words, and a pasted private key a longer one. No contract is
/// spelled in more characters either.
const MAX_LABEL_WORDS: usize = 5;
const MAX_LABEL_WORD_CHARS: usize = 48;
const LOGOS_AT_ONCE: usize = 6;
const MAX_REMEMBERED_LINKS: usize = 2_000;

/// The image hosts of the indexes themselves. A link to any other is dropped, or whoever made a
/// token could learn who searched for it.
const LOGO_HOSTS: [&str; 6] = [
    "assets.coingecko.com",
    "coin-images.coingecko.com",
    "assets.geckoterminal.com",
    "assets.relay.link",
    "logo.moralis.io",
    "asset.ston.fi",
];

#[derive(Debug, Clone, Copy)]
enum Index {
    Relay { chain_id: u64 },
    StonFi,
    GeckoTerminal { network: &'static str },
}

impl Index {
    const fn of(chain: ChainId) -> Option<Self> {
        match chain {
            ChainId::Ethereum => Some(Self::Relay { chain_id: 1 }),
            ChainId::Arbitrum => Some(Self::Relay { chain_id: 42_161 }),
            ChainId::Base => Some(Self::Relay { chain_id: 8_453 }),
            ChainId::Optimism => Some(Self::Relay { chain_id: 10 }),
            ChainId::Bsc => Some(Self::Relay { chain_id: 56 }),
            ChainId::Polygon => Some(Self::Relay { chain_id: 137 }),
            ChainId::Avalanche => Some(Self::Relay { chain_id: 43_114 }),
            ChainId::Solana => Some(Self::Relay { chain_id: 792_703_809 }),
            ChainId::Tron => Some(Self::GeckoTerminal { network: "tron" }),
            ChainId::Ton => Some(Self::StonFi),
            ChainId::Bitcoin
            | ChainId::Litecoin
            | ChainId::Dogecoin
            | ChainId::BitcoinCash
            | ChainId::Zcash
            | ChainId::Xrp
            | ChainId::Monero => None,
        }
    }
}

/// Who learns what the user searches for on `chain`.
pub fn index_name(chain: ChainId) -> Option<&'static str> {
    Index::of(chain).map(|index| match index {
        Index::Relay { .. } => "Relay",
        Index::StonFi => "STON.fi",
        Index::GeckoTerminal { .. } => "GeckoTerminal",
    })
}

/// What an index says, unchecked.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub(crate) contract: String,
    pub(crate) name: Option<String>,
    pub(crate) symbol: Option<String>,
    pub(crate) logo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundToken {
    /// The chain's one spelling.
    pub contract: String,
    pub name: String,
    pub symbol: String,
    pub has_logo: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// `None` when `CoinGecko` didn't answer, which says nothing about the token.
    pub is_on_coingecko: Option<bool>,
    /// Only for a token whose logo no search found.
    pub logo: Option<TokenLogo>,
}

type Links = HashMap<(ChainId, String), PublicLink>;

#[derive(Debug)]
pub struct TokenIndex {
    fetch: Arc<dyn Fetch>,
    table: &'static ChainTable,
    /// Where each found token's logo is, so no link has to go out to the webview and back.
    links: Mutex<Links>,
    downloads: Semaphore,
}

impl TokenIndex {
    pub fn new(fetch: Arc<dyn Fetch>, table: &'static ChainTable) -> Self {
        Self { fetch, table, links: Mutex::default(), downloads: Semaphore::new(LOGOS_AT_ONCE) }
    }

    pub async fn search(&self, term: &str, chain: ChainId) -> Result<Vec<FoundToken>, SearchError> {
        let is_contract = self.table.token_contract(chain, term).is_ok();
        let could_be_asked = !term.trim().is_empty() && (is_contract || is_label(term));
        let Some(index) = Index::of(chain).filter(|_| could_be_asked) else {
            return Ok(Vec::new());
        };
        let term: String = term.trim().chars().take(MAX_TERM_CHARS).collect();
        let question = match index {
            Index::Relay { chain_id } => relay::question(&term, is_contract, chain_id),
            Index::StonFi => stonfi::question(&term),
            Index::GeckoTerminal { network } => gecko::search_question(&term, network),
        };
        let answer = self.fetch.ask(&question).await?;
        let candidates = match index {
            Index::Relay { chain_id } => relay::read(chain_id, &answer)?,
            Index::StonFi => stonfi::read(&answer)?,
            Index::GeckoTerminal { .. } => gecko::read_search(&term, &answer)?,
        };
        Ok(self.rank(&term, chain, candidates))
    }

    /// Closest labels first, then those the index has a logo for, which few copies have, then the
    /// index's own order.
    fn rank(&self, term: &str, chain: ChainId, candidates: Vec<Candidate>) -> Vec<FoundToken> {
        let mut seen = BTreeSet::new();
        let mut ranked = Vec::new();
        let mut links = self.links.lock();
        if links.len() > MAX_REMEMBERED_LINKS {
            links.clear();
        }
        for candidate in candidates {
            // GeckoTerminal answers `missing.png` where it has none.
            let is_pictured = candidate.logo.as_ref().is_some_and(|logo| logo.contains("://"));
            let Some((found, link)) = self.admit(chain, candidate) else { continue };
            if !seen.insert(found.contract.clone()) {
                continue;
            }
            if let Some(link) = link {
                links.insert((chain, found.contract.clone()), link);
            }
            ranked.push((found, is_pictured));
        }
        drop(links);
        ranked.sort_by_cached_key(|(found, is_pictured)| {
            (Reverse(closeness(term, found)), !is_pictured)
        });
        ranked.truncate(MAX_RESULTS);
        ranked.into_iter().map(|(found, _)| found).collect()
    }

    fn admit(
        &self,
        chain: ChainId,
        candidate: Candidate,
    ) -> Option<(FoundToken, Option<PublicLink>)> {
        let Candidate { contract, name, symbol, logo } = candidate;
        let contract = self.table.token_contract(chain, &contract).ok()?;
        let symbol = clean_label(&symbol?, TokenFacts::MAX_SYMBOL_CHARS)?;
        let name = name
            .and_then(|name| clean_label(&name, TokenFacts::MAX_NAME_CHARS))
            .unwrap_or_else(|| symbol.clone());
        let link = logo.as_deref().and_then(index_link);
        Some((FoundToken { contract, name, symbol, has_logo: link.is_some() }, link))
    }

    pub async fn logo(&self, chain: ChainId, contract: &str) -> Option<TokenLogo> {
        let token = (chain, contract.to_owned());
        let link = self.links.lock().get(&token).cloned()?;
        let logo = self.download(&link).await.ok();
        if logo.is_none() {
            // Lets a listing look for another.
            self.links.lock().remove(&token);
        }
        logo
    }

    pub async fn listing(&self, chain: ChainId, contract: &str) -> Listing {
        let Some(question) = gecko::listing_question(chain, contract) else {
            return Listing::default();
        };
        let answer = match self.fetch.ask(&question).await {
            Ok(body) => gecko::read_listing(&body).ok(),
            // It has never seen the contract trade.
            Err(NetError::Status { status: 404, .. }) => {
                Some(gecko::Entry { is_listed: false, logo: None })
            }
            Err(error) => {
                tracing::debug!(target: TARGET, %error, "a listing could not be checked");
                None
            }
        };
        let is_on_coingecko = answer.as_ref().map(|entry| entry.is_listed);
        let is_logo_found = self.links.lock().contains_key(&(chain, contract.to_owned()));
        let logo = match answer.and_then(|entry| index_link(&entry.logo?)) {
            Some(link) if !is_logo_found => self.download(&link).await.ok(),
            Some(_) | None => None,
        };
        Listing { is_on_coingecko, logo }
    }

    /// For a link the user typed, which may name any public host.
    pub async fn logo_at(&self, link: &str) -> Result<TokenLogo, LogoError> {
        let link = PublicLink::parse(link).ok_or(LogoError::NotALink)?;
        self.download(&link).await
    }

    async fn download(&self, link: &PublicLink) -> Result<TokenLogo, LogoError> {
        let _slot = self.downloads.acquire().await.expect("the semaphore is never closed");
        let bytes = self.fetch.image(link).await.map_err(|error| {
            tracing::debug!(target: TARGET, %error, "a logo could not be downloaded");
            if matches!(error, NetError::TooLarge { .. }) {
                LogoError::TooLarge
            } else {
                LogoError::NotDownloaded
            }
        })?;
        spawn_blocking(move || logo::draw(&bytes)).await.map_err(|_| LogoError::Unreadable)?
    }
}

fn index_link(link: &str) -> Option<PublicLink> {
    PublicLink::parse(link).filter(|link| LOGO_HOSTS.contains(&link.host()))
}

/// Whether `term` can go to an index, since the user may not have looked at what they pasted.
fn is_label(term: &str) -> bool {
    let is_separator = |c: char| c.is_whitespace() || matches!(c, ',' | ';');
    let words = || term.split(is_separator).filter(|word| !word.is_empty());
    words().count() <= MAX_LABEL_WORDS
        && words().all(|word| word.chars().count() <= MAX_LABEL_WORD_CHARS)
}

fn closeness(term: &str, found: &FoundToken) -> u8 {
    let term = term.to_lowercase();
    let [symbol, name] = [&found.symbol, &found.name].map(|label| label.to_lowercase());
    if symbol == term || found.contract.to_lowercase() == term {
        3
    } else if name == term {
        2
    } else {
        u8::from(symbol.starts_with(&term) || name.starts_with(&term))
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use jelly_core::test_util::endpoint;
    use jelly_net::test_util::direct_network;

    use super::*;
    use crate::fetch::Question;

    const RELAY: &str = include_str!("../tests/fixtures/relay_search.json");
    const STON: &str = include_str!("../tests/fixtures/ston_search.json");
    const GECKO: &str = include_str!("../tests/fixtures/gecko_token.json");
    const GECKO_SEARCH: &str = include_str!("../tests/fixtures/gecko_search.json");

    const PEPE: &str = "0x6982508145454Ce325dDbE47a25d4ec3d2311933";

    #[derive(Debug, Default)]
    struct FakeFetch {
        answers: HashMap<&'static str, &'static str>,
        /// The status every other host answers with.
        status: u16,
        image: Vec<u8>,
        asked: Mutex<Vec<Question>>,
        links: Mutex<Vec<PublicLink>>,
    }

    #[async_trait]
    impl Fetch for FakeFetch {
        async fn ask(&self, question: &Question) -> Result<String, NetError> {
            self.asked.lock().push(question.clone());
            let refused = NetError::Status { endpoint: endpoint(), status: self.status };
            self.answers.get(question.host).map(|&body| body.to_owned()).ok_or(refused)
        }

        async fn image(&self, link: &PublicLink) -> Result<Vec<u8>, NetError> {
            self.links.lock().push(link.clone());
            Ok(self.image.clone())
        }
    }

    fn index(
        answers: &[(&'static str, &'static str)],
        status: u16,
    ) -> (TokenIndex, Arc<FakeFetch>) {
        let fetch = Arc::new(FakeFetch {
            answers: answers.iter().copied().collect(),
            status,
            image: logo::sample(),
            ..FakeFetch::default()
        });
        (TokenIndex::new(Arc::<FakeFetch>::clone(&fetch), jelly_chains::chains()), fetch)
    }

    fn answering() -> (TokenIndex, Arc<FakeFetch>) {
        index(
            &[("api.relay.link", RELAY), ("api.ston.fi", STON), ("api.geckoterminal.com", GECKO)],
            500,
        )
    }

    fn contracts(found: &[FoundToken]) -> Vec<&str> {
        found.iter().map(|token| token.contract.as_str()).collect()
    }

    #[tokio::test]
    async fn a_search_asks_only_the_index_that_covers_the_chain() {
        for (chain, hosts) in [
            (ChainId::Ethereum, &["api.relay.link"][..]),
            (ChainId::Solana, &["api.relay.link"]),
            (ChainId::Ton, &["api.ston.fi"]),
            (ChainId::Tron, &["api.geckoterminal.com"]),
            (ChainId::Bitcoin, &[]),
        ] {
            let (index, fetch) = answering();
            index.search("pepe", chain).await.unwrap();
            let asked: Vec<&str> =
                fetch.asked.lock().iter().map(|question| question.host).collect();
            assert_eq!(asked, hosts, "{chain:?}");
        }
        let (index, fetch) = answering();
        assert!(index.search("  ", ChainId::Ethereum).await.unwrap().is_empty());
        assert!(fetch.asked.lock().is_empty());
    }

    #[tokio::test]
    async fn bug_a_pasted_phrase_or_key_never_reaches_an_index() {
        const PHRASE: &str = "abandon ability able about above absent absorb abstract absurd \
                              abuse access accident";
        let key = "a1".repeat(32);
        let chains = [ChainId::Ethereum, ChainId::Solana, ChainId::Tron, ChainId::Ton];
        for secret in [
            "abandon ability able about above absent".to_owned(),
            PHRASE.to_owned(),
            PHRASE.replace(' ', ","),
            PHRASE.replace(' ', "-"),
            key.clone(),
            format!("0x{key}"),
            format!("my key {key}"),
            "KyZpNDKnfs94vbrwhJneDi77V6jF64PWPF8x5cdJb8ifgg2DUc9d".to_owned(),
            "5".repeat(88),
        ] {
            for chain in chains {
                let (index, fetch) = answering();
                assert!(index.search(&secret, chain).await.unwrap().is_empty());
                assert!(fetch.asked.lock().is_empty(), "{chain:?} sent {secret}");
            }
        }

        let labels =
            ["usual gas fee price", "open trade market order", "Wrapped liquid staked Ether 2.0"];
        for (chain, contract) in chains.into_iter().zip([
            PEPE,
            "DezXAZ8z7PnrnRJjz3wXBoRgixCa6xjnB7YaB1pPB263",
            "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t",
            "0:b113a994b5024a16719f69139328eb759596c38a25f59028b146fecdc3621dfe",
        ]) {
            for term in labels.into_iter().chain([contract]) {
                let (index, fetch) = answering();
                let _ = index.search(term, chain).await;
                assert_eq!(fetch.asked.lock().len(), 1, "{chain:?} wasn't asked about {term}");
            }
        }
    }

    #[test]
    fn relay_is_asked_about_the_chain_the_wallet_sends_on() {
        let table = jelly_chains::chains();
        let evm: Vec<(ChainId, u64)> = ChainId::ALL
            .into_iter()
            .filter(|&chain| chain != ChainId::Solana)
            .filter_map(|chain| match Index::of(chain)? {
                Index::Relay { chain_id } => Some((chain, chain_id)),
                Index::StonFi | Index::GeckoTerminal { .. } => None,
            })
            .collect();
        assert_eq!(evm.len(), 7);
        for &(chain, _) in &evm {
            for &(named, chain_id) in &evm {
                let request = format!("ethereum:{PEPE}@{chain_id}");
                let is_taken = table.entry(chain).validate_address(&request).is_ok();
                assert_eq!(is_taken, chain == named, "{chain:?} on chain id {chain_id}");
            }
        }
    }

    #[test]
    fn every_chain_with_tokens_has_an_index() {
        for entry in jelly_chains::chains().entries() {
            let spec = entry.spec();
            assert_eq!(Index::of(spec.chain).is_some(), spec.has_tokens, "{:?}", spec.chain);
        }
    }

    #[tokio::test]
    async fn relay_is_asked_for_a_contract_by_address_and_for_anything_else_by_term() {
        for (term, field) in [("pepe", "term"), ("0x6982", "term"), (PEPE, "address")] {
            let (index, fetch) = answering();
            index.search(term, ChainId::Ethereum).await.unwrap();
            let body: serde_json::Value =
                serde_json::from_str(fetch.asked.lock()[0].body.as_deref().unwrap()).unwrap();
            assert_eq!(body[field], term);
            let other = if field == "term" { "address" } else { "term" };
            assert_eq!(body.get(other), None, "{term}");
        }
    }

    #[tokio::test]
    async fn a_found_contract_is_spelled_as_the_chain_spells_it() {
        let (index, _) = answering();
        let found = index.search("pepe", ChainId::Ethereum).await.unwrap();
        assert_eq!(contracts(&found), [PEPE]);
        let first = &found[0];
        assert_eq!((first.name.as_str(), first.symbol.as_str()), ("Pepe", "PEPE"));
        assert!(first.has_logo);
    }

    #[tokio::test]
    async fn a_ton_search_reads_each_jettons_contract_name_ticker_and_logo() {
        let (index, _) = answering();
        let found = index.search("not", ChainId::Ton).await.unwrap();
        assert_eq!(
            contracts(&found),
            [
                "EQAvlWFDxGF2lXm67y4yzC17wYKD9A0guwPkMs1gOsM__NOT",
                "EQAWpz2_G0NKxlG2VvgFbgZGPt8Y1qe0cGj-4Yw5BfmYR5iF",
                "EQC6KPc3IH2m1CY7Z3Uonqj7azE-R_RQEimEQ-OHVECu7Npe",
                "EQCV5dXNrWVU1z7VidEKvXL5iB_PXs2zm9LLe9bPgSklde0z",
            ]
        );
        let first = &found[0];
        assert_eq!((first.name.as_str(), first.symbol.as_str()), ("Notcoin", "NOT"));
        assert!(found.iter().all(|token| token.has_logo), "{found:?}");
    }

    #[tokio::test]
    async fn a_tron_search_asks_about_tron_alone_and_leaves_out_what_a_match_is_paired_with() {
        const SUN: &str = "TSSMHYeV2uE9qYH95DqyoCuNCzEL1NvU3S";
        const SUNPEPE: &str = "TAzpJHxxgJd8f5AKjzndEndH3S9pzNUM5W";
        for (term, query, expected) in [
            ("sun", "sun", &[SUN, SUNPEPE][..]),
            ("Tron Bull", "Tron%20Bull", &["TAt4ufXFaHZAEV44ev7onThjTnF61SEaEM"]),
            (SUN, SUN, &[SUN]),
        ] {
            let (index, fetch) = index(&[("api.geckoterminal.com", GECKO_SEARCH)], 500);
            let found = index.search(term, ChainId::Tron).await.unwrap();
            assert_eq!(contracts(&found), expected, "{term}");
            assert!(found.iter().all(|token| token.has_logo), "{found:?}");
            let path = fetch.asked.lock()[0].path.clone();
            assert!(path.contains(&format!("?query={query}&network=tron&")), "{path}");
        }
    }

    #[tokio::test]
    async fn the_closest_label_comes_first_and_then_a_token_with_a_logo() {
        let relay = r#"[
            {"chainId":1,"address":"0x0000000000000000000000000000000000000001","symbol":"NOTE",
             "name":"Note","metadata":{"logoURI":"https://coin-images.coingecko.com/a.png"}},
            {"chainId":1,"address":"0x0000000000000000000000000000000000000002","symbol":"NOT",
             "name":"Notcoin"},
            {"chainId":1,"address":"0x0000000000000000000000000000000000000003","symbol":"NOT",
             "name":"Notcoin","metadata":{"logoURI":"https://coin-images.coingecko.com/b.png"}}]"#;
        let (index, _) = index(&[("api.relay.link", relay)], 500);
        let found = index.search("not", ChainId::Ethereum).await.unwrap();
        let last_digits: Vec<&str> =
            contracts(&found).into_iter().map(|contract| &contract[41..]).collect();
        assert_eq!(last_digits, ["3", "2", "1"]);
    }

    #[tokio::test]
    async fn bug_a_copy_does_not_outrank_a_token_whose_logo_jelly_leaves_unfetched() {
        // How Relay answers "dai" on BNB Smart Chain, with Binance-Peg Dai first.
        let relay = r#"[
            {"chainId":56,"address":"0x1af3f329e8be154074d8769d1ffa4ee058b1dbc3","symbol":"DAI",
             "name":"Dai Stablecoin","metadata":{"logoURI":"https://raw.githubusercontent.com/a.png"}},
            {"chainId":56,"address":"0xfb7191b1b3ad0ee94e4af96d44bde13790a064cc","symbol":"DAI",
             "name":"Dai Token","metadata":{"logoURI":"https://assets.geckoterminal.com/b"}}]"#;
        let (index, _) = index(&[("api.relay.link", relay)], 500);
        let found = index.search("dai", ChainId::Bsc).await.unwrap();
        let ranked: Vec<(&str, bool)> =
            found.iter().map(|token| (token.name.as_str(), token.has_logo)).collect();
        assert_eq!(
            ranked,
            [("Dai Stablecoin", false), ("Dai Token", true)],
            "the index has a logo for both, so its own order decides"
        );
    }

    #[tokio::test]
    async fn the_native_coin_another_chain_and_a_token_without_a_ticker_are_not_results() {
        let relay = r#"[
            {"chainId":1,"address":"0x0000000000000000000000000000000000000000","symbol":"ETH",
             "name":"Ether"},
            {"chainId":1,"address":"0x6982508145454ce325ddbe47a25d4ec3d2311933","symbol":"\u200b",
             "name":"Hidden"},
            {"chainId":8453,"address":"0x6982508145454ce325ddbe47a25d4ec3d2311933","symbol":"X",
             "name":"Elsewhere"}]"#;
        let (ethereum, _) = index(&[("api.relay.link", relay)], 500);
        let found = ethereum.search("eth", ChainId::Ethereum).await.unwrap();
        assert!(found.is_empty(), "{found:?}");

        let relay = r#"[{"chainId":792703809,"address":"11111111111111111111111111111111",
            "symbol":"SOL","name":"Solana"}]"#;
        let (solana, _) = index(&[("api.relay.link", relay)], 500);
        let found = solana.search("sol", ChainId::Solana).await.unwrap();
        assert!(found.is_empty(), "{found:?}");

        let ston = r#"{"asset_list":[
            {"kind":"Ton","meta":{"symbol":"TON"},
             "contract_address":"EQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAM9c"},
            {"kind":"Wton","meta":{"symbol":"pTON"},
             "contract_address":"EQBnGWMCf3-FZZq1W4IWcWiGAc3PHuZ0_H-7sad2oY00o83S"}]}"#;
        let (ton, _) = index(&[("api.ston.fi", ston)], 500);
        let found = ton.search("ton", ChainId::Ton).await.unwrap();
        assert!(found.is_empty(), "{found:?}");
    }

    #[tokio::test]
    async fn a_result_without_details_does_not_cost_the_others() {
        let relay = r#"[{"chainId":1,"address":"0x6982508145454ce325ddbe47a25d4ec3d2311933",
            "symbol":"PEPE","name":"Pepe","metadata":null}]"#;
        let ston = r#"{"asset_list":[
            {"kind":"Jetton","meta":null,
             "contract_address":"EQCvxJy4eG8hyHBFsZ7eePxrRsUQSFE_jpptRAYBmcG_DOGS"},
            {"kind":"Jetton","meta":{"symbol":"PEPE"},
             "contract_address":"EQAvlWFDxGF2lXm67y4yzC17wYKD9A0guwPkMs1gOsM__NOT"}]}"#;
        let pools = r#"{"data":[],"included":[
            {"attributes":{"address":"TXL6rJbvmjD46zeN1JssfgxvSo99qC8MRT","symbol":"PEPE",
             "name":null,"image_url":null}},
            {"attributes":{"address":"TAzpJHxxgJd8f5AKjzndEndH3S9pzNUM5W","symbol":null,
             "name":"Pepe","image_url":null}}]}"#;
        let answers =
            [("api.relay.link", relay), ("api.ston.fi", ston), ("api.geckoterminal.com", pools)];
        let (index, _) = index(&answers, 500);
        for chain in [ChainId::Ethereum, ChainId::Ton, ChainId::Tron] {
            assert_eq!(index.search("pepe", chain).await.unwrap().len(), 1, "{chain:?}");
        }
    }

    #[tokio::test]
    async fn an_index_that_is_silent_or_garbled_fails_the_search_without_its_answer() {
        let (silent, _) = index(&[], 500);
        silent.search("pepe", ChainId::Ethereum).await.unwrap_err();
        let (garbled, _) = index(&[("api.relay.link", "<html>secret</html>")], 500);
        let error = garbled.search("pepe", ChainId::Base).await.unwrap_err();
        assert!(!format!("{error} {error:?}").contains("secret"), "{error:?}");
    }

    #[tokio::test]
    async fn a_logo_is_fetched_only_from_an_index_and_only_for_a_token_it_found() {
        let (index, fetch) = answering();
        assert_eq!(index.logo(ChainId::Ethereum, PEPE).await, None, "nothing was searched yet");
        index.search("pepe", ChainId::Ethereum).await.unwrap();
        assert!(index.logo(ChainId::Ethereum, PEPE).await.is_some());
        assert_eq!(fetch.links.lock()[0].host(), "coin-images.coingecko.com");

        assert_eq!(index_link("https://issuer.example/logo.png"), None);
    }

    #[tokio::test]
    async fn a_listing_is_a_yes_a_no_or_unknown() {
        let (listed, _) = answering();
        let listing = listed.listing(ChainId::Ethereum, PEPE).await;
        assert_eq!(listing.is_on_coingecko, Some(true));
        assert!(listing.logo.is_some(), "its logo stands in for one no search found");

        let (unseen, _) = index(&[], 404);
        assert_eq!(
            unseen.listing(ChainId::Ethereum, PEPE).await,
            Listing { is_on_coingecko: Some(false), logo: None }
        );
        let (limited, _) = index(&[], 429);
        assert_eq!(limited.listing(ChainId::Ethereum, PEPE).await, Listing::default());
        let unlisted = r#"{"data":{"attributes":{"coingecko_coin_id":null,
            "address":"0x6982508145454ce325ddbe47a25d4ec3d2311933","image_url":"missing.png"}}}"#;
        let (unlisted, _) = index(&[("api.geckoterminal.com", unlisted)], 500);
        assert_eq!(
            unlisted.listing(ChainId::Ton, PEPE).await,
            Listing { is_on_coingecko: Some(false), logo: None }
        );
    }

    #[tokio::test]
    async fn a_listing_downloads_a_logo_only_when_the_search_left_none_that_draws() {
        let (found, fetch) = answering();
        found.search("pepe", ChainId::Ethereum).await.unwrap();
        assert_eq!(found.listing(ChainId::Ethereum, PEPE).await.logo, None);
        assert!(fetch.links.lock().is_empty());

        let fetch = Arc::new(FakeFetch {
            answers: [("api.relay.link", RELAY), ("api.geckoterminal.com", GECKO)].into(),
            ..FakeFetch::default()
        });
        let broken = TokenIndex::new(Arc::<FakeFetch>::clone(&fetch), jelly_chains::chains());
        broken.search("pepe", ChainId::Ethereum).await.unwrap();
        assert_eq!(broken.logo(ChainId::Ethereum, PEPE).await, None);
        broken.listing(ChainId::Ethereum, PEPE).await;
        assert_eq!(fetch.links.lock().len(), 2, "the listing tried its own link");
    }

    #[tokio::test]
    async fn a_link_the_user_typed_may_name_any_public_host() {
        let (index, fetch) = answering();
        index.logo_at("https://issuer.example/logo.png").await.unwrap();
        assert_eq!(fetch.links.lock()[0].host(), "issuer.example");
        assert_eq!(index.logo_at("logo.png").await, Err(LogoError::NotALink));
    }

    #[tokio::test]
    #[ignore = "Searches each of the three token indexes for a well-known token."]
    async fn live_every_index_finds_a_token_by_ticker_and_by_contract() {
        let index = TokenIndex::new(direct_network(&[]), jelly_chains::chains());
        for (chain, ticker, contract) in [
            (ChainId::Ethereum, "PEPE", PEPE),
            (
                ChainId::Ton,
                "USDT",
                "0:b113a994b5024a16719f69139328eb759596c38a25f59028b146fecdc3621dfe",
            ),
            (ChainId::Tron, "USDT", "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t"),
        ] {
            for term in [ticker, contract] {
                let found = index.search(term, chain).await.expect("the index answers");
                assert!(!found.is_empty(), "{chain:?} knows no {term}");
            }
        }
    }
}
