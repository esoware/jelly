#![cfg(windows)]

mod backdrop;
mod error;
mod webview;

pub use crate::backdrop::{
    BackdropLayer, EffectsWatch, Tint, WatchedEffects, attach_backdrop, is_backdrop_supported,
    watch_effects,
};
pub use crate::error::Win32Error;
pub use crate::webview::{lock_down_webview, on_renderer_exit, search_system_dlls_only};
