#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    #[cfg(windows)]
    if let Some(code) = relaunch_without_webview2_overrides() {
        return code;
    }
    match jelly_lib::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(target: "jelly::app", %error, "jelly couldn't run");
            ExitCode::FAILURE
        }
    }
}

/// The Windows webview reads `WEBVIEW2_*` variables at startup, so another program could set
/// them to open a remote debugging port or load another runtime.
///
/// Removing them in this process would take `unsafe`, so a clean copy runs instead.
#[cfg(windows)]
fn relaunch_without_webview2_overrides() -> Option<ExitCode> {
    use std::env;
    use std::ffi::OsString;
    use std::process::Command;

    let overrides: Vec<OsString> = env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| name.to_string_lossy().to_ascii_uppercase().starts_with("WEBVIEW2_"))
        .collect();
    if overrides.is_empty() {
        return None;
    }
    let status = env::current_exe().and_then(|executable| {
        let mut relaunch = Command::new(executable);
        relaunch.args(env::args_os().skip(1));
        for name in &overrides {
            relaunch.env_remove(name);
        }
        relaunch.status()
    });
    let is_success = status.is_ok_and(|exit| exit.success());
    Some(if is_success { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}
