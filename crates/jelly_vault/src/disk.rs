//! Windows inherits the directory's permissions. A vault's confidentiality rests on its
//! encryption, not on file permissions.

use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::error::VaultError;
use crate::vault_file::VaultFile;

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

/// Best effort. A power cut can take back a rename that was already reported done, so a whole vault
/// can hold the only copy of a key and stays for [`crate::Vault::unlock`] to compare.
pub fn remove_leftovers(directory: &Path) {
    for leftover in leftovers(directory) {
        let is_partial = fs::read(&leftover).is_ok_and(|bytes| VaultFile::parse(&bytes).is_err());
        if is_partial {
            let _ = fs::remove_file(leftover);
        }
    }
}

/// What a write staged and never renamed.
pub(crate) fn leftovers(directory: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(directory).into_iter().flatten().flatten().filter_map(|entry| {
        let name = entry.file_name();
        let name = name.to_str()?;
        let is_staged = name.starts_with(STAGED_PREFIX) && name.ends_with(STAGED_SUFFIX);
        is_staged.then(|| entry.path())
    })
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

pub(crate) fn parent_of(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

/// Best effort. A failure only risks the rename not surviving an immediate power loss.
fn sync_rename(destination: &Path) {
    // Windows can't flush a directory, so this flushes the file under its new name, as PostgreSQL
    // does.
    let opened = if cfg!(windows) {
        fs::File::options().write(true).open(destination)
    } else {
        fs::File::open(parent_of(destination))
    };
    if let Err(error) = opened.and_then(|handle| handle.sync_all()) {
        tracing::warn!(target: "jelly::vault::disk", %error, "couldn't flush a rename to the disk");
    }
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
