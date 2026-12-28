//! Windows inherits the directory's permissions. A vault's confidentiality rests on its
//! encryption, not on file permissions.

use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::error::VaultError;
use crate::vault_file::VaultFile;

const TARGET: &str = "jelly::vault::disk";

const STAGED_PREFIX: &str = ".jelly-";
const STAGED_SUFFIX: &str = ".tmp";

pub(crate) fn create(destination: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    let directory = parent_of(destination);
    let staged = stage(directory, bytes).map_err(|error| VaultError::io(destination, error))?;
    staged.persist_noclobber(destination).map_err(|error| {
        if error.error.kind() == ErrorKind::AlreadyExists {
            VaultError::AlreadyExists(destination.to_path_buf())
        } else {
            VaultError::io(destination, error.error)
        }
    })?;
    sync_rename(destination);
    Ok(())
}

/// Atomic, and creates a missing file or directory.
pub fn replace_file(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = parent_of(destination);
    let staged = stage(directory, bytes)?.into_temp_path().keep().map_err(|error| error.error)?;
    // Not `persist`, which on Windows can't replace a file another program holds open.
    fs::rename(&staged, destination).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })?;
    sync_rename(destination);
    Ok(())
}

/// Removes what a crash left between writing a file and renaming it. Call before anything writes.
///
/// A power cut can also take back a rename that was already reported done, and then the leftover
/// is the newest copy of a vault. So one that is a whole vault goes only once the file at
/// `vault_path` was written after it.
pub fn remove_leftovers(directory: &Path, vault_path: impl Fn(&str) -> PathBuf) -> io::Result<()> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let is_leftover = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(STAGED_PREFIX) && name.ends_with(STAGED_SUFFIX));
        if !is_leftover {
            continue;
        }
        let leftover = entry.path();
        if let Ok(vault) = VaultFile::parse(&fs::read(&leftover)?)
            && !is_newer(&vault_path(&vault.wallet_id), &leftover)
        {
            tracing::warn!(
                target: TARGET,
                wallet_id = vault.wallet_id,
                "an unfinished write may hold the newest copy of a vault and was kept"
            );
            continue;
        }
        fs::remove_file(&leftover)?;
    }
    Ok(())
}

fn is_newer(file: &Path, than: &Path) -> bool {
    let written_at = |path: &Path| fs::metadata(path).and_then(|found| found.modified());
    matches!((written_at(file), written_at(than)), (Ok(file), Ok(than)) if file > than)
}

pub(crate) fn remove_if_present(path: &Path) -> Result<(), VaultError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VaultError::io(path, error)),
    }
}

fn stage(directory: &Path, bytes: &[u8]) -> io::Result<NamedTempFile> {
    // The mode applies only to directories this creates.
    let mut directories = fs::DirBuilder::new();
    directories.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        directories.mode(0o700);
    }
    directories.create(directory)?;

    let mut builder = tempfile::Builder::new();
    builder.prefix(STAGED_PREFIX).suffix(STAGED_SUFFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o600));
    }

    let mut staged = builder.tempfile_in(directory)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}

fn parent_of(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

/// Best effort. The file already has its new contents, and a failure only risks the rename not
/// surviving an immediate power loss.
fn sync_rename(destination: &Path) {
    if let Err(error) = flush_rename(destination) {
        tracing::warn!(target: TARGET, %error, "couldn't flush a rename to the disk");
    }
}

#[cfg(unix)]
fn flush_rename(destination: &Path) -> io::Result<()> {
    fs::File::open(parent_of(destination))?.sync_all()
}

/// Windows has no directory to flush. PostgreSQL's `durable_rename` flushes the file under its new
/// name too.
#[cfg(not(unix))]
fn flush_rename(destination: &Path) -> io::Result<()> {
    fs::File::options().write(true).open(destination)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_a_file_creates_missing_directories() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sub").join("wallet.vault");
        replace_file(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        replace_file(&path, b"second-and-longer").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second-and-longer");
    }

    #[test]
    fn a_write_that_cannot_be_flushed_is_still_done() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wallet.vault");
        flush_rename(&path).unwrap_err();
        replace_file(&path, b"first").unwrap();
        flush_rename(&path).unwrap();
        sync_rename(&directory.path().join("missing").join("wallet.vault"));
    }

    /// `std::fs::rename` asks Windows for `FILE_RENAME_POSIX_SEMANTICS`. `MoveFileExW` doesn't.
    #[test]
    fn bug_a_file_another_reader_holds_open_is_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wallet.vault");
        replace_file(&path, b"first").unwrap();

        let _reader = fs::File::open(&path).unwrap();
        let written = replace_file(&path, b"second");
        assert!(written.is_ok(), "an open reader must not block a write: {written:?}");
        assert_eq!(fs::read(&path).unwrap(), b"second");
    }

    #[cfg(unix)]
    #[test]
    fn created_files_and_directories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("data");
        let path = directory.join("wallet.vault");
        replace_file(&path, b"x").unwrap();
        assert_eq!(fs::metadata(&directory).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
