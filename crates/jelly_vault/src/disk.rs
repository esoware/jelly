//! Windows inherits the directory's permissions. A vault's confidentiality rests on its
//! encryption, not on file permissions.

use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;

use crate::error::VaultError;
use crate::vault_file::VaultFile;

const TARGET: &str = "jelly::vault::disk";

pub(crate) const STATE_EXTENSION: &str = "state";

const STAGED_PREFIX: &str = ".jelly-";
const STAGED_SUFFIX: &str = ".tmp";

pub(crate) fn create(destination: &Path, bytes: &[u8]) -> Result<(), VaultError> {
    let staged = stage(destination, bytes).map_err(|error| VaultError::io(destination, error))?;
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
    let staged = stage(destination, bytes)?.into_temp_path().keep().map_err(|error| error.error)?;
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
/// is the newest copy of a vault, perhaps with the only copy of a key. So one that is a whole vault
/// stays, and goes when [`crate::Vault::unlock`] finds all of it in the vault. The state beside a
/// vault holds sends that nothing else remembers, so one stays until the state was written after it,
/// while its vault is there.
pub fn remove_leftovers(directory: &Path) -> io::Result<()> {
    for (staged, leftover) in leftovers(directory)? {
        // Sealed under a key from the vault, so only the name says whose it is.
        if let Some((file, _)) = staged.rsplit_once('-')
            && let state = directory.join(file)
            && state.extension().is_some_and(|extension| extension == STATE_EXTENSION)
            && state.with_extension("").is_file()
            && !is_newer(&state, &leftover)
        {
            tracing::warn!(
                target: TARGET,
                file,
                "an unfinished write may hold the newest copy of the state beside a vault and was \
                 kept"
            );
            continue;
        }
        if let Ok(vault) = VaultFile::parse(&fs::read(&leftover)?) {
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

/// Each with its name between the affixes.
pub(crate) fn leftovers(directory: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let staged = name
            .to_str()
            .and_then(|name| name.strip_prefix(STAGED_PREFIX)?.strip_suffix(STAGED_SUFFIX));
        if let Some(staged) = staged {
            found.push((staged.to_owned(), entry.path()));
        }
    }
    Ok(found)
}

pub(crate) fn is_newer(file: &Path, than: &Path) -> bool {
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

/// The name carries the destination's, so [`remove_leftovers`] can tell what a leftover was for.
fn stage(destination: &Path, bytes: &[u8]) -> io::Result<NamedTempFile> {
    let directory = parent_of(destination);
    // The mode applies only to directories this creates.
    let mut directories = fs::DirBuilder::new();
    directories.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        directories.mode(0o700);
    }
    directories.create(directory)?;

    let mut prefix = OsString::from(STAGED_PREFIX);
    prefix.push(destination.file_name().unwrap_or_default());
    prefix.push("-");
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix).suffix(STAGED_SUFFIX);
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
    use std::time::{Duration, SystemTime};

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

    #[test]
    fn bug_leftover_state_goes_unless_it_may_be_the_newest_copy() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path();
        let vault = directory.join("wallet-1.vault");
        let state = directory.join("wallet-1.vault.state");
        let leave = |destination: &Path, at: SystemTime| {
            let (file, path) = stage(destination, b"sends in flight").unwrap().keep().unwrap();
            file.set_modified(at).unwrap();
            path
        };
        let sweep = || remove_leftovers(directory).unwrap();
        for path in [&vault, &state] {
            replace_file(path, b"sealed").unwrap();
        }
        let written_at = fs::metadata(&state).unwrap().modified().unwrap();
        let minute = Duration::from_secs(60);
        let older = leave(&state, written_at - minute);
        let newer = leave(&state, written_at + minute);
        let settings = leave(&directory.join("settings.json"), written_at + minute);
        sweep();
        assert_eq!([&older, &newer, &settings].map(|path| path.exists()), [false, true, false]);

        fs::remove_file(&state).unwrap();
        sweep();
        assert!(newer.exists(), "it's the only copy");
        fs::remove_file(&vault).unwrap();
        sweep();
        assert!(!newer.exists(), "nothing can open it without its vault");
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
