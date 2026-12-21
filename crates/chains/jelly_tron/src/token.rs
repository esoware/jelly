use jelly_core::{AssetId, CustomToken, Token, TokenId};

use crate::config::CHAIN;
use crate::error::TronError;

const LISTED: [TokenId; 2] = [TokenId::WbtcTrc20, TokenId::UsdtTrc20];

/// A custom token's contract is spelled as the codec writes it, since the engine stores it that
/// way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenTable {
    tokens: Vec<Token>,
}

impl TokenTable {
    pub(crate) fn new(custom: &[CustomToken]) -> Self {
        let listed = LISTED.into_iter().map(Token::Listed);
        Self { tokens: listed.chain(custom.iter().copied().map(Token::Custom)).collect() }
    }

    pub(crate) fn all(&self) -> &[Token] {
        &self.tokens
    }

    /// Sorted, as a cursor stores them.
    pub(crate) fn custom_contracts(&self) -> Vec<String> {
        let mut contracts: Vec<String> = self
            .tokens
            .iter()
            .filter(|token| matches!(token, Token::Custom(_)))
            .map(|token| token.contract().to_owned())
            .collect();
        contracts.sort_unstable();
        contracts
    }

    pub(crate) fn at(&self, contract: &str) -> Option<Token> {
        self.tokens.iter().copied().find(|token| token.contract() == contract)
    }

    pub(crate) fn of_asset(&self, asset: AssetId) -> Result<Option<Token>, TronError> {
        match asset {
            AssetId::Native(CHAIN) => Ok(None),
            AssetId::Token(token) if self.tokens.contains(&token) => Ok(Some(token)),
            other @ (AssetId::Native(_) | AssetId::Token(_)) => {
                Err(TronError::ForeignAsset { asset: other })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::ChainId;

    use super::*;

    const USDD: &str = "TXDk8mbtRbXeYuMNS83CfKPaYYT8XWv9Hz";

    #[test]
    fn the_token_table_is_total_over_the_assets_this_chain_serves() {
        let table = TokenTable::new(&[]);
        for &token in table.all() {
            assert_eq!(token.chain(), ChainId::Tron);
            assert_eq!(table.at(token.contract()), Some(token));
            assert_eq!(table.of_asset(AssetId::Token(token)).expect("a tron token"), Some(token));
        }
        assert_eq!(table.of_asset(AssetId::Native(ChainId::Tron)).expect("native"), None);
        assert!(matches!(
            table.of_asset(AssetId::Token(TokenId::UsdtErc20.into())),
            Err(TronError::ForeignAsset { .. })
        ));
        assert!(matches!(
            table.of_asset(AssetId::Native(ChainId::Ethereum)),
            Err(TronError::ForeignAsset { .. })
        ));
        assert_eq!(table.at("TQLCsShbQNXMTVCjprY64qZmEA4rBarpQp"), None);
    }

    #[test]
    fn a_token_the_user_added_is_served_only_at_the_decimals_it_was_added_with() {
        let added = CustomToken::new(ChainId::Tron, USDD, 18).unwrap();
        let table = TokenTable::new(&[added]);
        assert_eq!(table.at(USDD), Some(Token::Custom(added)));
        assert_eq!(table.custom_contracts(), [USDD]);
        let rescaled = CustomToken::new(ChainId::Tron, USDD, 6).unwrap();
        table.of_asset(AssetId::Token(rescaled.into())).unwrap_err();
    }
}
