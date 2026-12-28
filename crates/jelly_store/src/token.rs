use std::collections::BTreeSet;

use jelly_core::{AssetId, ChainId, CustomToken, Token, TokenId, TokenLogo};
use rusqlite::{Connection, Row, params};

use crate::codec::{self, Column};
use crate::error::{Classify as _, StoreError};
use crate::sql::{self, statements};
use crate::store::{Reader, Writer};
use crate::wallet::WALLET;

const TOKEN: &str = "token";
const HIDDEN: &str = "hidden token";

statements! {
    INSERT =
        "INSERT INTO custom_tokens \
           (wallet_id, chain, contract, decimals, name, symbol, logo, color) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

    GET_DECIMALS =
        "SELECT decimals FROM custom_tokens WHERE wallet_id = ?1 AND chain = ?2 AND contract = ?3";

    /// The primary key supplies this order.
    LIST =
        "SELECT chain, contract, decimals, name, symbol, logo, color FROM custom_tokens \
         WHERE wallet_id = ?1 ORDER BY chain ASC, contract ASC";

    UPDATE =
        "UPDATE custom_tokens SET name = ?4, symbol = ?5, logo = ?6, color = ?7 \
         WHERE wallet_id = ?1 AND chain = ?2 AND contract = ?3";

    DELETE = "DELETE FROM custom_tokens WHERE wallet_id = ?1 AND chain = ?2 AND contract = ?3";

    HIDE =
        "INSERT INTO hidden_assets (wallet_id, asset) VALUES (?1, ?2) \
         ON CONFLICT (wallet_id, asset) DO NOTHING";

    SHOW = "DELETE FROM hidden_assets WHERE wallet_id = ?1 AND asset = ?2";

    LIST_HIDDEN = "SELECT asset FROM hidden_assets WHERE wallet_id = ?1";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRow {
    pub token: CustomToken,
    pub label: TokenLabel,
}

/// What the user calls a token. The contract and its scale can't change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenLabel {
    pub name: String,
    pub symbol: String,
    pub logo: Option<TokenLogo>,
}

const CHAIN: Column = Column::new(TOKEN, "chain");
const CONTRACT: Column = Column::new(TOKEN, "contract");
const DECIMALS: Column = Column::new(TOKEN, "decimals");
const ASSET: Column = Column::new(HIDDEN, "asset");

fn map(row: &Row<'_>) -> Result<TokenRow, StoreError> {
    let chain = codec::wire(row, CHAIN, ChainId::parse)?;
    let decimals = codec::int(row, DECIMALS)?;
    let contract: String = row.get(CONTRACT.name())?;
    let token =
        CustomToken::new(chain, &contract, decimals).ok_or_else(|| CONTRACT.decode_error())?;
    let logo = row
        .get::<_, Option<Vec<u8>>>("logo")?
        .zip(row.get("color")?)
        .map(|(webp, color)| TokenLogo { webp, color });
    let label = TokenLabel { name: row.get("name")?, symbol: row.get("symbol")?, logo };
    Ok(TokenRow { token, label })
}

/// A removed token has no row of its own and still names its balances and history. This and the
/// statements of [`adopt_listed`] run once after an update, so they may scan.
const CUSTOM_ASSETS: &str = "SELECT asset FROM txs WHERE asset GLOB 'custom:*' \
     UNION SELECT asset FROM balances WHERE asset GLOB 'custom:*' \
     UNION SELECT asset FROM hidden_assets WHERE asset GLOB 'custom:*' \
     UNION SELECT 'custom:' || chain || ':' || decimals || ':' || contract FROM custom_tokens";

/// Moves what is filed under tokens the user added to the tokens this version lists itself.
///
/// The listed row wins where both exist. Amounts of another scale can't move, and the chain is read
/// again for them.
pub(crate) fn adopt_listed(connection: &Connection) -> Result<(), StoreError> {
    let keys: Vec<String> = connection
        .prepare(CUSTOM_ASSETS)?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for key in keys {
        let Some(AssetId::Token(Token::Custom(custom))) = AssetId::parse_key(&key) else {
            continue;
        };
        let Some(listed) = TokenId::at(custom.chain(), custom.contract()) else { continue };
        let has_same_scale = listed.decimals() == custom.decimals();
        let listed = AssetId::Token(listed.into()).key();
        for table in ["txs", "balances", "hidden_assets"] {
            if has_same_scale {
                let adopt = format!("UPDATE OR IGNORE {table} SET asset = ?2 WHERE asset = ?1");
                connection.execute(&adopt, params![key, listed])?;
            }
            connection.execute(&format!("DELETE FROM {table} WHERE asset = ?1"), params![key])?;
        }
        connection.execute(
            "DELETE FROM custom_tokens WHERE chain = ?1 AND contract = ?2",
            params![custom.chain().as_str(), custom.contract()],
        )?;
    }
    Ok(())
}

impl Reader<'_> {
    pub(crate) fn list_tokens(&self, wallet_id: i64) -> Result<Vec<TokenRow>, StoreError> {
        sql::all(self.connection, LIST, params![wallet_id], map)
    }

    pub(crate) fn hidden_tokens(&self, wallet_id: i64) -> Result<BTreeSet<Token>, StoreError> {
        let rows = sql::all(self.connection, LIST_HIDDEN, params![wallet_id], |row| {
            codec::wire(row, ASSET, |key| match AssetId::parse_key(key)? {
                AssetId::Token(token) => Some(token),
                AssetId::Native(_) => None,
            })
        })?;
        Ok(rows.into_iter().collect())
    }
}

impl Writer<'_> {
    pub(crate) fn token_at(
        &self,
        wallet_id: i64,
        chain: ChainId,
        contract: &str,
    ) -> Result<Option<Token>, StoreError> {
        if let Some(listed) = TokenId::at(chain, contract) {
            return Ok(Some(listed.into()));
        }
        let decimals = sql::optional(
            self.connection,
            GET_DECIMALS,
            params![wallet_id, chain.as_str(), contract],
            |row| codec::int(row, DECIMALS),
        )?;
        let custom = decimals.and_then(|decimals| CustomToken::new(chain, contract, decimals));
        Ok(custom.map(Token::Custom))
    }

    /// Shows the token too, since one that was removed is still hidden.
    pub(crate) fn insert_token(&self, wallet_id: i64, row: &TokenRow) -> Result<(), StoreError> {
        let TokenRow { token, label } = row;
        sql::run(
            self.connection,
            INSERT,
            params![
                wallet_id,
                token.chain().as_str(),
                token.contract(),
                token.decimals(),
                label.name,
                label.symbol,
                label.logo.as_ref().map(|logo| &logo.webp),
                label.logo.as_ref().map(|logo| &logo.color),
            ],
        )
        .referring_to(WALLET, wallet_id)
        .constrained(TOKEN)?;
        self.set_token_hidden(wallet_id, (*token).into(), false)
    }

    pub(crate) fn update_token(
        &self,
        wallet_id: i64,
        token: CustomToken,
        label: &TokenLabel,
    ) -> Result<(), StoreError> {
        let changed = sql::run(
            self.connection,
            UPDATE,
            params![
                wallet_id,
                token.chain().as_str(),
                token.contract(),
                label.name,
                label.symbol,
                label.logo.as_ref().map(|logo| &logo.webp),
                label.logo.as_ref().map(|logo| &logo.color),
            ],
        )?;
        found(changed, token)
    }

    /// Hides what the token leaves in `txs` and `balances`, which adding it again brings back.
    pub(crate) fn delete_token(
        &self,
        wallet_id: i64,
        token: CustomToken,
    ) -> Result<(), StoreError> {
        let removed = sql::run(
            self.connection,
            DELETE,
            params![wallet_id, token.chain().as_str(), token.contract()],
        )?;
        found(removed, token)?;
        self.set_token_hidden(wallet_id, token.into(), true)
    }

    pub(crate) fn set_token_hidden(
        &self,
        wallet_id: i64,
        token: Token,
        is_hidden: bool,
    ) -> Result<(), StoreError> {
        let statement = if is_hidden { HIDE } else { SHOW };
        sql::run(self.connection, statement, params![wallet_id, AssetId::Token(token).key()])
            .referring_to(WALLET, wallet_id)?;
        Ok(())
    }
}

fn found(rows: usize, token: CustomToken) -> Result<(), StoreError> {
    if rows == 0 {
        return Err(StoreError::NotFound { entity: TOKEN, id: token.contract().to_owned() });
    }
    Ok(())
}
