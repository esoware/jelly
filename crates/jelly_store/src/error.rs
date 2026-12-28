use std::io;

use jelly_core::{ClockError, CoreError};
use rusqlite::{ErrorCode, ffi};
use tokio::task::JoinError;

/// Messages never carry user data, so an id is an integer or an endpoint label, never an
/// address or URL.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("there is no {entity} with id {id}")]
    NotFound { entity: &'static str, id: String },

    #[error("this {entity} is already stored")]
    AlreadyExists { entity: &'static str },

    /// A cursor scope with no address row. A missing parent the caller named is
    /// [`StoreError::NotFound`].
    #[error("this {entity} refers to a row that isn't there")]
    MissingReference { entity: &'static str },

    #[error("the database refused this {entity}: {constraint}")]
    Rejected { entity: &'static str, constraint: String },

    #[error("the wallet database is schema v{found} but this build supports v{supported}")]
    SchemaTooNew { found: u32, supported: u32 },

    #[error("the wallet database is damaged")]
    Corrupt,

    #[error("another program is holding the wallet database")]
    Busy,

    #[error("the disk is full")]
    DiskFull,

    #[error("the wallet database can't be written to")]
    ReadOnly,

    #[error("the {entity} column {column} holds a value this build doesn't recognize")]
    Decode { entity: &'static str, column: &'static str },

    #[error("the {entity} {column} total overflowed")]
    Overflow { entity: &'static str, column: &'static str },

    #[error("a file operation failed while {context}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("the system clock is unusable")]
    Clock(#[from] ClockError),

    #[error("SQLite failed while {context}")]
    Sqlite {
        context: &'static str,
        #[source]
        source: rusqlite::Error,
    },

    #[error("the wallet database didn't behave as its schema promises: {context}")]
    Internal { context: &'static str },

    #[error("a storage task didn't finish")]
    Task(#[from] JoinError),
}

/// What trying a refused write again can expect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Passing,
    /// The database takes no write at all until something outside Jelly changes.
    Unwritable,
    /// The database never takes these rows.
    Final,
}

impl StoreError {
    pub fn refusal(&self) -> Refusal {
        match *self {
            Self::DiskFull | Self::ReadOnly | Self::Io { .. } => Refusal::Unwritable,
            Self::Sqlite { ref source, .. } => match source.sqlite_error_code() {
                Some(
                    ErrorCode::SystemIoFailure
                    | ErrorCode::CannotOpen
                    | ErrorCode::PermissionDenied,
                ) => Refusal::Unwritable,
                _ => Refusal::Passing,
            },
            Self::NotFound { .. }
            | Self::MissingReference { .. }
            | Self::Rejected { .. }
            | Self::Overflow { .. } => Refusal::Final,
            Self::AlreadyExists { .. }
            | Self::SchemaTooNew { .. }
            | Self::Corrupt
            | Self::Busy
            | Self::Decode { .. }
            | Self::Clock(_)
            | Self::Internal { .. }
            | Self::Task(_) => Refusal::Passing,
        }
    }

    pub(crate) fn not_found(entity: &'static str, id: i64) -> Self {
        Self::NotFound { entity, id: id.to_string() }
    }

    /// The only place that recognizes a damaged, locked, or unwritable file.
    pub(crate) fn sqlite(context: &'static str, source: rusqlite::Error) -> Self {
        match source.sqlite_error_code() {
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => Self::Corrupt,
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Self::Busy,
            Some(ErrorCode::DiskFull) => Self::DiskFull,
            Some(ErrorCode::ReadOnly) => Self::ReadOnly,
            _ => Self::Sqlite { context, source },
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(source: rusqlite::Error) -> Self {
        Self::sqlite("running a statement", source)
    }
}

impl From<StoreError> for CoreError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound { entity, id } => Self::NotFound { entity, id },
            StoreError::AlreadyExists { entity } => Self::AlreadyExists { entity },
            other @ (StoreError::MissingReference { .. }
            | StoreError::Rejected { .. }
            | StoreError::SchemaTooNew { .. }
            | StoreError::Corrupt
            | StoreError::Busy
            | StoreError::DiskFull
            | StoreError::ReadOnly
            | StoreError::Decode { .. }
            | StoreError::Overflow { .. }
            | StoreError::Io { .. }
            | StoreError::Clock(_)
            | StoreError::Sqlite { .. }
            | StoreError::Internal { .. }
            | StoreError::Task(_)) => Self::storage("the wallet database", other),
        }
    }
}

pub(crate) trait Classify<T> {
    /// `entity` reaches the message, so it's schema text, never caller input.
    fn constrained(self, entity: &'static str) -> Result<T, StoreError>;

    /// Use where the caller named the parent.
    fn referring_to(self, entity: &'static str, id: i64) -> Result<T, StoreError>;
}

impl<T> Classify<T> for Result<T, StoreError> {
    fn constrained(self, entity: &'static str) -> Self {
        self.map_err(|error| {
            let StoreError::Sqlite { source, .. } = &error else {
                return error;
            };
            match source.sqlite_extended_error_code() {
                Some(ffi::SQLITE_CONSTRAINT_UNIQUE | ffi::SQLITE_CONSTRAINT_PRIMARYKEY) => {
                    StoreError::AlreadyExists { entity }
                }
                Some(ffi::SQLITE_CONSTRAINT_CHECK | ffi::SQLITE_CONSTRAINT_NOTNULL) => {
                    // SQLite ends the message with the constraint's text.
                    let tail = if let rusqlite::Error::SqliteFailure(_, Some(message)) = source {
                        message.split_once(": ").map(|(_, tail)| tail)
                    } else {
                        None
                    };
                    StoreError::Rejected {
                        entity,
                        constraint: tail.unwrap_or("unnamed").to_owned(),
                    }
                }
                _ => error,
            }
        })
    }

    fn referring_to(self, entity: &'static str, id: i64) -> Self {
        self.map_err(|error| {
            if let StoreError::Sqlite { source, .. } = &error
                && source.sqlite_extended_error_code() == Some(ffi::SQLITE_CONSTRAINT_FOREIGNKEY)
            {
                StoreError::not_found(entity, id)
            } else {
                error
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use jelly_core::{ClockError, CoreError, ErrorCode as CoreCode};
    use rusqlite::{ErrorCode, ffi};

    use super::{Classify as _, Refusal, StoreError};

    fn failure(code: ErrorCode, extended: i32, message: &str) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            ffi::Error { code, extended_code: extended },
            Some(message.to_owned()),
        )
    }

    fn constraint(extended: i32, message: &str) -> Result<(), StoreError> {
        Err(StoreError::from(failure(ErrorCode::ConstraintViolation, extended, message)))
    }

    #[test]
    fn each_constraint_kind_is_told_apart() {
        let unique = constraint(ffi::SQLITE_CONSTRAINT_UNIQUE, "UNIQUE constraint failed: a.b")
            .constrained("wallet")
            .expect_err("unique");
        assert!(matches!(unique, StoreError::AlreadyExists { entity: "wallet" }), "{unique:?}");

        let primary = constraint(ffi::SQLITE_CONSTRAINT_PRIMARYKEY, "UNIQUE constraint failed")
            .constrained("wallet")
            .expect_err("primary key");
        assert!(matches!(primary, StoreError::AlreadyExists { .. }), "{primary:?}");

        let check = constraint(
            ffi::SQLITE_CONSTRAINT_CHECK,
            "CHECK constraint failed: kind IN ('seed','imported')",
        )
        .constrained("wallet")
        .expect_err("check");
        let StoreError::Rejected { entity, constraint } = check else {
            panic!("expected a rejection, got {check:?}");
        };
        assert_eq!(entity, "wallet");
        assert_eq!(constraint, "kind IN ('seed','imported')");
    }

    #[test]
    fn a_foreign_key_failure_can_be_reported_as_the_missing_row() {
        let error = constraint(ffi::SQLITE_CONSTRAINT_FOREIGNKEY, "FOREIGN KEY constraint failed")
            .referring_to("address", 404)
            .expect_err("missing");
        let StoreError::NotFound { entity, id } = error else {
            panic!("expected a missing row, got {error:?}");
        };
        assert_eq!(entity, "address");
        assert_eq!(id, "404");
    }

    #[test]
    fn a_damaged_locked_or_unwritable_file_is_told_apart_from_other_failures() {
        let corrupt =
            StoreError::from(failure(ErrorCode::DatabaseCorrupt, ffi::SQLITE_CORRUPT, "malformed"));
        assert!(matches!(corrupt, StoreError::Corrupt), "{corrupt:?}");

        let not_a_database =
            StoreError::from(failure(ErrorCode::NotADatabase, ffi::SQLITE_NOTADB, "not a db"));
        assert!(matches!(not_a_database, StoreError::Corrupt), "{not_a_database:?}");

        let busy = StoreError::from(failure(ErrorCode::DatabaseBusy, ffi::SQLITE_BUSY, "busy"));
        assert!(matches!(busy, StoreError::Busy), "{busy:?}");

        let locked =
            StoreError::from(failure(ErrorCode::DatabaseLocked, ffi::SQLITE_LOCKED, "locked"));
        assert!(matches!(locked, StoreError::Busy), "{locked:?}");

        let full = StoreError::from(failure(ErrorCode::DiskFull, ffi::SQLITE_FULL, "full"));
        assert!(matches!(full, StoreError::DiskFull), "{full:?}");

        let read_only =
            StoreError::from(failure(ErrorCode::ReadOnly, ffi::SQLITE_READONLY, "read only"));
        assert!(matches!(read_only, StoreError::ReadOnly), "{read_only:?}");

        let other = StoreError::from(rusqlite::Error::QueryReturnedNoRows);
        assert!(matches!(other, StoreError::Sqlite { .. }), "{other:?}");
    }

    #[test]
    fn a_refusal_says_whether_the_same_write_can_ever_succeed() {
        for (error, expected) in [
            (failure(ErrorCode::DiskFull, ffi::SQLITE_FULL, "full"), Refusal::Unwritable),
            (failure(ErrorCode::ReadOnly, ffi::SQLITE_READONLY, "read"), Refusal::Unwritable),
            (failure(ErrorCode::SystemIoFailure, ffi::SQLITE_IOERR, "io"), Refusal::Unwritable),
            (failure(ErrorCode::DatabaseBusy, ffi::SQLITE_BUSY, "busy"), Refusal::Passing),
            (failure(ErrorCode::OutOfMemory, ffi::SQLITE_NOMEM, "memory"), Refusal::Passing),
        ] {
            let error = StoreError::from(error);
            assert_eq!(error.refusal(), expected, "{error:?}");
        }
        let rejected = StoreError::Rejected { entity: "wallet", constraint: "kind".to_owned() };
        assert_eq!(rejected.refusal(), Refusal::Final);
        assert_eq!(StoreError::Clock(ClockError::OutOfRange).refusal(), Refusal::Passing);
    }

    #[test]
    fn a_missing_row_and_a_duplicate_are_answers_and_the_rest_is_storage() {
        let missing =
            CoreError::from(StoreError::NotFound { entity: "endpoint", id: "x".to_owned() });
        assert_eq!(missing.code(), CoreCode::NotFound);
        let duplicate = CoreError::from(StoreError::AlreadyExists { entity: "wallet" });
        assert_eq!(duplicate.code(), CoreCode::AlreadyExists);

        let failures = [
            StoreError::MissingReference { entity: "address" },
            StoreError::Rejected { entity: "wallet", constraint: "kind".to_owned() },
            StoreError::SchemaTooNew { found: 9, supported: 1 },
            StoreError::Corrupt,
            StoreError::Busy,
            StoreError::DiskFull,
            StoreError::ReadOnly,
            StoreError::Decode { entity: "wallet", column: "color" },
            StoreError::Overflow { entity: "balance", column: "amount" },
            StoreError::Io {
                context: "opening the database",
                source: io::Error::other("C:\\Users\\me\\jelly.sqlite is locked"),
            },
            StoreError::Internal { context: "a write returned no row" },
            StoreError::Clock(ClockError::OutOfRange),
        ];
        for failure in failures {
            let shown = failure.to_string();
            let storage = CoreError::from(failure);
            assert_eq!(storage.code(), CoreCode::Storage, "{shown}");
            let message = storage.to_string();
            for fragment in [".sqlite", ":\\", "/"] {
                assert!(!message.contains(fragment), "{fragment} reached the message: {message}");
            }
        }
    }
}
