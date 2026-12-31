//! Each read runs in a deferred transaction, so a history page and its group members see
//! one snapshot.

use std::fs::{self, File, TryLockError};
use std::io::{self, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jelly_core::Clock;
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use crate::error::StoreError;
use crate::{schema, token};

pub(crate) const DB_FILE: &str = "jelly.sqlite";

const LOCK_FILE: &str = "jelly.lock";
/// From before the last migration, in case that one turns out to have written wrong data.
pub(crate) const COPY_FILE: &str = "jelly.before-update.sqlite";
const DAMAGED_PREFIX: &str = "jelly.damaged.";
const DAMAGED_SUFFIX: &str = ".sqlite";

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const JOURNAL_SIZE_LIMIT_BYTES: i64 = 67_108_864;
const IDLE_READERS: usize = 2;
const STATEMENT_CACHE_CAPACITY: usize = 64;
const READ_AHEAD_BYTES: usize = 1 << 20;

/// The replacement starts empty. Balances and history re-sync, but everything else exists
/// only in the file at `moved_to`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovered {
    No,
    Rebuilt { moved_to: PathBuf },
}

#[derive(Debug)]
pub(crate) struct ReadPool {
    idle: Mutex<Vec<Connection>>,
    path: PathBuf,
    _lock: File,
}

impl ReadPool {
    pub(crate) fn read<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let pooled = self.idle.lock().pop();
        let connection = match pooled {
            Some(connection) => connection,
            None => open_reader(&self.path)?,
        };
        // A read never writes, so the rollback on drop is fine.
        let outcome = connection
            .unchecked_transaction()
            .map_err(StoreError::from)
            .and_then(|transaction| work(&transaction));
        let mut idle = self.idle.lock();
        if idle.len() < IDLE_READERS {
            idle.push(connection);
        }
        outcome
    }
}

/// Takes the write lock up front, so a transaction that reads first waits out
/// `BUSY_TIMEOUT` instead of failing to upgrade its read lock.
pub(crate) fn write<T>(
    writer: &mut Connection,
    work: impl FnOnce(&Connection) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let transaction = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let outcome = work(&transaction)?;
    transaction.commit()?;
    Ok(outcome)
}

/// Idle readers close first because a live reader can hold the log open. Another process
/// can still block the checkpoint, which only warns because the next open replays the log.
pub(crate) fn close(writer: &Connection, readers: &ReadPool) -> Result<(), StoreError> {
    readers.idle.lock().clear();
    writer.execute_batch("PRAGMA optimize;")?;
    let is_busy: bool =
        writer.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    if is_busy {
        tracing::warn!(
            target: "jelly::store",
            "the write-ahead log was left for the next open to replay"
        );
    }
    Ok(())
}

pub(crate) fn open(
    directory: &Path,
    clock: &dyn Clock,
) -> Result<(Connection, ReadPool, Recovered), StoreError> {
    fs::create_dir_all(directory)
        .map_err(|source| StoreError::Io { context: "creating the data directory", source })?;
    // Two processes would each rewrite a vault from memory, and one could erase a key that the
    // other just generated. A file system without locks gets none.
    let lock = File::create(directory.join(LOCK_FILE))
        .map_err(|source| StoreError::Io { context: "locking the data directory", source })?;
    if matches!(lock.try_lock(), Err(TryLockError::WouldBlock)) {
        return Err(StoreError::Busy);
    }
    let path = directory.join(DB_FILE);
    // Read now so a broken clock fails the open, not the first write.
    let now_unix_secs = clock.now_secs()?;

    // The check below asks for pages in tree order, which a cold disk answers one at a time. No
    // connection may be open yet, since closing the file drops SQLite's locks on Linux and macOS.
    if let Ok(file) = File::open(&path) {
        let mut pages = BufReader::with_capacity(READ_AHEAD_BYTES, file);
        let _ = io::copy(&mut pages, &mut io::sink());
    }

    let opened = match open_checked(&path) {
        // The check also reports a page that it failed to read just once.
        Err(StoreError::Corrupt) => open_checked(&path),
        opened => opened,
    };
    let (mut writer, mut moved_to) = match opened {
        Ok(connection) => (connection, None),
        Err(StoreError::Corrupt) => {
            let moved_to = move_damaged_aside(&path, now_unix_secs)?;
            tracing::warn!(
                target: "jelly::store",
                "the wallet database was unusable and was replaced"
            );
            // If a fresh file fails too, the directory is at fault.
            (open_checked(&path)?, Some(moved_to))
        }
        Err(other) => return Err(other),
    };
    let versions = schema::versions(&writer, schema::MIGRATIONS)?;
    if versions.found == 0 && moved_to.is_none() {
        moved_to = last_damaged(directory)?;
    }
    let mut idle = Vec::with_capacity(IDLE_READERS);
    for _ in 0..IDLE_READERS {
        idle.push(open_reader(&path)?);
    }
    if (1..versions.supported).contains(&versions.found) {
        let copy = directory.join(COPY_FILE);
        let _ = fs::remove_file(&copy);
        if let Err(error) = writer.execute("VACUUM INTO ?1", [copy.to_str()]) {
            tracing::warn!(target: "jelly::store", %error, "no copy was kept from before an update");
            let _ = fs::remove_file(&copy);
        }
    }
    // Outside the match, so a failed migration isn't taken for a damaged file. Last, because it
    // stamps the file, and a failure past the stamp would leave a rebuild unreported.
    schema::migrate(&mut writer, schema::MIGRATIONS)?;
    token::adopt_listed(&writer)?;
    let recovered = moved_to.map_or(Recovered::No, |moved_to| Recovered::Rebuilt { moved_to });
    Ok((writer, ReadPool { idle: Mutex::new(idle), path, _lock: lock }, recovered))
}

/// Every error path drops the connection so the caller can move the file aside.
fn open_checked(path: &Path) -> Result<Connection, StoreError> {
    let connection = open_writer(path)?;
    let check: String = connection.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
    if !check.eq_ignore_ascii_case("ok") {
        return Err(StoreError::Corrupt);
    }
    Ok(connection)
}

fn move_damaged_aside(path: &Path, now_unix_secs: i64) -> Result<PathBuf, StoreError> {
    let moved_to = path.with_file_name(format!("{DAMAGED_PREFIX}{now_unix_secs}{DAMAGED_SUFFIX}"));
    move_aside(path, &moved_to)?;
    for suffix in ["-wal", "-shm"] {
        move_aside(&sidecar(path, suffix), &sidecar(&moved_to, suffix))?;
    }
    Ok(moved_to)
}

/// The file moved aside by a rebuild that didn't finish.
fn last_damaged(directory: &Path) -> Result<Option<PathBuf>, StoreError> {
    let unreadable =
        |source| StoreError::Io { context: "looking for a database moved aside", source };
    let mut last = None;
    for entry in fs::read_dir(directory).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let moved_at_unix_secs = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(DAMAGED_PREFIX)?.strip_suffix(DAMAGED_SUFFIX))
            .and_then(|unix_secs| unix_secs.parse::<i64>().ok());
        if let Some(moved_at_unix_secs) = moved_at_unix_secs {
            last = last.max(Some((moved_at_unix_secs, entry.path())));
        }
    }
    Ok(last.map(|(_, path)| path))
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

fn move_aside(from: &Path, to: &Path) -> Result<(), StoreError> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(StoreError::Io { context: "moving an unusable database aside", source }),
    }
}

/// `synchronous = FULL` instead of WAL's usual NORMAL, because a lost commit can forget a
/// broadcast or rewind a cursor. `fullfsync` gets it past the drive's cache on macOS, where a
/// plain fsync stops.
fn open_writer(path: &Path) -> Result<Connection, StoreError> {
    let connection = Connection::open(path)
        .map_err(|error| StoreError::sqlite("opening the database", error))?;
    connection.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    connection.busy_timeout(BUSY_TIMEOUT)?;
    // The pragmas below parse the schema, and a newer build's may not parse. Refusing it
    // here keeps it from being taken for a damaged file.
    schema::versions(&connection, schema::MIGRATIONS)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "fullfsync", true)?;
    connection.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT_BYTES)?;
    // Otherwise a deleted wallet's addresses stay in the file until their pages are used again.
    connection.pragma_update(None, "secure_delete", true)?;
    Ok(connection)
}

/// `query_only` instead of a read-only handle, which can't recover the write-ahead log.
fn open_reader(path: &Path) -> Result<Connection, StoreError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags)
        .map_err(|error| StoreError::sqlite("opening the database for reading", error))?;
    connection.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "query_only", true)?;
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::{DB_FILE, STATEMENT_CACHE_CAPACITY, open_writer};
    use crate::sql::shipped_statements;

    #[test]
    fn the_cache_holds_every_statement_this_crate_prepares() {
        let shipped = shipped_statements().len();
        assert!(
            shipped <= STATEMENT_CACHE_CAPACITY,
            "{shipped} statements ship, the cache holds {STATEMENT_CACHE_CAPACITY}"
        );
    }

    #[test]
    fn bug_a_commit_is_flushed_past_the_drive_cache_on_macos() {
        let scratch = tempfile::tempdir().unwrap();
        let writer = open_writer(&scratch.path().join(DB_FILE)).unwrap();
        let is_full_fsync: bool =
            writer.query_row("PRAGMA fullfsync", [], |row| row.get(0)).unwrap();
        assert!(
            is_full_fsync,
            "a commit has to survive a power loss, so SQLite must use F_FULLFSYNC where it can"
        );
    }
}
