use jelly_core::Amount;
use rusqlite::{Connection, TransactionBehavior, params};

use crate::codec;
use crate::error::StoreError;

pub(crate) type Migration = fn(&Connection) -> rusqlite::Result<()>;

/// `user_version` counts the steps a file has run.
///
/// A shipped step never changes. A schema change appends one, and `tests/golden` records
/// the schema each version builds. Steps run with foreign keys off, so a step that deletes
/// a row must delete its children too.
pub(crate) const MIGRATIONS: &[Migration] = &[
    |connection| connection.execute_batch(V1),
    |connection| connection.execute_batch(V2),
    |connection| {
        connection.execute_batch(V3)?;
        drop_placeholders(connection)
    },
    |connection| connection.execute_batch(V4),
    |connection| connection.execute_batch(V5),
    |connection| connection.execute_batch(V6),
    |connection| connection.execute_batch(V7),
];

const V1: &str = "
CREATE TABLE wallets (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  name       TEXT    NOT NULL,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  color      TEXT NOT NULL DEFAULT '#71717a'
    CHECK (color GLOB '#[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]')
) STRICT;

CREATE TABLE wallet_settings (
  wallet_id         INTEGER PRIMARY KEY REFERENCES wallets(id) ON DELETE CASCADE,
  passphrase_policy TEXT    NOT NULL CHECK (passphrase_policy IN ('none','stored','prompt')),
  account_index    INTEGER NOT NULL DEFAULT 0 CHECK (account_index >= 0)
) STRICT;

CREATE TABLE wallet_chain_state (
  wallet_id             INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain                 TEXT    NOT NULL,
  enabled               INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
  poll_secs             INTEGER CHECK (poll_secs IS NULL OR poll_secs > 0),
  restore_height INTEGER CHECK (restore_height IS NULL OR restore_height >= 0),
  synced_height         INTEGER CHECK (synced_height IS NULL OR synced_height >= 0),
  PRIMARY KEY (wallet_id, chain)
) STRICT, WITHOUT ROWID;

CREATE TABLE addresses (
  id               INTEGER PRIMARY KEY AUTOINCREMENT,
  wallet_id        INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain            TEXT    NOT NULL,
  address          TEXT    NOT NULL,
  key_source       TEXT    NOT NULL CHECK (key_source IN ('derived','imported','subaddress')),
  derivation_path  TEXT,
  vault_entry      TEXT,
  subaddress_major     INTEGER CHECK (subaddress_major IS NULL OR subaddress_major >= 0),
  subaddress_minor     INTEGER CHECK (subaddress_minor IS NULL OR subaddress_minor >= 0),
  script_kind      TEXT CHECK (script_kind IS NULL OR script_kind IN
    ('p2tr','p2wpkh','p2sh_p2wpkh','p2pkh','ton_v5r1','ton_v4r2','ton_v3r2')),
  derivation_index INTEGER CHECK (derivation_index IS NULL OR derivation_index >= 0),
  label            TEXT,
  created_at       INTEGER NOT NULL,
  CHECK (
    (key_source = 'derived'
       AND derivation_path IS NOT NULL AND vault_entry IS NULL
       AND subaddress_major IS NULL AND subaddress_minor IS NULL)
    OR (key_source = 'imported'
       AND vault_entry IS NOT NULL AND derivation_path IS NULL
       AND subaddress_major IS NULL AND subaddress_minor IS NULL)
    OR (key_source = 'subaddress'
       AND subaddress_major IS NOT NULL AND subaddress_minor IS NOT NULL
       AND derivation_path IS NULL AND vault_entry IS NULL)
  ),
  UNIQUE (wallet_id, chain, address)
) STRICT;

CREATE TABLE balances (
  address_id INTEGER NOT NULL REFERENCES addresses(id) ON DELETE CASCADE,
  asset      TEXT    NOT NULL,
  amount     BLOB    NOT NULL CHECK (length(amount) = 16),
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (address_id, asset)
) STRICT, WITHOUT ROWID;

CREATE TABLE txs (
  id           INTEGER PRIMARY KEY,
  wallet_id    INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  address_id   INTEGER NOT NULL REFERENCES addresses(id) ON DELETE CASCADE,
  chain        TEXT    NOT NULL,
  asset        TEXT    NOT NULL,
  txid         TEXT    NOT NULL,
  direction    TEXT    NOT NULL CHECK (direction IN ('incoming','outgoing','self')),
  outcome      TEXT    NOT NULL CHECK (outcome IN ('success','failed','replaced','unknown')),
  detection    TEXT    NOT NULL CHECK (detection IN ('full','balance_delta')),
  amount       BLOB    NOT NULL CHECK (length(amount) = 16),
  fee          BLOB    CHECK (fee IS NULL OR length(fee) = 16),
  rent         BLOB    CHECK (rent IS NULL OR length(rent) = 16),
  counterparty TEXT,
  pays_for     TEXT,
  height       INTEGER CHECK (height IS NULL OR height >= 0),
  timestamp    INTEGER,
  created_at   INTEGER NOT NULL,
  sort_time    INTEGER NOT NULL GENERATED ALWAYS AS (COALESCE(timestamp, created_at)) STORED,
  UNIQUE (address_id, asset, txid)
) STRICT;
CREATE INDEX idx_txs_wallet_time ON txs (wallet_id, sort_time DESC, id DESC);
CREATE INDEX idx_txs_chain_txid ON txs (chain, txid);

CREATE TABLE scan_cursors (
  address_id INTEGER NOT NULL REFERENCES addresses(id) ON DELETE CASCADE,
  namespace  TEXT    NOT NULL,
  cursor     BLOB    NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (address_id, namespace)
) STRICT, WITHOUT ROWID;

CREATE TABLE endpoint_overrides (
  chain   TEXT    NOT NULL,
  url     TEXT    NOT NULL,
  display TEXT    NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
  pinned  INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0,1)),
  PRIMARY KEY (chain, url)
) STRICT, WITHOUT ROWID;

CREATE TABLE endpoint_health (
  chain                TEXT    NOT NULL,
  url                  TEXT    NOT NULL,
  score_permille       INTEGER NOT NULL CHECK (score_permille BETWEEN 0 AND 1000),
  successes            INTEGER NOT NULL CHECK (successes >= 0),
  failures             INTEGER NOT NULL CHECK (failures >= 0),
  consecutive_failures INTEGER NOT NULL CHECK (consecutive_failures >= 0),
  latency_ms           INTEGER CHECK (latency_ms IS NULL OR latency_ms >= 0),
  last_success         INTEGER,
  last_failure         INTEGER,
  last_error           TEXT,
  PRIMARY KEY (chain, url)
) STRICT, WITHOUT ROWID;

CREATE TABLE tls_pins (
  chain       TEXT    NOT NULL,
  host        TEXT    NOT NULL,
  spki_sha256 BLOB    NOT NULL CHECK (length(spki_sha256) = 32),
  first_seen  INTEGER NOT NULL,
  PRIMARY KEY (chain, host)
) STRICT, WITHOUT ROWID;

CREATE TABLE contacts (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  wallet_id  INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain      TEXT    NOT NULL,
  address    TEXT    NOT NULL,
  name       TEXT    NOT NULL CHECK (length(name) > 0),
  note       TEXT,
  created_at INTEGER NOT NULL,
  UNIQUE (wallet_id, chain, address)
) STRICT;
";

/// Keys TLS pins by port. A pin from before keeps port 0, which no connection dials, and still
/// covers every port of its host that has no pin of its own.
const V2: &str = "
ALTER TABLE tls_pins RENAME TO tls_pins_v1;

CREATE TABLE tls_pins (
  chain       TEXT    NOT NULL,
  host        TEXT    NOT NULL,
  port        INTEGER NOT NULL CHECK (port BETWEEN 0 AND 65535),
  spki_sha256 BLOB    NOT NULL CHECK (length(spki_sha256) = 32),
  first_seen  INTEGER NOT NULL,
  PRIMARY KEY (chain, host, port)
) STRICT, WITHOUT ROWID;

INSERT INTO tls_pins (chain, host, port, spki_sha256, first_seen)
  SELECT chain, host, 0, spki_sha256, first_seen FROM tls_pins_v1;

DROP TABLE tls_pins_v1;
";

/// Keeps each fee on only the address that paid it, where these chains gave it to every address.
///
/// A row doesn't say which address paid, so the sending row that lost the most keeps it, since
/// coin selection spends the largest coin first. Zcash rereads every transaction it cached and
/// records the fee where it belongs, so only a failed send keeps its zero.
const V3: &str = "
UPDATE txs SET fee = NULL
WHERE chain IN ('bitcoin', 'litecoin', 'dogecoin', 'bitcoin_cash', 'zcash') AND fee IS NOT NULL
  AND (chain = 'zcash' AND outcome <> 'failed'
    OR id IS NOT (SELECT paid.id FROM txs paid
      WHERE paid.chain = txs.chain AND paid.txid = txs.txid
        AND paid.wallet_id = txs.wallet_id AND paid.asset = txs.asset
        AND paid.direction IN ('outgoing', 'self') AND paid.fee IS NOT NULL
      ORDER BY paid.amount DESC, paid.id LIMIT 1));
";

/// A removed token keeps its rows in `txs` and `balances`, so it stays in `hidden_assets` until
/// it's added again.
const V4: &str = "
CREATE TABLE custom_tokens (
  wallet_id INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain     TEXT    NOT NULL,
  contract  TEXT    NOT NULL,
  decimals  INTEGER NOT NULL CHECK (decimals BETWEEN 0 AND 38),
  name      TEXT    NOT NULL CHECK (length(name) > 0),
  symbol    TEXT    NOT NULL CHECK (length(symbol) > 0),
  logo      BLOB,
  color     TEXT
    CHECK (color GLOB '#[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'),
  CHECK ((logo IS NULL) = (color IS NULL)),
  PRIMARY KEY (wallet_id, chain, contract)
) STRICT;

CREATE TABLE hidden_assets (
  wallet_id INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  asset     TEXT    NOT NULL,
  PRIMARY KEY (wallet_id, asset)
) STRICT, WITHOUT ROWID;
";

/// Whether the last finished pass read all of the chain's history, which its height can't say. An
/// older file doesn't know, so each of its chains counts as loading until its next pass.
const V5: &str = "
ALTER TABLE wallet_chain_state ADD COLUMN is_history_complete INTEGER NOT NULL DEFAULT 0
  CHECK (is_history_complete IN (0,1));
";

/// `held` is a JSON object of amounts by reason. An empty `reference` says that there is none, and
/// a missing one that nobody looked. TON's servers name no block, so its heights stand in for one.
const V6: &str = "
ALTER TABLE balances ADD COLUMN held TEXT NOT NULL DEFAULT '{}';
ALTER TABLE txs ADD COLUMN has_stand_in_height INTEGER NOT NULL DEFAULT 0
  CHECK (has_stand_in_height IN (0,1));
ALTER TABLE txs ADD COLUMN replaced_txid TEXT;
ALTER TABLE txs ADD COLUMN is_cancel INTEGER NOT NULL DEFAULT 0 CHECK (is_cancel IN (0,1));
ALTER TABLE txs ADD COLUMN reference TEXT;
ALTER TABLE txs ADD COLUMN call TEXT;
UPDATE txs SET has_stand_in_height = 1 WHERE chain = 'ton' AND height IS NOT NULL;

ALTER TABLE contacts RENAME TO contacts_v5;
CREATE TABLE contacts (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  wallet_id  INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain      TEXT    NOT NULL,
  address    TEXT    NOT NULL,
  reference  TEXT    NOT NULL DEFAULT '',
  name       TEXT    NOT NULL CHECK (length(name) > 0),
  note       TEXT,
  created_at INTEGER NOT NULL,
  UNIQUE (wallet_id, chain, address, reference)
) STRICT;
INSERT INTO contacts (id, wallet_id, chain, address, name, note, created_at)
  SELECT id, wallet_id, chain, address, name, note, created_at FROM contacts_v5;
DELETE FROM sqlite_sequence WHERE name = 'contacts';
UPDATE sqlite_sequence SET name = 'contacts' WHERE name = 'contacts_v5';
DROP TABLE contacts_v5;
";

const V7: &str = "
CREATE INDEX idx_txs_unmined ON txs (wallet_id) WHERE height IS NULL;
CREATE INDEX idx_txs_replaced ON txs (chain, replaced_txid) WHERE replaced_txid IS NOT NULL;
CREATE INDEX idx_txs_chain_time ON txs (wallet_id, chain, sort_time DESC, id DESC);
";

/// Drops the balance-delta placeholders that earlier builds stored beside the transaction they
/// stand for. A sync pass could judge a balance before the previous pass's rows landed.
///
/// A transaction takes the placeholder with the lowest height at or above its own that moved the
/// balance by as much the same way. One recorded five minutes or more after the transaction
/// stands for another change, since a change waited ten minutes before it became a placeholder.
fn drop_placeholders(connection: &Connection) -> rusqlite::Result<()> {
    // Without it, every lookup below scans the address's whole history.
    connection.execute_batch(
        "CREATE INDEX v3_placeholders ON txs (address_id, asset) \
         WHERE detection = 'balance_delta' AND outcome = 'unknown'",
    )?;
    let mut stored = connection.prepare(
        "SELECT t.address_id, t.asset, t.txid, t.direction, t.amount, t.fee, t.height FROM txs t \
         WHERE t.detection = 'full' AND t.direction IN ('incoming', 'outgoing') \
           AND t.height IS NOT NULL \
           AND EXISTS (SELECT 1 FROM txs p \
             WHERE p.address_id = t.address_id AND p.asset = t.asset \
               AND p.detection = 'balance_delta' AND p.outcome = 'unknown') \
         ORDER BY t.id",
    )?;
    let mut transactions = Vec::new();
    for row in stored.query_map([], |row| {
        let direction: String = row.get(3)?;
        let amount = codec::amount_from_blob(&row.get::<_, Vec<u8>>(4)?);
        let fee = row
            .get::<_, Option<Vec<u8>>>(5)?
            .map_or(Some(Amount::ZERO), |fee| codec::amount_from_blob(&fee));
        let moved = if direction == "incoming" {
            amount
        } else {
            amount.zip(fee).and_then(|(amount, fee)| amount.checked_add(fee))
        };
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            direction,
            moved,
            row.get::<_, i64>(6)?,
        ))
    })? {
        transactions.push(row?);
    }
    let mut drop_placeholder = connection.prepare(
        "DELETE FROM txs WHERE id = (SELECT p.id FROM txs p \
           WHERE p.address_id = ?1 AND p.asset = ?2 AND p.direction = ?3 AND p.amount = ?4 \
             AND p.height >= ?5 AND p.detection = 'balance_delta' AND p.outcome = 'unknown' \
             AND p.created_at < 300 + (SELECT created_at FROM txs \
               WHERE address_id = ?1 AND asset = ?2 AND txid = ?6) \
           ORDER BY p.height, p.id LIMIT 1)",
    )?;
    for (address_id, asset, txid, direction, moved, height) in transactions {
        if let Some(moved) = moved {
            drop_placeholder.execute(params![
                address_id,
                asset,
                direction,
                codec::amount_to_blob(moved),
                height,
                txid
            ])?;
        }
    }
    drop((stored, drop_placeholder));
    connection.execute_batch("DROP INDEX v3_placeholders")
}

pub(crate) struct Versions {
    pub(crate) found: u32,
    pub(crate) supported: u32,
}

/// `user_version` sits in the file header, so reading it parses no schema.
pub(crate) fn versions(
    connection: &Connection,
    migrations: &[Migration],
) -> Result<Versions, StoreError> {
    let stamp: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let found = u32::try_from(stamp)
        .map_err(|_| StoreError::Decode { entity: "pragma", column: "user_version" })?;
    let supported = u32::try_from(migrations.len()).expect("a handful of migrations");
    if found > supported {
        return Err(StoreError::SchemaTooNew { found, supported });
    }
    Ok(Versions { found, supported })
}

pub(crate) fn migrate(
    connection: &mut Connection,
    migrations: &[Migration],
) -> Result<(), StoreError> {
    let failed = |error| StoreError::sqlite("migrating the schema", error);
    // With foreign keys on, dropping a rebuilt table's original cascades into its children.
    // The pragma is a no-op inside a transaction.
    connection.pragma_update(None, "foreign_keys", false).map_err(failed)?;
    // Immediate, so another connection can't migrate between this read and the commit.
    let transaction =
        connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(failed)?;
    let Versions { found, supported } = versions(&transaction, migrations)?;
    if found < supported {
        tracing::info!(target: "jelly::store", found, supported, "migrating the wallet database");
        for migration in &migrations[found as usize..] {
            migration(&transaction).map_err(failed)?;
        }
        let mut check = transaction.prepare("PRAGMA foreign_key_check").map_err(failed)?;
        if check.exists([]).map_err(failed)? {
            return Err(StoreError::Internal { context: "a migration left a dangling reference" });
        }
        transaction.pragma_update(None, "user_version", supported).map_err(failed)?;
    }
    transaction.commit().map_err(failed)?;
    connection.pragma_update(None, "foreign_keys", true).map_err(failed)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use rusqlite::Connection;

    use super::{MIGRATIONS, Migration, migrate};
    use crate::error::StoreError;

    const PARENT_AND_CHILD: &str = "
        CREATE TABLE parent (id INTEGER PRIMARY KEY) STRICT;
        CREATE TABLE child (parent_id INTEGER NOT NULL REFERENCES parent(id) ON DELETE CASCADE) STRICT;
        INSERT INTO parent (id) VALUES (1);
        INSERT INTO child (parent_id) VALUES (1);
    ";

    /// Foreign keys on, so the rebuild test fails unless `migrate` turns them off.
    fn connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection.pragma_update(None, "foreign_keys", true).unwrap();
        connection
    }

    fn scalar(connection: &Connection, sql: &str) -> i64 {
        connection.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn schema(steps: &[Migration]) -> String {
        let mut connection = connection();
        migrate(&mut connection, steps).unwrap();
        let mut statement = connection
            .prepare(
                "SELECT sql FROM sqlite_master WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*' \
                 ORDER BY tbl_name, type DESC, name",
            )
            .unwrap();
        let statements: Vec<String> = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|sql| format!("{};\n", sql.unwrap()))
            .collect();
        statements.join("\n")
    }

    fn golden(version: usize) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/golden/v{version}.sql"))
    }

    #[test]
    #[ignore = "records the schema of a new version; run with --ignored after appending a step"]
    fn regenerate_golden() {
        for version in 1..=MIGRATIONS.len() {
            let path = golden(version);
            if !path.exists() {
                fs::write(&path, schema(&MIGRATIONS[..version])).unwrap();
            }
        }
    }

    #[test]
    fn every_version_still_builds_the_schema_it_shipped() {
        for version in 1..=MIGRATIONS.len() {
            let path = golden(version);
            let recorded = fs::read_to_string(&path).unwrap_or_else(|error| {
                panic!("read {}: {error}; record it with regenerate_golden", path.display())
            });
            assert_eq!(
                schema(&MIGRATIONS[..version]),
                recorded,
                "v{version} no longer builds its recorded schema; a shipped step never changes, \
                 so append one, or if v{version} hasn't shipped, delete its file and regenerate"
            );
        }
        let next = MIGRATIONS.len() + 1;
        assert!(!golden(next).exists(), "v{next} has a recorded schema but no step");
    }

    #[test]
    fn a_file_runs_only_the_steps_it_has_not_had() {
        let steps: [Migration; 2] = [
            |connection| connection.execute_batch("CREATE TABLE first (id INTEGER) STRICT;"),
            |connection| connection.execute_batch("CREATE TABLE second (id INTEGER) STRICT;"),
        ];
        let mut connection = connection();
        migrate(&mut connection, &steps[..1]).unwrap();
        assert_eq!(scalar(&connection, "PRAGMA user_version"), 1);

        migrate(&mut connection, &steps).unwrap();
        migrate(&mut connection, &steps).unwrap();
        assert_eq!(scalar(&connection, "PRAGMA user_version"), 2);
        assert_eq!(scalar(&connection, "PRAGMA foreign_keys"), 1);
    }

    #[test]
    fn a_failed_step_leaves_the_file_as_it_was() {
        let steps: [Migration; 3] = [
            |connection| connection.execute_batch("CREATE TABLE first (id INTEGER) STRICT;"),
            |connection| connection.execute_batch("CREATE TABLE second (id INTEGER) STRICT;"),
            |connection| connection.execute_batch("INSERT INTO missing VALUES (1);"),
        ];
        let mut connection = connection();
        migrate(&mut connection, &steps[..1]).unwrap();

        let error = migrate(&mut connection, &steps).expect_err("the last step fails");
        assert!(matches!(error, StoreError::Sqlite { .. }), "{error:?}");
        assert_eq!(scalar(&connection, "PRAGMA user_version"), 1);
        let second = "SELECT count(*) FROM sqlite_master WHERE name = 'second'";
        assert_eq!(scalar(&connection, second), 0);
    }

    #[test]
    fn rebuilding_a_table_keeps_the_rows_that_refer_to_it() {
        let steps: [Migration; 2] = [
            |connection| connection.execute_batch(PARENT_AND_CHILD),
            |connection| {
                connection.execute_batch(
                    "CREATE TABLE rebuilt (id INTEGER PRIMARY KEY, name TEXT) STRICT;
                     INSERT INTO rebuilt (id) SELECT id FROM parent;
                     DROP TABLE parent;
                     ALTER TABLE rebuilt RENAME TO parent;",
                )
            },
        ];
        let mut connection = connection();
        migrate(&mut connection, &steps).unwrap();

        assert_eq!(scalar(&connection, "SELECT count(*) FROM child"), 1);
        assert_eq!(scalar(&connection, "PRAGMA foreign_keys"), 1);
    }

    #[test]
    fn a_step_that_leaves_a_dangling_reference_is_refused() {
        let steps: [Migration; 2] = [
            |connection| connection.execute_batch(PARENT_AND_CHILD),
            |connection| connection.execute_batch("DELETE FROM parent;"),
        ];
        let mut connection = connection();
        migrate(&mut connection, &steps[..1]).unwrap();

        let error = migrate(&mut connection, &steps).expect_err("the child is left dangling");
        assert!(matches!(error, StoreError::Internal { .. }), "{error:?}");
        assert_eq!(scalar(&connection, "PRAGMA user_version"), 1);
        assert_eq!(scalar(&connection, "SELECT count(*) FROM parent"), 1);
    }

    /// A step that rebuilds one of these tables must carry over its `sqlite_sequence` row.
    #[test]
    fn a_deleted_rows_id_is_never_handed_out_again() {
        let inserts = [
            ("wallets", "(name, created_at, updated_at) VALUES ('next', 0, 0)"),
            (
                "addresses",
                "(wallet_id, chain, address, key_source, derivation_path, created_at) VALUES (1, 'bitcoin', 'next', 'derived', 'm/0', 0)",
            ),
            (
                "contacts",
                "(wallet_id, chain, address, name, created_at) VALUES (1, 'bitcoin', 'next', 'next', 0)",
            ),
        ]
        .map(|(table, values)| (table, format!("INSERT INTO {table} {values} RETURNING id")));
        let mut connection = connection();
        migrate(&mut connection, &MIGRATIONS[..1]).unwrap();
        connection
            .execute("INSERT INTO wallets (name, created_at, updated_at) VALUES ('kept', 0, 0)", [])
            .unwrap();
        let deleted = inserts.each_ref().map(|(table, insert)| {
            let id: i64 = connection.query_row(insert, [], |row| row.get(0)).unwrap();
            connection.execute(&format!("DELETE FROM {table} WHERE id = ?1"), [id]).unwrap();
            id
        });

        migrate(&mut connection, MIGRATIONS).unwrap();
        for ((table, insert), first) in inserts.iter().zip(deleted) {
            let second: i64 = connection.query_row(insert, [], |row| row.get(0)).unwrap();
            assert!(second > first, "{table}");
        }
    }
}
