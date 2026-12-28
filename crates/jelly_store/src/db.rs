//! Each read runs in a deferred transaction, so a history page and its group members see
//! one snapshot.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use jelly_core::{Clock, DatabasePart};
use parking_lot::Mutex;
use rusqlite::{Connection, ErrorCode, OpenFlags, Params, TransactionBehavior, ffi};

use crate::error::StoreError;
use crate::salvage::salvage;
use crate::schema;
use crate::store::Writer;
use crate::token;

pub(crate) const DB_FILE: &str = "jelly.sqlite";

const DAMAGED_PREFIX: &str = "jelly.damaged.";
const DAMAGED_SUFFIX: &str = ".sqlite";
pub(crate) const LOG_SUFFIX: &str = "-wal";
const BACKUP_PREFIX: &str = "jelly.v";
const BACKUP_SUFFIX: &str = ".sqlite";

/// There while a damaged database is being replaced, so that a replacement that is empty because
/// of a crash isn't taken for one that was emptied later.
const REBUILD_MARK: &str = "jelly.rebuilding";

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const JOURNAL_SIZE_LIMIT_BYTES: i64 = 67_108_864;
const IDLE_READERS: usize = 2;
const STATEMENT_CACHE_CAPACITY: usize = 80;

/// What the replacement lacks exists only in the file at `moved_to`, except balances and history,
/// which sync again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovered {
    No,
    Rebuilt { moved_to: PathBuf, lost: BTreeSet<DatabasePart> },
}

#[derive(Debug)]
pub(crate) struct ReadPool {
    idle: Mutex<Vec<Connection>>,
    path: PathBuf,
}

impl ReadPool {
    pub(crate) fn directory(&self) -> &Path {
        self.path.parent().expect("the database is inside the data directory")
    }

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
    let path = directory.join(DB_FILE);
    // Read now so a broken clock fails the open, not the first write.
    let now_unix_secs = clock.now_secs()?;

    let mark = directory.join(REBUILD_MARK);
    finish_move(directory, &path)?;
    let (mut writer, mut moved_to) = match open_checked(&path) {
        Ok(connection) => (connection, None),
        Err(StoreError::Corrupt) => {
            if let Err(error) = fs::write(&mark, b"") {
                tracing::warn!(target: "jelly::store", %error, "a rebuild was not marked");
            }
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
    let (version, supported) = schema::versions(&writer, schema::MIGRATIONS)?;
    let is_new = version == 0 && moved_to.is_none();
    if is_new {
        moved_to = last_damaged(directory)?;
    }
    // An earlier rebuild copied that file already, and everything stored since is gone.
    let is_outdated = is_new && !mark.exists();
    let mut idle = Vec::with_capacity(IDLE_READERS);
    for _ in 0..IDLE_READERS {
        idle.push(open_reader(&path)?);
    }
    // Outside the match, so a failed migration isn't taken for a damaged file. Last, because it
    // stamps the file, and a failure past the stamp would leave a rebuild unreported.
    let fill = |connection: &Connection| match &moved_to {
        Some(damaged) => {
            let lost = salvage(damaged, &Writer { connection, now_unix_secs })?;
            Ok(if is_outdated { DatabasePart::ALL.into_iter().collect() } else { lost })
        }
        None => Ok(BTreeSet::new()),
    };
    if (1..supported).contains(&version) {
        back_up(&writer, directory, version);
    }
    let lost = schema::migrate(&mut writer, schema::MIGRATIONS, fill, token::adopt_listed)?;
    match fs::remove_file(&mark) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            tracing::warn!(target: "jelly::store", %error, "the mark of a rebuild was not removed");
        }
        Ok(()) | Err(_) => {}
    }
    let recovered =
        moved_to.map_or(Recovered::No, |moved_to| Recovered::Rebuilt { moved_to, lost });
    Ok((writer, ReadPool { idle: Mutex::new(idle), path }, recovered))
}

/// Keeps the file as the last version left it, for a migration that turns out to be wrong. Without
/// room for the copy, the wallet still opens.
fn back_up(connection: &Connection, directory: &Path, version: u32) {
    let copied = remove_backups(directory).and_then(|()| {
        let path = directory.join(format!("{BACKUP_PREFIX}{version}{BACKUP_SUFFIX}"));
        let name = path.to_str().ok_or(StoreError::Internal { context: "a path is not text" })?;
        connection.execute("VACUUM INTO ?1", [name])?;
        Ok(())
    });
    if let Err(error) = copied {
        tracing::warn!(target: "jelly::store", %error, "the database was not copied before an update");
    }
}

/// A copy keeps what is deleted from the database later.
pub(crate) fn remove_backups(directory: &Path) -> Result<(), StoreError> {
    let failed =
        |source| StoreError::Io { context: "removing an old copy of the database", source };
    for entry in fs::read_dir(directory).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let is_backup = entry.file_name().to_str().is_some_and(|name| {
            name.strip_prefix(BACKUP_PREFIX)
                .and_then(|rest| rest.strip_suffix(BACKUP_SUFFIX))
                .is_some_and(|version| version.parse::<u32>().is_ok())
        });
        if is_backup {
            fs::remove_file(entry.path()).map_err(failed)?;
        }
    }
    Ok(())
}

/// Every error path drops the connection so the caller can move the file aside.
fn open_checked(path: &Path) -> Result<Connection, StoreError> {
    if is_emptied(path)? {
        return Err(StoreError::Corrupt);
    }
    let connection = open_writer(path)?;
    match quick_check(&connection)? {
        Condition::Whole => return Ok(connection),
        Condition::StaleIndex => rebuild_indexes(&connection)?,
        Condition::Damaged => return Err(StoreError::Corrupt),
        Condition::Unread => {
            return Err(StoreError::Io {
                context: "checking the database",
                source: io::Error::other("a page could not be read"),
            });
        }
    }
    if quick_check(&connection)? == Condition::Whole {
        tracing::warn!(target: "jelly::store", "the wallet database's indexes were rebuilt");
        Ok(connection)
    } else {
        Err(StoreError::Corrupt)
    }
}

/// Leaves it to a rebuild where that would hide or refuse something.
///
/// An index is built from its table, so a row that only the index still names would vanish without
/// a word. And while a unique index was stale, a row can have been stored a second time, which that
/// index refuses.
fn rebuild_indexes(connection: &Connection) -> Result<(), StoreError> {
    let tables = names(connection, "SELECT name FROM pragma_table_list WHERE wr = 0", [])?;
    for table in tables {
        if has_lost_rows(connection, &table)? {
            return Err(StoreError::Corrupt);
        }
    }
    connection.execute_batch("REINDEX").map_err(|error| match error.sqlite_error_code() {
        Some(ErrorCode::ConstraintViolation) => StoreError::Corrupt,
        _ => error.into(),
    })
}

/// Whether an index names a row that `table`, which has row ids, lacks. A partial index is left
/// out, since a query can't scan it alone.
pub(crate) fn has_lost_rows(connection: &Connection, table: &str) -> Result<bool, StoreError> {
    let sql = "SELECT name FROM pragma_index_list(?1) WHERE partial = 0";
    for index in names(connection, sql, [table])? {
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM (SELECT rowid AS id FROM {table} INDEXED BY {index}) \
               WHERE id NOT IN (SELECT rowid FROM {table} NOT INDEXED))"
        );
        if connection.query_row(&sql, [], |row| row.get(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn names(
    connection: &Connection,
    sql: &str,
    params: impl Params,
) -> Result<Vec<String>, StoreError> {
    let mut statement = connection.prepare(sql)?;
    let names = statement.query_map(params, |row| row.get(0))?;
    Ok(names.collect::<Result<_, _>>()?)
}

/// `SQLite` opens an empty file as a new database. One a rebuild left behind is new.
fn is_emptied(path: &Path) -> Result<bool, StoreError> {
    let is_empty = match fs::metadata(path) {
        Ok(found) => found.is_file() && found.len() == 0,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(source) => return Err(StoreError::Io { context: "looking for the database", source }),
    };
    let directory = path.parent().expect("the database is inside the data directory");
    Ok(is_empty && last_damaged(directory)?.is_none())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Condition {
    Whole,
    /// The pages are whole and only an index and its table differ. Writing to a file that is damaged
    /// any other way could take a page that a table still uses.
    StaleIndex,
    Damaged,
    /// The disk failed, which says nothing about the file.
    Unread,
}

fn quick_check(connection: &Connection) -> Result<Condition, StoreError> {
    let mut statement = connection.prepare("PRAGMA quick_check")?;
    let problems =
        statement.query_map([], |row| row.get(0))?.collect::<Result<Vec<String>, _>>()?;
    Ok(condition(&problems))
}

/// The check answers in text only.
fn condition(problems: &[String]) -> Condition {
    let is_about_an_index = |problem: &String| {
        problem.starts_with("wrong # of entries in index ")
            || problem.contains(" missing from index ")
            || problem.starts_with("non-unique entry in index ")
    };
    if matches!(problems, [only] if only.eq_ignore_ascii_case("ok")) {
        Condition::Whole
    } else if problems.iter().any(|problem| has_read_error(problem)) {
        Condition::Unread
    } else if !problems.is_empty() && problems.iter().all(is_about_an_index) {
        Condition::StaleIndex
    } else {
        Condition::Damaged
    }
}

fn has_read_error(problem: &str) -> bool {
    const PRIMARY_CODE: i32 = 0xff;
    problem
        .split_once("error code=")
        .and_then(|(_, code)| code.split(|c: char| !c.is_ascii_digit()).next()?.parse::<i32>().ok())
        .is_some_and(|code| code & PRIMARY_CODE == ffi::SQLITE_IOERR)
}

/// Never over an earlier one, which can be the only copy of what it holds.
fn move_damaged_aside(path: &Path, now_unix_secs: i64) -> Result<PathBuf, StoreError> {
    let moved_to = (now_unix_secs..=i64::MAX)
        .map(|unix_secs| {
            path.with_file_name(format!("{DAMAGED_PREFIX}{unix_secs}{DAMAGED_SUFFIX}"))
        })
        .find(|candidate| !candidate.exists())
        .expect("a directory holds fewer files than there are seconds");
    move_aside(path, &moved_to)?;
    move_sidecars(path, &moved_to)?;
    Ok(moved_to)
}

fn move_sidecars(path: &Path, moved_to: &Path) -> Result<(), StoreError> {
    for suffix in [LOG_SUFFIX, "-shm"] {
        move_aside(&sidecar(path, suffix), &sidecar(moved_to, suffix))?;
    }
    Ok(())
}

/// Moves the write-ahead log after its database where a crash came between the two. `SQLite`
/// deletes one it finds beside a new file.
///
/// A log written after the move belongs to a later database that someone deleted.
fn finish_move(directory: &Path, path: &Path) -> Result<(), StoreError> {
    let log = sidecar(path, LOG_SUFFIX);
    if path.exists() || !log.exists() {
        return Ok(());
    }
    let Some((moved_at_unix_secs, moved_to)) = damaged_files(directory)?.into_iter().max() else {
        return Ok(());
    };
    let written_at = fs::metadata(&log).and_then(|found| found.modified()).map_err(|source| {
        StoreError::Io { context: "reading the write-ahead log of a database", source }
    })?;
    let written_at_unix_secs = written_at
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since_epoch| i64::try_from(since_epoch.as_secs()).ok());
    let is_its_log = written_at_unix_secs.is_some_and(|written| written <= moved_at_unix_secs + 1);
    if is_its_log && !sidecar(&moved_to, LOG_SUFFIX).exists() {
        move_sidecars(path, &moved_to)?;
    }
    Ok(())
}

/// The file moved aside by a rebuild that didn't finish.
fn last_damaged(directory: &Path) -> Result<Option<PathBuf>, StoreError> {
    Ok(damaged_files(directory)?.into_iter().max().map(|(_, path)| path))
}

/// Each with the time in its name.
fn damaged_files(directory: &Path) -> Result<Vec<(i64, PathBuf)>, StoreError> {
    let unreadable =
        |source| StoreError::Io { context: "looking for a database moved aside", source };
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let moved_at_unix_secs = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(DAMAGED_PREFIX)?.strip_suffix(DAMAGED_SUFFIX))
            .and_then(|unix_secs| unix_secs.parse::<i64>().ok());
        if let Some(moved_at_unix_secs) = moved_at_unix_secs {
            found.push((moved_at_unix_secs, entry.path()));
        }
    }
    Ok(found)
}

pub(crate) fn sidecar(path: &Path, suffix: &str) -> PathBuf {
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
    use super::{Condition, DB_FILE, STATEMENT_CACHE_CAPACITY, condition, open_writer};
    use crate::sql::shipped_statements;

    #[test]
    fn only_a_check_that_names_nothing_but_indexes_allows_a_repair_in_place() {
        for (problems, expected) in [
            (vec!["ok"], Condition::Whole),
            (
                vec![
                    "wrong # of entries in index idx_txs_chain_txid",
                    "row 7 missing from index idx_txs_wallet_time",
                ],
                Condition::StaleIndex,
            ),
            (
                vec![
                    "wrong # of entries in index idx_txs_chain_txid",
                    "CHECK constraint failed in txs",
                ],
                Condition::Damaged,
            ),
            (vec!["Tree 9 page 9: btreeInitPage() returns error code 11"], Condition::Damaged),
            (vec!["Page 288: never used"], Condition::Damaged),
            (vec!["Tree 9 page 12: unable to get the page. error code=266"], Condition::Unread),
            (vec!["Tree 9 page 12: unable to get the page. error code=11"], Condition::Damaged),
            (vec![], Condition::Damaged),
        ] {
            let reported: Vec<String> = problems.iter().copied().map(str::to_owned).collect();
            assert_eq!(condition(&reported), expected, "{problems:?}");
        }
    }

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
