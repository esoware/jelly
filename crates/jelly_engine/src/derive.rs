use std::sync::Arc;

use jelly_core::{CoreError, KeyMaterial, KeySource};
use jelly_keypair::{parse_path, purpose_of};
use jelly_store::AddressRow;
use jelly_vault::EntryId;
use zeroize::Zeroizing;

use crate::session::Session;

pub(crate) fn expected_address(session: &Session, row: &AddressRow) -> Result<String, CoreError> {
    let entry = session.entry(row.chain);
    let spec = entry.spec();
    match row.source {
        KeySource::Derived { ref path } => {
            let bip32_path = parse_path(path.as_str())?;
            let script = spec.resolve_script(purpose_of(&bip32_path), row.script_kind)?;
            let key = session.seed().key_material_at(spec.key_kind, &bip32_path)?;
            Ok(entry.address(&key, script)?)
        }
        KeySource::Imported { ref vault_entry } => {
            let script = spec.resolve_script(None, row.script_kind)?;
            Ok(entry.address(&imported_key(session, vault_entry)?, script)?)
        }
        KeySource::Subaddress { major, minor } => {
            Ok(entry.subaddress(session.account_key(row.chain)?, major, minor)?)
        }
    }
}

/// A row is only a claim. The address its key produces is the proof.
fn verify_row(session: &Session, row: &AddressRow) -> Result<(), CoreError> {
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
    let unproven: Vec<AddressRow> = {
        let proven_rows = session.proven_rows.read();
        rows.iter().filter(|row| proven_rows.get(&row.id) != Some(row)).cloned().collect()
    };
    if unproven.is_empty() {
        return Ok(rows);
    }
    session
        .derive(move |session| {
            for row in unproven {
                verify_row(session, &row)?;
                // The vault can lose a standalone key while the wallet is open.
                if !matches!(row.source, KeySource::Imported { .. }) {
                    session.proven_rows.write().insert(row.id, row);
                }
            }
            Ok::<_, CoreError>(())
        })
        .await?;
    Ok(rows)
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

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, DerivationPath};

    use super::*;
    use crate::fixtures::{harness, seed_wallet};

    #[tokio::test]
    async fn a_proven_row_that_reads_differently_is_checked_again() {
        let harness = harness().await;
        let engine = &harness.engine;
        let wallet = seed_wallet(engine, "proven").await;
        engine.add_address(ChainId::Bitcoin, None, None).await.unwrap();
        let session = engine.inner.session.current().unwrap();
        let rows = engine.inner.store.list_addresses(wallet.id, None).await.unwrap();
        for _ in 0..2 {
            assert_eq!(verify_rows(&session, rows.clone()).await.unwrap(), rows);
        }

        let address = String::from("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4");
        let source = KeySource::Derived { path: DerivationPath::new("m/84'/0'/0'/0/1") };
        for tampered in [
            AddressRow { address, ..rows[0].clone() },
            AddressRow { source, ..rows[0].clone() },
            AddressRow { chain: ChainId::Litecoin, ..rows[0].clone() },
        ] {
            let refused = verify_rows(&session, vec![tampered]).await;
            assert!(matches!(refused, Err(CoreError::AddressMismatch { .. })), "{refused:?}");
        }
    }

    #[tokio::test]
    async fn a_standalone_key_that_left_the_vault_fails_the_next_listing() {
        let harness = harness().await;
        let engine = &harness.engine;
        seed_wallet(engine, "keys").await;
        let added = engine.create_imported_address(ChainId::Ethereum, None, None).await.unwrap();
        engine.list_addresses(None).await.unwrap();

        let KeySource::Imported { vault_entry } = added.source else { panic!("{added:?}") };
        let entry = EntryId::parse(&vault_entry).unwrap();
        let session = engine.inner.session.current().unwrap();
        session.vault_write(move |vault| vault.remove(entry)).await.unwrap();
        engine.list_addresses(None).await.unwrap_err();
    }
}
