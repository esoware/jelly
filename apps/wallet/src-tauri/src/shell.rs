use std::ffi::OsStr;
#[cfg(unix)]
use std::fs::{self, Permissions};
#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
#[cfg(unix)]
use std::path::Path;
use std::sync::Arc;

use jelly_core::SystemClock;
use jelly_vault::KeyringStore;
use tauri::{App, AppHandle, Manager as _, RunEvent, Theme, async_runtime};

use crate::error::AppError;
use crate::services::{Services, ShellConfig, ShellDeps};
use crate::state::AppState;
use crate::{event, log, surface, window};

const TARGET: &str = "jelly::app";

/// Under the local, non-roaming app data directory, since the database and its WAL must
/// stay off a roaming profile.
const DATA_DIR: &str = "Jelly";

pub fn run() -> Result<(), AppError> {
    log::install_panic_hook();

    let ipc = surface::builder();
    #[expect(
        clippy::large_stack_frames,
        reason = "Tauri's generated context grows with every command's permissions"
    )]
    let context = tauri::generate_context!();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|handle, _args, _cwd| {
            if let Some(window) = handle.get_webview_window(window::MAIN_WINDOW) {
                if let Err(error) = window.unminimize() {
                    tracing::warn!(target: TARGET, %error, "the window couldn't be restored");
                }
                if let Err(error) = window.set_focus() {
                    tracing::warn!(target: TARGET, %error, "the window couldn't take focus");
                }
            }
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        .invoke_handler(ipc.invoke_handler())
        .setup(move |app| {
            ipc.mount_events(app);
            app.set_theme(Some(Theme::Dark));
            start_services(app)?;
            window::open_main(app)?;
            Ok(())
        })
        .build(context)?;

    app.run(|handle, event| {
        if matches!(event, RunEvent::Exit) {
            shutdown(handle);
        }
    });
    Ok(())
}

/// The Windows webview reads these at startup, so another program could set them to open a
/// remote debugging port or load another runtime.
pub fn is_webview2_override(name: &OsStr) -> bool {
    name.to_string_lossy().to_ascii_uppercase().starts_with("WEBVIEW2_")
}

/// Windows keeps a user's folder from other users by itself.
#[cfg(unix)]
fn make_private(directory: &Path) -> io::Result<()> {
    const OWNER_ONLY: u32 = 0o700;
    fs::DirBuilder::new().recursive(true).mode(OWNER_ONLY).create(directory)?;
    fs::set_permissions(directory, Permissions::from_mode(OWNER_ONLY))
}

fn start_services(app: &App) -> Result<(), AppError> {
    let data_dir = app
        .path()
        .local_data_dir()
        .map_err(|source| AppError::DataDirectory { source })?
        .join(DATA_DIR);
    #[cfg(unix)]
    let made_private = make_private(&data_dir);
    log::install(&data_dir);
    tracing::info!(target: TARGET, "jelly is starting");
    #[cfg(unix)]
    if let Err(error) = made_private {
        tracing::warn!(target: TARGET, %error, "other users may be able to read the data directory");
    }

    let deps =
        ShellDeps { data_dir, clock: Arc::new(SystemClock), keystore: Arc::new(KeyringStore) };
    app.manage(AppState::new(deps.clone()));
    let state = app.state::<AppState>();
    let handle = app.handle().clone();
    let pump = event::startup_pump(handle.clone(), state.phases());

    // The pump ends once `finish` publishes a success. After a failure `stop_startup` cancels it.
    state.spawn_startup(async move {
        let start = async {
            let outcome = Services::start(ShellConfig::default(), deps).await;
            if let Ok(services) = &outcome
                && let Ok(engine) = services.engine()
            {
                window::apply_backdrop(&handle, engine.app_settings().await.backdrop);
            }
            let state = handle.state::<AppState>();
            state.finish(outcome);
            if let Some(services) = state.services_now() {
                event::spawn_pumps(&handle, &services);
            }
        };
        tokio::join!(pump, start);
    });
    Ok(())
}

/// Runs on the exit event while the runtime still exists. Stops startup first, so it can't
/// leave services running.
fn shutdown(handle: &AppHandle) {
    let state = handle.state::<AppState>();
    async_runtime::block_on(async {
        state.stop_startup().await;
        if let Some(services) = state.services_now() {
            services.shutdown().await;
        }
    });
    tracing::info!(target: TARGET, "jelly stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn bug_only_the_user_can_open_the_data_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let existing = scratch.path().join("existing");
        fs::DirBuilder::new().mode(0o755).create(&existing).unwrap();
        for directory in [existing, scratch.path().join("new")] {
            make_private(&directory).unwrap();
            let mode = fs::metadata(&directory).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", directory.display());
        }
    }

    #[test]
    fn only_webview2_variables_are_overrides() {
        for name in [
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "webview2_browser_executable_folder",
            "WebView2_User_Data_Folder",
        ] {
            assert!(is_webview2_override(OsStr::new(name)), "{name} would reach the webview");
        }
        for name in ["PATH", "MY_WEBVIEW2_NOTE", "WEBVIEW"] {
            assert!(!is_webview2_override(OsStr::new(name)), "{name} would be lost");
        }
    }
}
