use serde::{Deserialize, Serialize};

use crate::amount::Amount;
use crate::chain::ChainId;
use crate::coin::Coin;
use crate::token::{CustomToken, Token, TokenId};

#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum AssetId {
    Native(ChainId),
    Token(Token),
}

impl AssetId {
    #[cfg(feature = "test-util")]
    pub const COUNT: usize = ChainId::COUNT + TokenId::COUNT;

    /// The assets Jelly ships, which leaves out the tokens a user added.
    pub fn all() -> impl Iterator<Item = Self> {
        let tokens = TokenId::ALL.into_iter().map(|token| Self::Token(Token::Listed(token)));
        ChainId::ALL.into_iter().map(Self::Native).chain(tokens)
    }

    pub const fn chain(self) -> ChainId {
        match self {
            Self::Native(chain) => chain,
            Self::Token(token) => token.chain(),
        }
    }

    pub const fn decimals(self) -> u8 {
        match self {
            Self::Native(chain) => chain.native_decimals(),
            Self::Token(token) => token.decimals(),
        }
    }

    pub const fn coin(self) -> Option<Coin> {
        match self {
            Self::Native(chain) => Some(chain.coin()),
            Self::Token(Token::Listed(token)) => Some(token.coin()),
            Self::Token(Token::Custom(_)) => None,
        }
    }

    /// Goes after an amount. A custom token's ticker is only a claim, so the text an adapter
    /// writes for the user to check leaves it out and names the contract.
    pub const fn symbol(self) -> &'static str {
        match self.coin() {
            Some(coin) => coin.symbol(),
            None => "tokens",
        }
    }

    /// `None` past the limit, except that a custom token's sum stays at it. Its contract can
    /// claim any amount, and must not hide what is listed beside it.
    pub const fn checked_add(self, left: Amount, right: Amount) -> Option<Amount> {
        match (left.checked_add(right), self) {
            (Some(sum), _) => Some(sum),
            (None, Self::Token(Token::Custom(_))) => Some(Amount::MAX),
            (None, Self::Token(Token::Listed(_)) | Self::Native(_)) => None,
        }
    }

    /// Persisted in the store's `asset` columns.
    pub fn key(self) -> String {
        match self {
            Self::Native(chain) => format!("native:{}", chain.as_str()),
            Self::Token(Token::Listed(token)) => format!("token:{}", token.as_str()),
            Self::Token(Token::Custom(token)) => format!("custom:{}", token.key()),
        }
    }

    pub fn parse_key(key: &str) -> Option<Self> {
        match key.split_once(':')? {
            ("native", chain) => ChainId::parse(chain).map(Self::Native),
            ("token", token) => TokenId::parse(token).map(|token| Self::Token(token.into())),
            ("custom", token) => {
                CustomToken::parse_key(token).map(|token| Self::Token(token.into()))
            }
            _ => None,
        }
    }
}
