#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::error::Error;
use std::process::ExitCode;

/// Returning a failure prints it. A log line would be lost, since the log opens in `setup`.
fn main() -> Result<ExitCode, Box<dyn Error>> {
    #[cfg(unix)]
    disable_core_dumps();
    #[cfg(windows)]
    jelly_win32::search_system_dlls_only()?;
    #[cfg(windows)]
    if let Some(code) = relaunch_without_webview2_overrides()? {
        return Ok(code);
    }
    jelly_lib::run()?;
    Ok(ExitCode::SUCCESS)
}

/// A dump of an open wallet would write its keys to the disk.
///
/// The Linux kernel ignores a limit of 0 for a dump that goes to a program such as Apport, and
/// drops it at exactly 1. A file that small is never written either.
#[cfg(unix)]
fn disable_core_dumps() {
    use rustix::process::{Resource, Rlimit, setrlimit};

    let limit = Rlimit { current: Some(1), maximum: Some(1) };
    // Refused only where a lower limit is already set, and the wallet has to open there too.
    let _ = setrlimit(Resource::Core, limit);
}

/// The Windows webview reads `WEBVIEW2_*` variables at startup, so another program could set
/// them to open a remote debugging port or load another runtime.
///
/// Removing them in this process would take `unsafe`, so a clean copy runs instead.
#[cfg(windows)]
fn relaunch_without_webview2_overrides() -> std::io::Result<Option<ExitCode>> {
    use std::env;
    use std::ffi::OsString;
    use std::process::Command;

    let overrides: Vec<OsString> = env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| name.to_string_lossy().to_ascii_uppercase().starts_with("WEBVIEW2_"))
        .collect();
    if overrides.is_empty() {
        return Ok(None);
    }
    let mut relaunch = Command::new(env::current_exe()?);
    relaunch.args(env::args_os().skip(1));
    for name in &overrides {
        relaunch.env_remove(name);
    }
    let is_success = relaunch.status()?.success();
    Ok(Some(if is_success { ExitCode::SUCCESS } else { ExitCode::FAILURE }))
}
