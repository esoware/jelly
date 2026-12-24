use std::sync::Arc;

use jelly_core::SystemClock;
use jelly_vault::KeyringStore;
use tauri::{App, AppHandle, Manager as _, RunEvent, Theme, async_runtime};
use tauri_plugin_prevent_default::Flags;
use tokio::runtime::Builder as RuntimeBuilder;

use crate::error::AppError;
use crate::services::{Services, ShellConfig, ShellDeps};
use crate::state::AppState;
use crate::{event, log, surface, window};

const TARGET: &str = "jelly::app";

/// Every database read needs one of these threads, and so does every host lookup, which keeps its
/// thread until the system gives up. With DNS down, the chains and the price feed hold dozens.
const BLOCKING_THREADS: usize = 512;

/// Under the local, non-roaming app data directory, since the database and its WAL must
/// stay off a roaming profile.
const DATA_DIR: &str = "Jelly";

pub fn run() -> Result<(), AppError> {
    log::install_panic_hook();
    let runtime = RuntimeBuilder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(BLOCKING_THREADS)
        .build()
        .map_err(|source| AppError::Runtime { source })?;
    async_runtime::set(runtime.handle().clone());

    // Shift+Tab stays with the page, which needs it to move focus backward.
    let prevent_default = tauri_plugin_prevent_default::Builder::new()
        .with_flags(Flags::debug().difference(Flags::FOCUS_MOVE));
    #[cfg(all(windows, not(debug_assertions)))]
    let prevent_default = prevent_default.platform(
        tauri_plugin_prevent_default::PlatformOptions::new()
            .browser_accelerator_keys(false)
            .built_in_error_page(false)
            .default_context_menus(false)
            .default_script_dialogs(false)
            .dev_tools(false)
            .general_autofill(false)
            .password_autosave(false)
            .pinch_zoom(false)
            .swipe_navigation(false)
            .zoom_control(false),
    );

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
        .plugin(prevent_default.build())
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

fn start_services(app: &App) -> Result<(), AppError> {
    let data_dir = app
        .path()
        .local_data_dir()
        .map_err(|source| AppError::DataDirectory { source })?
        .join(DATA_DIR);
    log::install(&data_dir);
    tracing::info!(target: TARGET, "jelly is starting");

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
    use std::iter;
    use std::sync::mpsc;
    use std::time::Duration;

    use jelly_core::ChainId;
    use tokio::task::spawn_blocking;
    use tokio::time::timeout;

    use super::*;
    use crate::fixtures::started;

    #[test]
    fn bug_the_wallets_are_listed_while_every_chain_waits_on_a_host_lookup() {
        let runtime = RuntimeBuilder::new_multi_thread()
            .enable_all()
            .max_blocking_threads(BLOCKING_THREADS)
            .build()
            .unwrap();
        runtime.block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let services = started(directory.path()).await;
            let engine = services.engine().unwrap();

            // Tokio and hyper-util look hosts up on the blocking pool, and a lookup keeps its
            // thread until the system gives up, even after the connection timed out.
            let (answers, lookups): (Vec<_>, Vec<_>) =
                iter::repeat_with(mpsc::channel::<()>).take(ChainId::COUNT).unzip();
            for lookup in lookups {
                spawn_blocking(move || lookup.recv());
            }
            let listed = timeout(Duration::from_secs(5), engine.list_wallets()).await;
            drop(answers);
            drop(engine);
            services.shutdown().await;

            assert!(
                listed.is_ok(),
                "one unanswered host lookup per chain holds all {BLOCKING_THREADS} blocking \
                 threads, so no command can read the wallet database"
            );
        });
    }
}
