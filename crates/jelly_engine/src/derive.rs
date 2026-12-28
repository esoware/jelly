use std::sync::Arc;

use jelly_core::{CoreError, KeyMaterial, KeySource, ScriptKind};
use jelly_keypair::{parse_path, purpose_of};
use jelly_store::AddressRow;
use jelly_vault::EntryId;
use zeroize::Zeroizing;

use crate::session::Session;

pub(crate) fn expected_address(session: &Session, row: &AddressRow) -> Result<String, CoreError> {
    let entry = session.entry(row.chain);
    match row.source {
        KeySource::Derived { .. } | KeySource::Imported { .. } => {
            Ok(entry.address(&resolve_key(session, row)?, script_of(session, row)?)?)
        }
        KeySource::Subaddress { major, minor } => {
            Ok(entry.subaddress(session.account_key(row.chain)?, major, minor)?)
        }
    }
}

/// `Some` exactly for a chain with script flavors.
pub(crate) fn script_of(
    session: &Session,
    row: &AddressRow,
) -> Result<Option<ScriptKind>, CoreError> {
    let purpose = match row.source {
        KeySource::Derived { ref path } => purpose_of(&parse_path(path.as_str())?),
        KeySource::Imported { .. } | KeySource::Subaddress { .. } => None,
    };
    Ok(session.entry(row.chain).spec().resolve_script(purpose, row.script_kind)?)
}

/// A row is only a claim. The address its key produces is the proof.
pub(crate) fn verify_row(session: &Session, row: &AddressRow) -> Result<(), CoreError> {
    if expected_address(session, row)? == row.address {
        Ok(())
    } else {
        Err(CoreError::AddressMismatch { address_id: row.id })
    }
}

pub(crate) async fn verify_rows(
    session: &Arc<Session>,
    rows: Vec<AddressRow>,
) -> Result<Vec<AddressRow>, CoreError> {
    if rows.is_empty() {
        return Ok(rows);
    }
    session
        .derive(move |session| {
            for row in &rows {
                verify_row(session, row)?;
            }
            Ok::<_, CoreError>(rows)
        })
        .await
}

/// Splits off the rows that no key of the open vault accounts for, so one damaged row doesn't hide
/// the others.
pub(crate) async fn split_rows(
    session: &Arc<Session>,
    rows: Vec<AddressRow>,
) -> Result<(Vec<AddressRow>, Vec<AddressRow>), CoreError> {
    session
        .derive(move |session| {
            Ok::<_, CoreError>(rows.into_iter().partition(|row| verify_row(session, row).is_ok()))
        })
        .await
}

pub(crate) fn resolve_key(session: &Session, row: &AddressRow) -> Result<KeyMaterial, CoreError> {
    match row.source {
        KeySource::Derived { ref path } => {
            let bip32_path = parse_path(path.as_str())?;
            let kind = session.entry(row.chain).spec().key_kind;
            Ok(session.seed().key_material_at(kind, &bip32_path)?)
        }
        KeySource::Imported { ref vault_entry } => imported_key(session, vault_entry),
        // The account's key spends from every subaddress.
        KeySource::Subaddress { .. } => {
            let account = session.account_key(row.chain)?;
            let secret = account.with_bytes(|bytes| Zeroizing::new(bytes.to_vec()));
            Ok(KeyMaterial::new(account.kind(), secret))
        }
    }
}

fn imported_key(session: &Session, vault_entry: &str) -> Result<KeyMaterial, CoreError> {
    let entry = EntryId::parse(vault_entry)?;
    session.vault_read(|vault| vault.key_material(entry))
}
