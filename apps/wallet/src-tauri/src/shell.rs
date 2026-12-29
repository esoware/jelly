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
            ipc.mount_events(app)?;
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

/// Windows keeps a user's folder from other users by itself.
#[cfg(unix)]
fn make_private(directory: &std::path::Path) -> std::io::Result<()> {
    use std::fs::{Permissions, create_dir_all, set_permissions};
    use std::os::unix::fs::PermissionsExt as _;

    create_dir_all(directory)?;
    set_permissions(directory, Permissions::from_mode(0o700))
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

#[cfg(all(test, unix))]
mod tests {
    use std::fs::{DirBuilder, metadata};
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

    use super::make_private;

    #[test]
    fn bug_only_the_user_can_open_the_data_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let existing = scratch.path().join("existing");
        DirBuilder::new().mode(0o755).create(&existing).unwrap();
        for directory in [existing, scratch.path().join("new")] {
            make_private(&directory).unwrap();
            let mode = metadata(&directory).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", directory.display());
        }
    }
}
