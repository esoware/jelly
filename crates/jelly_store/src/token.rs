use std::collections::BTreeSet;

use jelly_core::{AssetId, ChainId, CustomToken, TokenLogo};
use rusqlite::{Row, params};

use crate::codec::{self, Column};
use crate::error::{Classify as _, StoreError};
use crate::sql::{self, statements};
use crate::store::{Reader, Writer};
use crate::wallet::WALLET;

const TOKEN: &str = "token";
const HIDDEN: &str = "hidden asset";
const UNIQUE_COLUMNS: &str = "wallet_id, chain, contract";

macro_rules! columns {
    () => {
        "chain, contract, decimals, name, symbol, logo, color"
    };
}

statements! {
    INSERT =
        "INSERT INTO custom_tokens \
           (wallet_id, chain, contract, decimals, name, symbol, logo, color) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";

    GET =
        concat!(
            "SELECT ",
            columns!(),
            " FROM custom_tokens WHERE wallet_id = ?1 AND chain = ?2 AND contract = ?3",
        );

    /// The primary key supplies this order.
    LIST =
        concat!(
            "SELECT ",
            columns!(),
            " FROM custom_tokens WHERE wallet_id = ?1 ORDER BY chain ASC, contract ASC",
        );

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
const CONTRACT: &str = "contract";
const DECIMALS: Column = Column::new(TOKEN, "decimals");
const ASSET: Column = Column::new(HIDDEN, "asset");

fn map(row: &Row<'_>) -> Result<TokenRow, StoreError> {
    let chain = codec::wire(row, CHAIN, ChainId::parse)?;
    let decimals = codec::int(row, DECIMALS)?;
    let contract: String = row.get(CONTRACT)?;
    let token = CustomToken::new(chain, &contract, decimals)
        .ok_or(StoreError::Decode { entity: TOKEN, column: CONTRACT })?;
    let logo = row
        .get::<_, Option<Vec<u8>>>("logo")?
        .zip(row.get("color")?)
        .map(|(webp, color)| TokenLogo { webp, color });
    let label = TokenLabel { name: row.get("name")?, symbol: row.get("symbol")?, logo };
    Ok(TokenRow { token, label })
}

impl Reader<'_> {
    pub(crate) fn list_tokens(&self, wallet_id: i64) -> Result<Vec<TokenRow>, StoreError> {
        sql::all(self.connection, LIST, params![wallet_id], map)
    }

    pub(crate) fn hidden_assets(&self, wallet_id: i64) -> Result<BTreeSet<AssetId>, StoreError> {
        let rows = sql::all(self.connection, LIST_HIDDEN, params![wallet_id], |row| {
            codec::wire(row, ASSET, AssetId::parse_key)
        })?;
        Ok(rows.into_iter().collect())
    }
}

impl Writer<'_> {
    pub(crate) fn custom_token_at(
        &self,
        wallet_id: i64,
        chain: ChainId,
        contract: &str,
    ) -> Result<Option<CustomToken>, StoreError> {
        let row =
            sql::optional(self.connection, GET, params![wallet_id, chain.as_str(), contract], map)?;
        Ok(row.map(|row| row.token))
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
        .constrained(TOKEN, UNIQUE_COLUMNS)?;
        self.set_asset_hidden(wallet_id, AssetId::Token((*token).into()), false)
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
        )
        .constrained(TOKEN, UNIQUE_COLUMNS)?;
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
        self.set_asset_hidden(wallet_id, AssetId::Token(token.into()), true)
    }

    pub(crate) fn set_asset_hidden(
        &self,
        wallet_id: i64,
        asset: AssetId,
        is_hidden: bool,
    ) -> Result<(), StoreError> {
        let statement = if is_hidden { HIDE } else { SHOW };
        sql::run(self.connection, statement, params![wallet_id, asset.key()])
            .referring_to(WALLET, wallet_id)?;
        Ok(())
    }
}

fn found(rows: usize, token: CustomToken) -> Result<(), StoreError> {
    if rows == 0 {
        return Err(StoreError::not_found(TOKEN, token.contract()));
    }
    Ok(())
}
