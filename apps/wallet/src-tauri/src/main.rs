#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::error::Error;
use std::process::ExitCode;

/// Returning a failure prints it. A log line would be lost, since the log opens in `setup`.
fn main() -> Result<ExitCode, Box<dyn Error>> {
    #[cfg(windows)]
    jelly_win32::search_system_dlls_only()?;
    #[cfg(windows)]
    if let Some(code) = relaunch_without_webview2_overrides()? {
        return Ok(code);
    }
    jelly_lib::run()?;
    Ok(ExitCode::SUCCESS)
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
