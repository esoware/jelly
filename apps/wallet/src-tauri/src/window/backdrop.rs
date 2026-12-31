use jelly_engine::BackdropSetting;
use jelly_win32::{BackdropLayer, EffectsWatch, Tint, WatchedEffects};
use parking_lot::Mutex;
use tauri::{App, AppHandle, Manager as _, WebviewWindow};

use super::{CANVAS, TARGET, WindowBackdrop};

// The layer tints instead of the page, so a strip a resize uncovers and a popup's hole in the
// page are tinted too.
const BACKDROP_TINT: Tint = Tint { red: CANVAS.0, green: CANVAS.1, blue: CANVAS.2, alpha: 0xd9 };

struct Backdrop {
    layer: BackdropLayer,
    setting: BackdropSetting,
    has_effects: bool,
    _effects: EffectsWatch,
}

impl Backdrop {
    fn paint(&self) {
        let is_blurred = self.setting == BackdropSetting::Blur && self.has_effects;
        if let Err(error) = self.layer.set_blurred(is_blurred) {
            tracing::warn!(target: TARGET, %error, "the window backdrop wasn't repainted");
        }
    }
}

/// Starts from the default setting until the engine reads the stored one.
pub(super) fn attach(app: &App, window: &WebviewWindow) -> WindowBackdrop {
    if !jelly_win32::is_backdrop_supported() {
        return WindowBackdrop::Solid;
    }
    let handle = app.handle().clone();
    let WatchedEffects { is_enabled, watch } =
        match jelly_win32::watch_effects(move |has_effects| {
            update_backdrop(&handle, move |backdrop| backdrop.has_effects = has_effects);
        }) {
            Ok(watched) => watched,
            Err(error) => {
                tracing::warn!(target: TARGET, %error, "the transparency setting couldn't be read");
                return WindowBackdrop::Solid;
            }
        };
    let layer = match jelly_win32::attach_backdrop(window, BACKDROP_TINT) {
        Ok(layer) => layer,
        Err(error) => {
            tracing::warn!(target: TARGET, %error, "the window couldn't take a backdrop layer");
            return WindowBackdrop::Solid;
        }
    };
    let backdrop = Backdrop {
        layer,
        setting: BackdropSetting::default(),
        has_effects: is_enabled,
        _effects: watch,
    };
    backdrop.paint();
    app.manage(Mutex::new(backdrop));

    WindowBackdrop::Composed
}

fn update_backdrop(handle: &AppHandle, change: impl FnOnce(&mut Backdrop) + Send + 'static) {
    let main_thread_handle = handle.clone();
    let queued = handle.run_on_main_thread(move || {
        if let Some(state) = main_thread_handle.try_state::<Mutex<Backdrop>>() {
            let mut backdrop = state.lock();
            change(&mut backdrop);
            backdrop.paint();
        }
    });
    if let Err(error) = queued {
        tracing::warn!(target: TARGET, %error, "the window backdrop change wasn't queued");
    }
}

pub(crate) fn apply(handle: &AppHandle, setting: BackdropSetting) {
    update_backdrop(handle, move |backdrop| backdrop.setting = setting);
}
