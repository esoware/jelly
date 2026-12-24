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
        Ok(TokenInspection { token, name, symbol, resembles })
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
                "decimals",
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
            CoreError::invalid_input(
                "contract",
                format!(
                    "There is no token at this address on {}. Check the address and the chain.",
                    chain.display_name()
                ),
            )
        })?;
        let token = CustomToken::new(chain, contract, facts.decimals).ok_or_else(|| {
            CoreError::invalid_input(
                "contract",
                "This token has more decimals than Jelly supports.",
            )
        })?;
        Ok((token, facts))
    }
}

fn token_label(name: &str, symbol: &str, logo: Option<TokenLogo>) -> Result<TokenLabel, CoreError> {
    let name = clean_label(name, TokenFacts::MAX_NAME_CHARS)
        .ok_or_else(|| CoreError::invalid_input("name", "Enter a name for this token."))?;
    let symbol = clean_label(symbol, TokenFacts::MAX_SYMBOL_CHARS)
        .ok_or_else(|| CoreError::invalid_input("symbol", "Enter a ticker for this token."))?;
    Ok(TokenLabel { name, symbol, logo })
}

/// A leading `$` can be drawn for an `S` or only mark a ticker, so each is read both ways.
fn twin(label: &str) -> Option<Coin> {
    let label = skeleton(label);
    iter::successors(Some(label.as_str()), |label| label.strip_prefix('$'))
        .map(|label| label.replace('$', "s"))
        .filter(|label| !label.is_empty())
        .find_map(|label| {
            Coin::ALL.into_iter().find(|coin| {
                skeleton(coin.symbol()) == label || skeleton(coin.display_name()) == label
            })
        })
}

/// Two labels a reader could take for each other come out the same, but for a `$`.
fn skeleton(label: &str) -> String {
    label
        .chars()
        .map(latin_twin)
        .filter(|c| c.is_alphanumeric() || *c == '$')
        .flat_map(char::to_lowercase)
        .collect()
}

/// The Latin letter `c` is drawn like, among the alphabets, digits, and signs that tickers borrow
/// from. `I`, `l`, and `1` pass for one another, so `l` stands for all three.
const fn latin_twin(c: char) -> char {
    match c {
        // Fullwidth forms sit at a fixed distance from ASCII.
        '\u{ff01}'..='\u{ff5e}' => match char::from_u32(c as u32 - 0xfee0) {
            Some(ascii) => latin_twin(ascii),
            None => c,
        },
        '\u{410}' | '\u{430}' | '\u{391}' | '\u{3b1}' => 'a',
        '\u{412}' | '\u{392}' => 'b',
        '\u{421}' | '\u{441}' | '\u{3f9}' | '\u{3f2}' => 'c',
        '\u{415}' | '\u{435}' | '\u{395}' => 'e',
        '\u{41d}' | '\u{4bb}' | '\u{397}' => 'h',
        '\u{408}' | '\u{458}' => 'j',
        '\u{41a}' | '\u{43a}' | '\u{39a}' | '\u{3ba}' => 'k',
        'I' | 'i' | '1' | '|' | '\u{406}' | '\u{456}' | '\u{399}' | '\u{3b9}' => 'l',
        '\u{41c}' | '\u{39c}' => 'm',
        '\u{39d}' => 'n',
        '0' | '\u{41e}' | '\u{43e}' | '\u{39f}' | '\u{3bf}' => 'o',
        '\u{420}' | '\u{440}' | '\u{3a1}' | '\u{3c1}' => 'p',
        '\u{405}' | '\u{455}' => 's',
        '\u{422}' | '\u{442}' | '\u{3a4}' | '\u{3c4}' | '\u{20ae}' => 't',
        '\u{3c5}' => 'u',
        '\u{425}' | '\u{445}' | '\u{3a7}' | '\u{3c7}' => 'x',
        '\u{423}' | '\u{443}' | '\u{3a5}' => 'y',
        '\u{396}' => 'z',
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
