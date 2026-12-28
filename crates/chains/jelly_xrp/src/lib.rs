//! XRP Ledger mainnet.

mod adapter;
mod address;
mod client;
mod config;
mod cursor;
mod entry;
mod error;
mod identity;
mod method;
mod node;
mod payload;
mod preview;
mod record;
mod secret;
mod send;
mod sign;
mod state;
mod sync;
mod watched;
mod wiring;

pub use crate::adapter::XrpAdapter;
pub use crate::entry::{ENTRY, SPEC};
pub use crate::error::XrpError;
pub use crate::method::Method;
pub use crate::node::XrpNode;
pub use crate::wiring::{build, probe};
