use jelly_core::{ChainId, ChainSyncProgress, PassphrasePolicy, WalletColor};
use rusqlite::{Row, params};

use crate::codec::{self, Column};
use crate::error::{Classify as _, StoreError};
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

    SET_CHAIN_ENABLED =
        "INSERT INTO wallet_chain_state (wallet_id, chain, enabled) VALUES (?1, ?2, ?3) \
         ON CONFLICT (wallet_id, chain) DO UPDATE SET enabled = excluded.enabled";

    SET_POLL_SECS =
        "INSERT INTO wallet_chain_state (wallet_id, chain, poll_secs) VALUES (?1, ?2, ?3) \
         ON CONFLICT (wallet_id, chain) DO UPDATE SET poll_secs = excluded.poll_secs";

    SET_RESTORE_HEIGHT =
        "INSERT INTO wallet_chain_state (wallet_id, chain, restore_height) VALUES (?1, ?2, ?3) \
         ON CONFLICT (wallet_id, chain) DO UPDATE SET restore_height = excluded.restore_height";

    /// A pass that read no address saw no tip.
    SET_CHAIN_PROGRESS =
        "INSERT INTO wallet_chain_state (wallet_id, chain, tip_height, is_history_complete) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (wallet_id, chain) DO UPDATE SET \
           tip_height = COALESCE(excluded.tip_height, tip_height), \
           is_history_complete = excluded.is_history_complete";

    LIST_CHAIN_STATE =
        "SELECT chain, enabled, poll_secs, restore_height, tip_height, is_history_complete \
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

/// The tip of an adopted wallet, whose history was lost. A new wallet has none.
const LOST_HISTORY: u64 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChainStateRow {
    pub chain: ChainId,
    pub enabled: bool,
    pub poll_secs: Option<u32>,
    pub restore_height: Option<u64>,
    pub tip_height: Option<u64>,
    pub is_history_complete: bool,
}

impl ChainStateRow {
    /// Whether the history has to be read again from the start, whatever a scan kept outside the
    /// database says.
    pub fn has_lost_history(&self) -> bool {
        self.tip_height == Some(LOST_HISTORY)
    }
}

const COLOR: Column = Column::new(WALLET, "color");
const PASSPHRASE_POLICY: Column = Column::new(WALLET_SETTINGS, "passphrase_policy");
const STATE_CHAIN: Column = Column::new(CHAIN_STATE, "chain");
const POLL_SECS: Column = Column::new(CHAIN_STATE, "poll_secs");
const RESTORE_HEIGHT: Column = Column::new(CHAIN_STATE, "restore_height");
const TIP_HEIGHT: Column = Column::new(CHAIN_STATE, "tip_height");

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
        tip_height: codec::optional_int(row, TIP_HEIGHT)?,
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
        ChainId::ALL.into_iter().try_for_each(|chain| {
            self.set_chain_progress(*id, ChainSyncProgress::at_tip(chain, LOST_HISTORY, false))
        })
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

    pub(crate) fn set_chain_enabled(
        &self,
        wallet_id: i64,
        chain: ChainId,
        is_enabled: bool,
    ) -> Result<(), StoreError> {
        let values = params![wallet_id, chain.as_str(), is_enabled];
        sql::run(self.connection, SET_CHAIN_ENABLED, values).referring_to(WALLET, wallet_id)?;
        Ok(())
    }

    pub(crate) fn set_poll_secs(
        &self,
        wallet_id: i64,
        chain: ChainId,
        poll_secs: Option<u32>,
    ) -> Result<(), StoreError> {
        let values = params![wallet_id, chain.as_str(), poll_secs];
        sql::run(self.connection, SET_POLL_SECS, values).referring_to(WALLET, wallet_id)?;
        Ok(())
    }

    pub(crate) fn set_restore_height(
        &self,
        wallet_id: i64,
        chain: ChainId,
        height: Option<u64>,
    ) -> Result<(), StoreError> {
        let height = codec::optional_u64_to_db(height, RESTORE_HEIGHT)?;
        let values = params![wallet_id, chain.as_str(), height];
        sql::run(self.connection, SET_RESTORE_HEIGHT, values).referring_to(WALLET, wallet_id)?;
        Ok(())
    }

    pub(crate) fn set_chain_progress(
        &self,
        wallet_id: i64,
        progress: ChainSyncProgress,
    ) -> Result<(), StoreError> {
        let ChainSyncProgress { chain, tip_height, is_history_complete, .. } = progress;
        let tip_height = codec::optional_u64_to_db(tip_height, TIP_HEIGHT)?;
        let values = params![wallet_id, chain.as_str(), tip_height, is_history_complete];
        sql::run(self.connection, SET_CHAIN_PROGRESS, values).referring_to(WALLET, wallet_id)?;
        Ok(())
    }
}
