//! Windows inherits the directory's permissions and gets no directory sync. Confidentiality
//! rests on the encryption, not on file permissions.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::Path;

use tempfile::NamedTempFile;

use crate::error::VaultError;

pub(crate) fn create(destination: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    let directory = parent_of(destination);
    stage(directory, bytes)?.persist_noclobber(destination).map_err(|error| {
        if error.error.kind() == ErrorKind::AlreadyExists {
            VaultError::AlreadyExists(destination.to_path_buf())
        } else {
            VaultError::io(destination, error.error)
        }
    })?;
    sync_dir(directory);
    Ok(())
}

pub(crate) fn write(destination: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    let directory = parent_of(destination);
    let staged = stage(directory, bytes)?
        .into_temp_path()
        .keep()
        .map_err(|error| VaultError::io(destination, error.error))?;
    // Not `persist`, which on Windows can't replace a file another program holds open.
    fs::rename(&staged, destination).map_err(|error| {
        let _ = fs::remove_file(&staged);
        VaultError::io(destination, error)
    })?;
    sync_dir(directory);
    Ok(())
}

pub(crate) fn remove_if_present(path: &Path) -> Result<(), VaultError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(VaultError::io(path, error)),
    }
}

fn stage(directory: &Path, bytes: &[u8]) -> Result<NamedTempFile, VaultError> {
    // The mode applies only to directories this creates.
    let mut directories = fs::DirBuilder::new();
    directories.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        directories.mode(0o700);
    }
    directories.create(directory).map_err(|error| VaultError::io(directory, error))?;

    let mut builder = tempfile::Builder::new();
    builder.prefix(".jelly-vault-").suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o600));
    }

    let mut staged =
        builder.tempfile_in(directory).map_err(|error| VaultError::io(directory, error))?;
    staged.write_all(bytes).map_err(|error| VaultError::io(staged.path(), error))?;
    staged.as_file().sync_all().map_err(|error| VaultError::io(staged.path(), error))?;
    Ok(staged)
}

fn parent_of(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

/// Best effort. A failure only risks the rename not surviving an immediate power loss.
#[cfg(unix)]
fn sync_dir(directory: &Path) {
    if let Err(error) = fs::File::open(directory).and_then(|handle| handle.sync_all()) {
        tracing::warn!(target: "jelly::vault::disk", %error, "couldn't fsync the vault directory");
    }
}

#[cfg(not(unix))]
const fn sync_dir(_directory: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_creates_missing_directories_and_replaces_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sub").join("wallet.vault");
        write(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        write(&path, b"second-and-longer").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second-and-longer");
    }

    /// Windows allows this for a handle that shares deletion if the rename asks for
    /// `FILE_RENAME_POSIX_SEMANTICS`, as `std::fs::rename` does and `MoveFileExW` doesn't.
    #[test]
    fn bug_write_replaces_a_file_another_reader_holds_open() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wallet.vault");
        write(&path, b"first").unwrap();

        let _reader = fs::File::open(&path).unwrap();
        let written = write(&path, b"second");
        assert!(written.is_ok(), "an open reader must not block a write: {written:?}");
        assert_eq!(fs::read(&path).unwrap(), b"second");
    }

    #[test]
    fn a_stage_never_touches_the_destination_and_an_abandoned_one_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wallet.vault");
        write(&path, b"original").unwrap();

        let staged = stage(directory.path(), b"replacement").unwrap();
        let staged_path = staged.path().to_path_buf();
        assert!(staged_path.exists());
        assert_ne!(staged_path, path);
        assert_eq!(fs::read(&path).unwrap(), b"original");
        drop(staged);

        assert_eq!(fs::read(&path).unwrap(), b"original");
        assert!(!staged_path.exists(), "an abandoned temp file must be cleaned up");
    }

    #[cfg(unix)]
    #[test]
    fn created_files_and_directories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("data");
        let path = directory.join("wallet.vault");
        write(&path, b"x").unwrap();
        assert_eq!(fs::metadata(&directory).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
