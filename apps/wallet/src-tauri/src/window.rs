#[cfg(windows)]
mod backdrop;

#[cfg(windows)]
use std::time::Duration;

use jelly_core::{Clock as _, SystemClock, wire_enum};
use parking_lot::Mutex;
use specta::Type;
#[cfg(target_os = "macos")]
use tauri::TitleBarStyle;
use tauri::webview::{Color, DownloadEvent, NewWindowResponse};
use tauri::{
    App, Manager as _, Url, WebviewWindow, WebviewWindowBuilder, WindowEvent, async_runtime,
};

use crate::error::AppError;
use crate::state::AppState;
#[cfg(windows)]
pub(crate) use backdrop::apply as apply_backdrop;

const TARGET: &str = "jelly::app::window";

pub(crate) const MAIN_WINDOW: &str = "main";

// Matches `--color-canvas` in `styles/tokens.css`.
const CANVAS: Color = Color(0x18, 0x18, 0x18, 0xff);

/// A shorter look elsewhere leaves the balances fresh enough.
const RETURN_AFTER_SECS: i64 = 60;

#[cfg(windows)]
const CRASH_RELOAD_COOLDOWN: Duration = Duration::from_secs(10);

wire_enum! {
    #[derive(Type)]
    pub(crate) enum WindowBackdrop {
        /// The page leaves its canvas unpainted.
        Composed => "composed",
        /// The page paints its canvas too.
        Solid => "solid",
    }
}

wire_enum! {
    #[derive(Type)]
    pub(crate) enum WindowControls {
        Page => "page",
        /// Drawn over the page's title bar.
        System => "system",
    }
}

pub(crate) const WINDOW_CONTROLS: WindowControls =
    if cfg!(target_os = "macos") { WindowControls::System } else { WindowControls::Page };

/// The CSP doesn't stop a top-level navigation, `window.open`, or a download, so the builder
/// refuses them.
pub(crate) fn open_main(app: &App) -> Result<(), AppError> {
    let config = app.config();
    let window_config = config
        .app
        .windows
        .iter()
        .find(|window_config| window_config.label == MAIN_WINDOW)
        .ok_or(AppError::WindowConfig)?;
    let dev_url = if tauri::is_dev() { config.build.dev_url.clone() } else { None };

    // Hidden until the backdrop or solid canvas covers the first frame.
    let builder = WebviewWindowBuilder::from_config(app, window_config)?
        .visible(false)
        .on_navigation(move |url| {
            let is_allowed = is_app_origin(url, dev_url.as_ref());
            if !is_allowed {
                tracing::warn!(target: TARGET, "the page tried to leave the app and was stopped");
            }
            is_allowed
        })
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .on_download(|_, event| {
            if matches!(event, DownloadEvent::Requested { .. }) {
                tracing::warn!(target: TARGET, "the page tried to download a file and was stopped");
            }
            false
        });
    // Transparent only with a backdrop layer, or the desktop shows through.
    #[cfg(windows)]
    let builder = builder.transparent(jelly_win32::is_backdrop_supported());
    #[cfg(target_os = "macos")]
    let builder =
        builder.decorations(true).title_bar_style(TitleBarStyle::Overlay).hidden_title(true);
    let window = builder.build()?;
    #[cfg(windows)]
    reload_after_crash(&window)?;
    // Debug builds keep the browser keys and menu for reloading and inspecting.
    #[cfg(all(windows, not(debug_assertions)))]
    window.with_webview(|webview| {
        if let Err(error) = jelly_win32::lock_down_webview(&webview.controller()) {
            tracing::warn!(target: TARGET, %error, "the webview kept its browser keys and context menu");
        }
    })?;

    #[cfg(windows)]
    let backdrop = backdrop::attach(app, &window);
    #[cfg(not(windows))]
    let backdrop = WindowBackdrop::Solid;
    if backdrop == WindowBackdrop::Solid {
        window.set_background_color(Some(CANVAS))?;
    }
    app.manage(backdrop);
    sync_on_return(&window);
    window.show()?;
    Ok(())
}

/// The wall clock, since the monotonic one stands still while macOS and Linux sleep.
fn sync_on_return(window: &WebviewWindow) {
    let handle = window.app_handle().clone();
    let left_at_unix_secs = Mutex::new(None);
    window.on_window_event(move |event| {
        let WindowEvent::Focused(is_focused) = *event else {
            return;
        };
        let now_unix_secs = SystemClock.now_secs().ok();
        if !is_focused {
            *left_at_unix_secs.lock() = now_unix_secs;
            return;
        }
        let away_secs = left_at_unix_secs
            .lock()
            .take()
            .zip(now_unix_secs)
            .map_or(0, |(left, now)| now.saturating_sub(left));
        if away_secs < RETURN_AFTER_SECS {
            return;
        }
        if let Some(services) = handle.state::<AppState>().services_now() {
            // Window events arrive outside the runtime, where the tracker can't spawn.
            async_runtime::spawn(async move {
                if let Ok(engine) = services.engine() {
                    // Refused only while no wallet is open.
                    services.spawn(async move { drop(engine.sync_now(None).await) });
                }
            });
        }
    });
}

#[cfg(windows)]
fn reload_after_crash(window: &WebviewWindow) -> Result<(), AppError> {
    use jelly_core::Deadline;

    let reloader = window.clone();
    window.with_webview(move |webview| {
        let mut reload_allowed_at = Deadline::EXPIRED;
        let watched = jelly_win32::on_renderer_exit(&webview.controller(), move || {
            if !reload_allowed_at.is_expired(&SystemClock) {
                tracing::error!(target: TARGET, "the page crashed again right after a reload and was left blank");
                return;
            }
            reload_allowed_at = SystemClock.deadline_in(CRASH_RELOAD_COOLDOWN);
            match reloader.reload() {
                Ok(()) => tracing::warn!(target: TARGET, "the page crashed and was reloaded"),
                Err(error) => {
                    tracing::warn!(target: TARGET, %error, "the page crashed and couldn't be reloaded");
                }
            }
        });
        if let Err(error) = watched {
            tracing::warn!(target: TARGET, %error, "the page will stay blank if it crashes");
        }
    })?;
    Ok(())
}

#[cfg(not(windows))]
pub(crate) const fn apply_backdrop(
    _handle: &tauri::AppHandle,
    _setting: jelly_engine::BackdropSetting,
) {
}

/// Windows serves the app from `http://tauri.localhost` because `useHttpsScheme` is off, and
/// other platforms from `tauri://localhost`. `tauri.localhost` on any other scheme is a
/// loopback socket.
fn is_app_origin(url: &Url, dev_url: Option<&Url>) -> bool {
    match url.scheme() {
        "tauri" => !cfg!(windows) && url.host_str() == Some("localhost") && url.port().is_none(),
        "http" if cfg!(windows) && url.host_str() == Some("tauri.localhost") => {
            url.port_or_known_default() == Some(80)
        }
        "http" | "https" => dev_url.is_some_and(|dev| dev.origin() == url.origin()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("a valid url")
    }

    #[test]
    fn the_app_origins_are_allowed() {
        let origin = if cfg!(windows) { "http://tauri.localhost" } else { "tauri://localhost" };
        for path in ["/", "/wallet/send?chain=bitcoin", "/settings"] {
            let allowed = format!("{origin}{path}");
            assert!(is_app_origin(&url(&allowed), None), "{allowed} is the app");
        }
    }

    #[test]
    fn the_dev_server_is_allowed_only_when_configured() {
        let dev_url = url("http://localhost:1420");
        assert!(is_app_origin(&url("http://localhost:1420/unlock"), Some(&dev_url)));
        assert!(!is_app_origin(&url("http://localhost:1420/unlock"), None));
        assert!(!is_app_origin(&url("http://localhost:1421/"), Some(&dev_url)), "another port");
        assert!(!is_app_origin(&url("https://localhost:1420/"), Some(&dev_url)), "another scheme");
    }

    #[test]
    fn everything_else_is_refused() {
        let dev_url = url("http://localhost:1420");
        let other_platform =
            if cfg!(windows) { "tauri://localhost/" } else { "http://tauri.localhost/" };
        for refused in [
            other_platform,
            "https://tauri.localhost/",
            "https://example.com/?seed=abandon",
            "http://tauri.localhost.example.com/",
            "http://tauri.localhost:1420/",
            "http://tauri.localhost:81/",
            "tauri://localhost:1420/",
            "http://localhost/",
            "tauri://example.com/",
            "file:///C:/Windows/win.ini",
            "about:blank",
            "data:text/html,hello",
            "javascript:alert(1)",
            "ipc://localhost/",
        ] {
            assert!(!is_app_origin(&url(refused), Some(&dev_url)), "{refused} is not the app");
        }
    }
}
