mod command;
mod error;
mod event;
#[cfg(test)]
mod fixtures;
mod log;
mod qr;
mod services;
mod shell;
mod state;
mod surface;
#[cfg(feature = "test-util")]
pub mod test_util;
mod window;

pub use crate::error::{AppError, IpcError, IpcErrorCode, IpcErrorDetail, ShellErrorCode};
pub use crate::services::{Services, ShellConfig, ShellDeps};
pub use crate::shell::{is_webview2_override, run};
pub use crate::state::{AppState, StartupStatus};
