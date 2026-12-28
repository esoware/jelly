use jelly_core::{ChainId, PassphrasePolicy, WalletColor};
use rusqlite::{Row, params};

use crate::codec::{self, Column};
use crate::error::{Classify as _, StoreError};
use crate::patch::Patch;
use crate::sql::{self, statements};
use crate::store::{Reader, Writer};

pub(crate) const WALLET: &str = "wallet";
const WALLET_SETTINGS: &str = "wallet settings";
const CHAIN_STATE: &str = "chain state";

macro_rules! columns {
    () => {
        "id, name, color, created_at, is_backed_up"
    };
}

statements! {
    INSERT =
        concat!(
            "INSERT INTO wallets (name, color, created_at, is_backed_up) VALUES (?1, ?2, ?3, ?4) \
             RETURNING ",
            columns!(),
        );

    GET = concat!("SELECT ", columns!(), " FROM wallets WHERE id = ?1");

    LIST = concat!("SELECT ", columns!(), " FROM wallets ORDER BY id ASC");

    UPDATE =
        concat!(
            "UPDATE wallets SET name = ?2, color = ?3 WHERE id = ?1 RETURNING ",
            columns!(),
        );

    SET_BACKED_UP = "UPDATE wallets SET is_backed_up = 1 WHERE id = ?1";

    DELETE = "DELETE FROM wallets WHERE id = ?1";

    /// Keeps the id a vault file is named after.
    ADOPT =
        "INSERT INTO wallets (id, name, color, created_at, is_backed_up) \
         VALUES (?1, ?2, ?3, ?4, ?5)";

    INSERT_SETTINGS =
        "INSERT INTO wallet_settings (wallet_id, passphrase_policy) VALUES (?1, ?2)";

    SET_POLICY = "UPDATE wallet_settings SET passphrase_policy = ?2 WHERE wallet_id = ?1";

    GET_SETTINGS = "SELECT passphrase_policy FROM wallet_settings WHERE wallet_id = ?1";

    /// `?4` and `?6` say whether to write the value after them.
    UPSERT_CHAIN_STATE =
        "INSERT INTO wallet_chain_state \
           (wallet_id, chain, enabled, is_history_complete, poll_secs, restore_height, \
            synced_height) \
         VALUES (?1, ?2, COALESCE(?3, 1), COALESCE(?9, 0), ?5, ?7, ?8) \
         ON CONFLICT (wallet_id, chain) DO UPDATE SET \
           enabled = COALESCE(?3, enabled), \
           is_history_complete = COALESCE(?9, is_history_complete), \
           poll_secs = CASE ?4 WHEN 1 THEN ?5 ELSE poll_secs END, \
           restore_height = CASE ?6 WHEN 1 THEN ?7 ELSE restore_height END, \
           synced_height = COALESCE(?8, synced_height)";

    LIST_CHAIN_STATE =
        "SELECT chain, enabled, poll_secs, restore_height, synced_height, is_history_complete \
         FROM wallet_chain_state WHERE wallet_id = ?1 ORDER BY chain ASC";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalletRow {
    pub id: i64,
    pub name: String,
    pub color: WalletColor,
    pub created_at_unix_secs: i64,
    /// Also true where nobody knows, as for a wallet from before this was kept.
    pub is_backed_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWallet {
    pub name: String,
    pub color: WalletColor,
    pub passphrase_policy: PassphrasePolicy,
    pub is_backed_up: bool,
}

/// The vault decides which keys the wallet derives, and this only says what an unlock has to ask
/// for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalletSettingsRow {
    pub passphrase_policy: PassphrasePolicy,
}

/// The synced height of an adopted wallet, whose history was lost. A new wallet has none.
const LOST_HISTORY: u64 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainStateRow {
    pub chain: ChainId,
    pub enabled: bool,
    pub poll_secs: Option<u32>,
    pub restore_height: Option<u64>,
    pub synced_height: Option<u64>,
    pub is_history_complete: bool,
}

impl ChainStateRow {
    /// Whether the history has to be read again from the start, whatever a scan kept outside the
    /// database says.
    pub fn has_lost_history(&self) -> bool {
        self.synced_height == Some(LOST_HISTORY)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChainStatePatch {
    pub enabled: Option<bool>,
    pub poll_secs: Patch<u32>,
    pub restore_height: Patch<u64>,
    pub synced_height: Option<u64>,
    pub is_history_complete: Option<bool>,
}

const COLOR: Column = Column::new(WALLET, "color");
const PASSPHRASE_POLICY: Column = Column::new(WALLET_SETTINGS, "passphrase_policy");
const STATE_CHAIN: Column = Column::new(CHAIN_STATE, "chain");
const POLL_SECS: Column = Column::new(CHAIN_STATE, "poll_secs");
const RESTORE_HEIGHT: Column = Column::new(CHAIN_STATE, "restore_height");
const SYNCED_HEIGHT: Column = Column::new(CHAIN_STATE, "synced_height");

pub(crate) fn map(row: &Row<'_>) -> Result<WalletRow, StoreError> {
    Ok(WalletRow {
        id: row.get("id")?,
        name: row.get("name")?,
        color: codec::wire(row, COLOR, WalletColor::parse)?,
        created_at_unix_secs: row.get("created_at")?,
        is_backed_up: row.get("is_backed_up")?,
    })
}

fn map_settings(row: &Row<'_>) -> Result<WalletSettingsRow, StoreError> {
    Ok(WalletSettingsRow {
        passphrase_policy: codec::wire(row, PASSPHRASE_POLICY, PassphrasePolicy::parse)?,
    })
}

fn map_state(row: &Row<'_>) -> Result<ChainStateRow, StoreError> {
    Ok(ChainStateRow {
        chain: codec::wire(row, STATE_CHAIN, ChainId::parse)?,
        enabled: row.get("enabled")?,
        poll_secs: codec::optional_int(row, POLL_SECS)?,
        restore_height: codec::optional_int(row, RESTORE_HEIGHT)?,
        synced_height: codec::optional_int(row, SYNCED_HEIGHT)?,
        is_history_complete: row.get("is_history_complete")?,
    })
}

impl Reader<'_> {
    pub(crate) fn get_wallet(&self, wallet_id: i64) -> Result<WalletRow, StoreError> {
        sql::optional(self.connection, GET, params![wallet_id], map)?
            .ok_or_else(|| StoreError::not_found(WALLET, wallet_id))
    }

    pub(crate) fn list_wallets(&self) -> Result<Vec<WalletRow>, StoreError> {
        sql::all(self.connection, LIST, [], map)
    }

    pub(crate) fn get_wallet_settings(
        &self,
        wallet_id: i64,
    ) -> Result<WalletSettingsRow, StoreError> {
        sql::optional(self.connection, GET_SETTINGS, params![wallet_id], map_settings)?
            .ok_or_else(|| StoreError::not_found(WALLET_SETTINGS, wallet_id))
    }

    pub(crate) fn list_chain_states(
        &self,
        wallet_id: i64,
    ) -> Result<Vec<ChainStateRow>, StoreError> {
        sql::all(self.connection, LIST_CHAIN_STATE, params![wallet_id], map_state)
    }
}

impl Writer<'_> {
    pub(crate) fn insert_wallet(&self, new: &NewWallet) -> Result<WalletRow, StoreError> {
        let NewWallet { name, color, passphrase_policy, is_backed_up } = new;
        let wallet = sql::required(
            self.connection,
            INSERT,
            params![name, color.as_str(), self.now_unix_secs, is_backed_up],
            map,
            "an insert returned no wallet",
        )?;
        sql::run(self.connection, INSERT_SETTINGS, params![wallet.id, passphrase_policy.as_str()])?;
        Ok(wallet)
    }

    pub(crate) fn adopt_wallet(
        &self,
        wallet: &WalletRow,
        passphrase_policy: PassphrasePolicy,
    ) -> Result<(), StoreError> {
        let WalletRow { id, name, color, created_at_unix_secs, is_backed_up } = wallet;
        let values = params![id, name, color.as_str(), created_at_unix_secs, is_backed_up];
        sql::run(self.connection, ADOPT, values).constrained(WALLET)?;
        sql::run(self.connection, INSERT_SETTINGS, params![id, passphrase_policy.as_str()])?;
        let state =
            ChainStatePatch { synced_height: Some(LOST_HISTORY), ..ChainStatePatch::default() };
        ChainId::ALL.into_iter().try_for_each(|chain| self.set_chain_state(*id, chain, state))
    }

    pub(crate) fn set_passphrase_policy(
        &self,
        wallet_id: i64,
        policy: PassphrasePolicy,
    ) -> Result<(), StoreError> {
        let changed = sql::run(self.connection, SET_POLICY, params![wallet_id, policy.as_str()])?;
        if changed == 0 {
            return Err(StoreError::not_found(WALLET_SETTINGS, wallet_id));
        }
        Ok(())
    }

    pub(crate) fn update_wallet(
        &self,
        wallet_id: i64,
        name: &str,
        color: &WalletColor,
    ) -> Result<WalletRow, StoreError> {
        sql::optional(self.connection, UPDATE, params![wallet_id, name, color.as_str()], map)?
            .ok_or_else(|| StoreError::not_found(WALLET, wallet_id))
    }

    pub(crate) fn set_wallet_backed_up(&self, wallet_id: i64) -> Result<(), StoreError> {
        let changed = sql::run(self.connection, SET_BACKED_UP, params![wallet_id])?;
        if changed == 0 {
            return Err(StoreError::not_found(WALLET, wallet_id));
        }
        Ok(())
    }

    pub(crate) fn delete_wallet(&self, wallet_id: i64) -> Result<(), StoreError> {
        let removed = sql::run(self.connection, DELETE, params![wallet_id])?;
        if removed == 0 {
            return Err(StoreError::not_found(WALLET, wallet_id));
        }
        Ok(())
    }

    pub(crate) fn set_chain_state(
        &self,
        wallet_id: i64,
        chain: ChainId,
        patch: ChainStatePatch,
    ) -> Result<(), StoreError> {
        let restore_height =
            codec::optional_u64_to_db(patch.restore_height.value(), RESTORE_HEIGHT)?;
        let synced_height = codec::optional_u64_to_db(patch.synced_height, SYNCED_HEIGHT)?;
        sql::run(
            self.connection,
            UPSERT_CHAIN_STATE,
            params![
                wallet_id,
                chain.as_str(),
                patch.enabled,
                patch.poll_secs.is_touched(),
                patch.poll_secs.value().map(i64::from),
                patch.restore_height.is_touched(),
                restore_height,
                synced_height,
                patch.is_history_complete,
            ],
        )
        .referring_to(WALLET, wallet_id)?;
        Ok(())
    }
}
