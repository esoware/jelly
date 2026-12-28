//! Copies what a damaged file still answers into its replacement. Balances and history sync again,
//! so only what exists nowhere else is copied.
//!
//! A scan stops at the first bad page, so rows are looked up one at a time.

use std::collections::BTreeSet;
use std::path::Path;

use jelly_core::{
    ChainId, CursorBytes, CursorScope, DatabasePart, PassphrasePolicy, ReservationSlot,
};
use rusqlite::{Connection, OpenFlags, Params, Row, config::DbConfig, params};

use crate::address::{self, AddressRow, NewAddress};
use crate::codec::{self, Column};
use crate::contact::NewContact;
use crate::db;
use crate::error::{Refusal, StoreError};
use crate::store::{Reader, Writer};
use crate::tx::TxNoteRow;
use crate::wallet;

/// The version that added `is_backed_up`, `has_unchecked_scripts`, `reference`, and the notes.
const NEW_COLUMNS_IN: i64 = 6;

/// A damaged file can name any id as its highest.
const MAX_SCANNED_ID: i64 = 1 << 16;

const CHAIN_STATE: &str = "SELECT enabled, poll_secs, restore_height FROM wallet_chain_state \
                           WHERE wallet_id = ?1 AND chain = ?2";

const RESERVATION: &str =
    "SELECT cursor FROM scan_cursors WHERE address_id = ?1 AND namespace = ?2";

const POLL_SECS: Column = Column::new("chain state", "poll_secs");
const RESTORE_HEIGHT: Column = Column::new("chain state", "restore_height");
const CONTACT_CHAIN: Column = Column::new("contact", "chain");

struct Salvage<'a> {
    damaged: Reader<'a>,
    /// Older files lack the tables and columns that later steps added.
    version: i64,
    fresh: &'a Writer<'a>,
    lost: BTreeSet<DatabasePart>,
}

/// Answers with the parts that couldn't be copied whole. `path` isn't written to.
pub(crate) fn salvage(
    path: &Path,
    fresh: &Writer<'_>,
) -> Result<BTreeSet<DatabasePart>, StoreError> {
    let connection = match open_damaged(path) {
        Ok(connection) => connection,
        Err(error) => {
            tracing::warn!(
                target: "jelly::store",
                %error,
                "nothing could be read from the damaged database"
            );
            return Ok(DatabasePart::ALL.into_iter().collect());
        }
    };
    let version = connection.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap_or(0);
    let damaged = Reader { connection: &connection };
    let mut salvage = Salvage { damaged, version, fresh, lost: BTreeSet::new() };
    let wallet_ids = salvage.wallets()?;
    let address_ids = salvage.addresses(&wallet_ids)?;
    salvage.reservations(&address_ids)?;
    salvage.contacts(&wallet_ids)?;
    salvage.notes(&wallet_ids)?;
    salvage.tokens(&wallet_ids)?;
    salvage.endpoints()?;
    Ok(salvage.lost)
}

/// Reads the write-ahead log without checkpointing it, so both files stay as the damage left them.
fn open_damaged(path: &Path) -> Result<Connection, StoreError> {
    let has_log = db::sidecar(path, db::LOG_SUFFIX).exists();
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags)?;
    // Without a log to keep, the close removes the empty one it opened.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, has_log)?;
    connection.pragma_update(None, "query_only", true)?;
    connection.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
    Ok(connection)
}

impl<'a> Salvage<'a> {
    fn wallets(&mut self) -> Result<Vec<i64>, StoreError> {
        let mut copied = Vec::new();
        for id in self.ids("wallets", DatabasePart::Wallets) {
            let wallet =
                self.row(DatabasePart::Wallets, "wallets", id, ", 1 AS is_backed_up", wallet::map);
            let Some(wallet) = wallet else { continue };
            // The vault tells which passphrase opens it.
            let policy = self
                .read(DatabasePart::Wallets, |damaged| damaged.get_wallet_settings(id))
                .map_or(PassphrasePolicy::Prompt, |settings| settings.passphrase_policy);
            if !self.write(DatabasePart::Wallets, |fresh| fresh.adopt_wallet(&wallet, policy))? {
                continue;
            }
            copied.push(id);
            for chain in ChainId::ALL {
                let state = self.read(DatabasePart::Wallets, |damaged| {
                    first(damaged.connection, CHAIN_STATE, params![id, chain.as_str()], |row| {
                        Ok((
                            row.get("enabled")?,
                            codec::optional_int(row, POLL_SECS)?,
                            codec::optional_int(row, RESTORE_HEIGHT)?,
                        ))
                    })
                });
                if let Some((is_enabled, poll_secs, restore_height)) = state {
                    self.write(DatabasePart::Wallets, |fresh| {
                        fresh.set_chain_enabled(id, chain, is_enabled)?;
                        fresh.set_poll_secs(id, chain, poll_secs)?;
                        fresh.set_restore_height(id, chain, restore_height)
                    })?;
                }
            }
        }
        Ok(copied)
    }

    fn addresses(&mut self, wallet_ids: &[i64]) -> Result<Vec<i64>, StoreError> {
        const PART: DatabasePart = DatabasePart::Addresses;
        self.note_lost_rows(PART, "addresses");
        let mut copied = Vec::new();
        for id in self.ids("addresses", PART) {
            // An older file kept no trace of a check that failed.
            let missing = ", chain = 'ton' AS has_unchecked_scripts";
            let Some(row) = self.row(PART, "addresses", id, missing, address::map) else {
                continue;
            };
            let AddressRow {
                wallet_id,
                chain,
                address,
                source,
                script_kind,
                derivation_index,
                label,
                has_unchecked_scripts,
                ..
            } = row;
            if !wallet_ids.contains(&wallet_id) {
                self.lost.insert(DatabasePart::Wallets);
                continue;
            }
            let new = NewAddress {
                wallet_id,
                chain,
                address,
                source,
                script_kind,
                derivation_index,
                label,
            };
            let has_copied = self.write(PART, |fresh| {
                fresh.insert_address_as(Some(id), &new)?;
                fresh.set_unchecked_scripts(id, has_unchecked_scripts)
            })?;
            if has_copied {
                copied.push(id);
            }
        }
        Ok(copied)
    }

    fn reservations(&mut self, address_ids: &[i64]) -> Result<(), StoreError> {
        const PART: DatabasePart = DatabasePart::Sends;
        for &address_id in address_ids {
            for slot in ReservationSlot::ALL {
                let payload = self.read(PART, |damaged| {
                    let key = params![address_id, slot.as_str()];
                    first(damaged.connection, RESERVATION, key, |row| {
                        Ok(CursorBytes::new(row.get("cursor")?))
                    })
                });
                if let Some(payload) = payload {
                    let scope = CursorScope::Address(address_id);
                    self.write(PART, |fresh| fresh.reserve(scope, slot, &payload))?;
                }
            }
        }
        Ok(())
    }

    fn contacts(&mut self, wallet_ids: &[i64]) -> Result<(), StoreError> {
        const PART: DatabasePart = DatabasePart::Contacts;
        self.note_lost_rows(PART, "contacts");
        for id in self.ids("contacts", PART) {
            let contact = self.row(PART, "contacts", id, ", '' AS reference", |row| {
                Ok(NewContact {
                    wallet_id: row.get("wallet_id")?,
                    chain: codec::wire(row, CONTACT_CHAIN, ChainId::parse)?,
                    address: row.get("address")?,
                    reference: row.get("reference")?,
                    name: row.get("name")?,
                    note: row.get("note")?,
                })
            });
            if let Some(contact) = contact.filter(|contact| wallet_ids.contains(&contact.wallet_id))
            {
                self.write(PART, |fresh| fresh.insert_contact(&contact).map(drop))?;
            }
        }
        Ok(())
    }

    fn notes(&mut self, wallet_ids: &[i64]) -> Result<(), StoreError> {
        const PART: DatabasePart = DatabasePart::Notes;
        if self.version < NEW_COLUMNS_IN {
            return Ok(());
        }
        for &wallet_id in wallet_ids {
            let notes = self.read(PART, |damaged| damaged.list_tx_notes(wallet_id));
            for TxNoteRow { txid, note } in notes.into_iter().flatten() {
                self.write(PART, |fresh| fresh.set_tx_note(wallet_id, &txid, Some(&note)))?;
            }
        }
        Ok(())
    }

    fn tokens(&mut self, wallet_ids: &[i64]) -> Result<(), StoreError> {
        const PART: DatabasePart = DatabasePart::Tokens;
        const ADDED_IN: i64 = 4;
        if self.version < ADDED_IN {
            return Ok(());
        }
        self.note_lost_rows(PART, "custom_tokens");
        for &wallet_id in wallet_ids {
            let tokens = self.read(PART, |damaged| damaged.list_tokens(wallet_id));
            for token in tokens.into_iter().flatten() {
                self.write(PART, |fresh| fresh.insert_token(wallet_id, &token))?;
            }
            let hidden = self.read(PART, |damaged| damaged.hidden_tokens(wallet_id));
            for token in hidden.into_iter().flatten() {
                self.write(PART, |fresh| fresh.set_token_hidden(wallet_id, token, true))?;
            }
        }
        Ok(())
    }

    fn endpoints(&mut self) -> Result<(), StoreError> {
        const PART: DatabasePart = DatabasePart::Endpoints;
        const PINS_KEYED_BY_PORT_IN: i64 = 2;
        let endpoints = self.read(PART, Reader::list_endpoints);
        for (chain, endpoint) in endpoints.into_iter().flatten() {
            self.write(PART, |fresh| {
                fresh.set_endpoint_enabled(chain, &endpoint.url, endpoint.is_enabled)?;
                fresh.set_endpoint_pinned(chain, &endpoint.url, endpoint.is_pinned)
            })?;
        }
        // An older pin is recorded again at the next connection.
        if self.version >= PINS_KEYED_BY_PORT_IN {
            let pins = self.read(PART, Reader::list_pins);
            for pin in pins.into_iter().flatten() {
                self.write(PART, |fresh| fresh.put_pin(&pin))?;
            }
        }
        Ok(())
    }

    /// Reading a table says nothing about a row that only an index still names, and neither does an
    /// index that can't be read.
    fn note_lost_rows(&mut self, part: DatabasePart, table: &'static str) {
        if matches!(db::has_lost_rows(self.damaged.connection, table), Ok(true)) {
            self.lost.insert(part);
        }
    }

    /// Every id the table can have handed out.
    fn ids(
        &mut self,
        table: &'static str,
        part: DatabasePart,
    ) -> impl Iterator<Item = i64> + use<> {
        let connection = self.damaged.connection;
        let handed_out = connection.query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = ?1",
            [table],
            |row| row.get::<_, i64>(0),
        );
        let highest = connection.query_row(&format!("SELECT max(id) FROM {table}"), [], |row| {
            row.get::<_, Option<i64>>(0)
        });
        let last = match (handed_out, highest) {
            (Ok(handed_out), Ok(highest)) => handed_out.max(highest.unwrap_or(0)),
            (Ok(id), Err(_)) | (Err(_), Ok(Some(id))) => id,
            // A table that never held a row has no sequence either.
            (Err(rusqlite::Error::QueryReturnedNoRows), Ok(None)) => 0,
            (Err(_), Ok(None) | Err(_)) => {
                self.lost.insert(part);
                let is_there = connection.prepare(&format!("SELECT id FROM {table}")).is_ok();
                if is_there { MAX_SCANNED_ID } else { 0 }
            }
        };
        1..=last.min(MAX_SCANNED_ID)
    }

    /// `missing` selects what stands for the column that an older file lacks.
    fn row<T>(
        &mut self,
        part: DatabasePart,
        table: &'static str,
        id: i64,
        missing: &'static str,
        map: impl FnOnce(&Row<'_>) -> Result<T, StoreError>,
    ) -> Option<T> {
        let missing = if self.version < NEW_COLUMNS_IN { missing } else { "" };
        let sql = format!("SELECT *{missing} FROM {table} WHERE id = ?1");
        self.read(part, |damaged| first(damaged.connection, &sql, params![id], map))
    }

    /// A row that isn't there is no loss.
    fn read<T>(
        &mut self,
        part: DatabasePart,
        read: impl FnOnce(&Reader<'a>) -> Result<T, StoreError>,
    ) -> Option<T> {
        match read(&self.damaged) {
            Ok(found) => Some(found),
            Err(StoreError::NotFound { .. }) => None,
            Err(_) => {
                self.lost.insert(part);
                None
            }
        }
    }

    /// Whether the replacement took it. A row it refuses is lost, and a full disk fails the whole
    /// copy.
    fn write(
        &mut self,
        part: DatabasePart,
        write: impl FnOnce(&Writer<'_>) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        match write(self.fresh) {
            Ok(()) => Ok(true),
            Err(error) if error.refusal() == Refusal::Unwritable => Err(error),
            Err(_) => {
                self.lost.insert(part);
                Ok(false)
            }
        }
    }
}

fn first<T, P: Params>(
    connection: &Connection,
    sql: &str,
    params: P,
    map: impl FnOnce(&Row<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let mut statement = connection.prepare_cached(sql)?;
    let mut rows = statement.query(params)?;
    let row = rows.next()?.ok_or_else(|| StoreError::not_found("damaged row", 0))?;
    map(row)
}
