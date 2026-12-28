use std::collections::BTreeSet;
use std::iter;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use jelly_core::{
    ChainId, Coin, CoreError, CustomToken, Token, TokenFacts, TokenId, TokenLogo, clean_label,
};
use jelly_store::{TokenLabel, TokenRow};
use serde::Serialize;
use tokio::sync::watch;
use unicode_normalization::UnicodeNormalization as _;
use unicode_security::confusable_detection;

use crate::WalletEngine;
use crate::chains::enabled_chains;
use crate::session::Session;

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletTokens {
    pub custom: Vec<TokenRecord>,
    /// Listed and custom alike.
    pub hidden: Vec<Token>,
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenRecord {
    pub token: CustomToken,
    pub name: String,
    pub symbol: String,
    pub logo: Option<LogoRecord>,
}

impl From<TokenRow> for TokenRecord {
    fn from(row: TokenRow) -> Self {
        let TokenRow { token, label: TokenLabel { name, symbol, logo } } = row;
        Self { token, name, symbol, logo: logo.map(LogoRecord::from) }
    }
}

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogoRecord {
    /// A `data:` URL, so the webview loads nothing from the network.
    pub image: String,
    pub color: String,
}

impl From<TokenLogo> for LogoRecord {
    fn from(logo: TokenLogo) -> Self {
        let TokenLogo { webp, color } = logo;
        Self { image: format!("data:image/webp;base64,{}", BASE64.encode(webp)), color }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct IndexLabels<'a> {
    pub name: Option<&'a str>,
    pub symbol: Option<&'a str>,
}

/// What the chain answers about a contract, before it is added.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenInspection {
    pub token: CustomToken,
    pub name: Option<String>,
    pub symbol: Option<String>,
    /// The coin Jelly ships that this contract is named like, though it is not one of that coin's.
    pub resembles: Option<Coin>,
    /// The issuer can move or burn the token in any account.
    pub has_permanent_delegate: bool,
    /// Its holders claim some of it from an airdrop, and Jelly reads and claims nothing there.
    pub is_mintless: bool,
}

impl WalletEngine {
    pub async fn list_tokens(&self) -> Result<WalletTokens, CoreError> {
        let session = self.require_session().await?;
        let rows = self.inner.store.list_tokens(session.wallet_id()).await?;
        let custom: Vec<TokenRecord> = rows.into_iter().map(TokenRecord::from).collect();
        // One the user removed is hidden too, but there's nothing left to show.
        let hidden = self
            .inner
            .store
            .hidden_tokens(session.wallet_id())
            .await?
            .into_iter()
            .filter(|&hidden| match hidden {
                Token::Custom(token) => custom.iter().any(|record| record.token == token),
                Token::Listed(_) => true,
            })
            .collect();
        Ok(WalletTokens { custom, hidden })
    }

    /// `labels` stand in for those the chain leaves out, so the caller shows only ones checked here.
    pub async fn inspect_token(
        &self,
        chain: ChainId,
        contract: &str,
        labels: IndexLabels<'_>,
    ) -> Result<TokenInspection, CoreError> {
        let session = self.require_session().await?;
        let contract = self.inner.table.token_contract(chain, contract)?;
        let (token, facts) = session.until_locked(self.read_token(chain, &contract)).await?;
        let suggested = TokenFacts::new(facts.decimals, labels.name, labels.symbol);
        let name = facts.name.or(suggested.name);
        let symbol = facts.symbol.or(suggested.symbol);
        let resembles = if TokenId::at(chain, &contract).is_some() {
            None
        } else {
            [&symbol, &name].into_iter().flatten().find_map(|label| twin(label))
        };
        let TokenFacts { has_permanent_delegate, is_mintless, .. } = facts;
        Ok(TokenInspection { token, name, symbol, resembles, has_permanent_delegate, is_mintless })
    }

    /// Asks the chain again, so the scale every amount is read at never comes from the caller.
    pub async fn add_token(
        &self,
        token: CustomToken,
        name: &str,
        symbol: &str,
        logo: Option<TokenLogo>,
    ) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        let label = token_label(name, symbol, logo)?;
        let chain = token.chain();
        let contract = self.inner.table.token_contract(chain, token.contract())?;
        if TokenId::at(chain, &contract).is_some() {
            return Err(CoreError::AlreadyExists { entity: "token" });
        }
        let (read, _) = session.until_locked(self.read_token(chain, &contract)).await?;
        if read != token {
            return Err(CoreError::invalid_input(
                "This token has changed since you looked it up. Look it up again.",
            ));
        }
        self.inner.store.insert_token(session.wallet_id(), TokenRow { token, label }).await?;
        self.rebuild_chains(&[chain]).await
    }

    pub async fn update_token(
        &self,
        token: CustomToken,
        name: &str,
        symbol: &str,
        logo: Option<TokenLogo>,
    ) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        let label = token_label(name, symbol, logo)?;
        Ok(self.inner.store.update_token(session.wallet_id(), token, label).await?)
    }

    pub async fn remove_token(&self, token: CustomToken) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        self.inner.store.delete_token(session.wallet_id(), token).await?;
        self.rebuild_chains(&[token.chain()]).await
    }

    pub async fn set_token_hidden(&self, token: Token, is_hidden: bool) -> Result<(), CoreError> {
        let session = self.require_session().await?;
        self.inner.store.set_token_hidden(session.wallet_id(), token, is_hidden).await?;
        self.show_tokens(&session).await
    }

    pub(crate) async fn show_tokens(&self, session: &Arc<Session>) -> Result<(), CoreError> {
        let wallet_id = session.wallet_id();
        let _latest = self.inner.chains.showing.lock().await;
        let rows = self.inner.store.list_tokens(wallet_id).await?;
        let hidden = self.inner.store.hidden_tokens(wallet_id).await?;
        let chains = enabled_chains(&self.inner.store.list_chain_states(wallet_id).await?);
        let shown = rows
            .into_iter()
            .map(|row| row.token)
            .filter(|token| chains.contains(&token.chain()))
            .filter(|token| !hidden.contains(&(*token).into()))
            .collect();
        self.inner.session.while_current(session, || self.inner.chains.show_tokens(shown))
    }

    /// The custom tokens on screen. Empty while locked.
    pub fn shown_tokens(&self) -> watch::Receiver<BTreeSet<CustomToken>> {
        self.inner.chains.shown_tokens()
    }

    async fn read_token(
        &self,
        chain: ChainId,
        contract: &str,
    ) -> Result<(CustomToken, TokenFacts), CoreError> {
        let adapter = self.adapter(chain)?;
        let reader = adapter
            .token_reader()
            .ok_or(CoreError::Unsupported("this chain has no tokens to read"))?;
        let facts = reader.token_facts(contract).await?.ok_or_else(|| {
            CoreError::invalid_input(format!(
                "There is no token at this address on {}. Check the address and the chain.",
                chain.display_name()
            ))
        })?;
        let token = CustomToken::new(chain, contract, facts.decimals).ok_or_else(|| {
            CoreError::invalid_input("This token has more decimals than Jelly supports.")
        })?;
        Ok((token, facts))
    }
}

fn token_label(name: &str, symbol: &str, logo: Option<TokenLogo>) -> Result<TokenLabel, CoreError> {
    let name = clean_label(name, TokenFacts::MAX_NAME_CHARS)
        .ok_or_else(|| CoreError::invalid_input("Enter a name for this token."))?;
    let symbol = clean_label(symbol, TokenFacts::MAX_SYMBOL_CHARS)
        .ok_or_else(|| CoreError::invalid_input("Enter a ticker for this token."))?;
    Ok(TokenLabel { name, symbol, logo })
}

/// A leading `$` can be drawn for an `S` or only mark a ticker, so each is read both ways.
fn twin(label: &str) -> Option<Coin> {
    let label = skeleton(label);
    iter::successors(Some(label.as_str()), |label| label.strip_prefix('$'))
        .map(|label| label.replace('$', "s"))
        .find_map(|label| {
            Coin::ALL.into_iter().find(|coin| {
                skeleton(coin.symbol()) == label || skeleton(coin.display_name()) == label
            })
        })
}

/// Two labels a reader could take for each other come out the same, but for a `$`.
///
/// Unicode's table draws some letters like a Latin one in only one of their cases, so the label is
/// read twice, the second time in lowercase. Decomposing in between unwraps circled letters. Doing
/// it first would turn a lunate sigma, drawn like a `c`, into a plain one.
fn skeleton(label: &str) -> String {
    let drawn = |label: &str| -> String {
        confusable_detection::skeleton(label).flat_map(char::to_lowercase).collect()
    };
    let unwrapped: String = drawn(label).nfkd().collect();
    drawn(&unwrapped).chars().map(latin_twin).filter(|c| c.is_alphanumeric() || *c == '$').collect()
}

/// What Unicode's table leaves out. It draws `I`, `1`, and `|` like an `l`, but not `i`.
const fn latin_twin(c: char) -> char {
    match c {
        'i' => 'l',
        '\u{1d05}' => 'd',
        '\u{138}' => 'k',
        '\u{1d1b}' => 't',
        '\u{3c7}' => 'x',
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_drawn_like_a_shipped_coin_is_named_after_it() {
        for (label, coin) in [
            ("USDT", Some(Coin::Usdt)),
            ("usdt", Some(Coin::Usdt)),
            ("U S D T", Some(Coin::Usdt)),
            ("USD\u{20ae}", Some(Coin::Usdt)),
            ("Tether USD", Some(Coin::Usdt)),
            ("US\u{200b}DT", Some(Coin::Usdt)),
            ("\u{ff35}\u{ff33}\u{ff24}\u{ff34}", Some(Coin::Usdt)),
            ("\u{405}OL", Some(Coin::Sol)),
            ("$OL", Some(Coin::Sol)),
            ("$SOL", Some(Coin::Sol)),
            ("$USDT", Some(Coin::Usdt)),
            ("$ U$DT", Some(Coin::Usdt)),
            ("\u{ff04}USDT", Some(Coin::Usdt)),
            ("$Tether USD", Some(Coin::Usdt)),
            ("S0L", Some(Coin::Sol)),
            ("LlNK", Some(Coin::Link)),
            ("L1NK", Some(Coin::Link)),
            ("L|NK", Some(Coin::Link)),
            ("\u{ff2c}\u{ff11}\u{ff2e}\u{ff2b}", Some(Coin::Link)),
            // Mathematical bold, circled, and accented letters.
            ("\u{1d414}\u{1d412}\u{1d403}\u{1d413}", Some(Coin::Usdt)),
            ("\u{24ca}\u{24c8}\u{24b9}\u{24c9}", Some(Coin::Usdt)),
            ("USD\u{1e6c}", Some(Coin::Usdt)),
            // Armenian, Lisu, Cherokee, small capitals, and Canadian syllabics.
            ("\u{54d}\u{54f}DT", Some(Coin::Usdt)),
            ("\u{a4f4}\u{a4e2}\u{a4d3}\u{a4d4}", Some(Coin::Usdt)),
            ("USD\u{13df}", Some(Coin::Usdc)),
            ("\u{1d1c}s\u{1d05}\u{1d1b}", Some(Coin::Usdt)),
            ("\u{144c}SDT", Some(Coin::Usdt)),
            ("\u{a4f3}\u{a4e0}\u{a4d3}\u{a4f3}", Some(Coin::Ondo)),
            // A small letter that Unicode draws like another small capital or like none.
            ("usd\u{442}", Some(Coin::Usdt)),
            ("usd\u{3c4}", Some(Coin::Usdt)),
            ("lin\u{43a}", Some(Coin::Link)),
            ("lin\u{3ba}", Some(Coin::Link)),
            ("\u{3c7}rp", Some(Coin::Xrp)),
            // The lunate sigma, drawn like a C though it is a sigma.
            ("USD\u{3f9}", Some(Coin::Usdc)),
            ("usd\u{3f2}", Some(Coin::Usdc)),
            // Unicode draws a small m, but not a capital one, like rn.
            ("xmr", Some(Coin::Xmr)),
            ("Xmr", Some(Coin::Xmr)),
            ("pump", Some(Coin::Pump)),
            ("ETHEREUM", Some(Coin::Eth)),
            ("monero", Some(Coin::Xmr)),
            ("\u{6cf0}\u{8fbe}\u{5e01}", None),
            // Cyrillic De looks like no Latin letter.
            ("US\u{414}T", None),
            ("APE", None),
            ("$APE", None),
            ("$", None),
            ("USDT0", None),
            ("stETH", None),
            ("", None),
            ("\u{1f438}", None),
        ] {
            assert_eq!(twin(label), coin, "{label:?}");
        }
    }

    #[test]
    fn a_label_is_cleaned_and_never_empty() {
        let label = token_label(" Ape\u{202e}Coin ", "APE\n", None).unwrap();
        assert_eq!((label.name.as_str(), label.symbol.as_str()), ("ApeCoin", "APE"));
        for (name, symbol, message) in [
            (" ", "APE", "Enter a name for this token."),
            ("ApeCoin", "\u{200b}", "Enter a ticker for this token."),
        ] {
            assert_eq!(token_label(name, symbol, None).unwrap_err().to_string(), message);
        }
    }

    #[test]
    fn a_logo_reaches_the_webview_inline() {
        let logo = TokenLogo { webp: vec![1, 2, 3], color: String::from("#0054fa") };
        assert_eq!(LogoRecord::from(logo).image, "data:image/webp;base64,AQID");
    }
}
