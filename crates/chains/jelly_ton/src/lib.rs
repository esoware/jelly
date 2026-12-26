//! TON mainnet.

#![deny(clippy::float_arithmetic)]

mod adapter;
mod address;
mod boc;
mod client;
mod config;
mod content;
mod cursor;
mod dict;
mod entry;
mod error;
#[cfg(test)]
mod fixtures;
mod history;
mod identity;
mod jetton;
mod message;
mod method;
mod node;
mod payload;
mod pending;
mod preview;
mod seed;
mod send;
mod sign;
mod state;
mod sync;
mod tx;
mod wallet;
mod watched;
mod wiring;

pub use crate::adapter::TonAdapter;
pub use crate::entry::{ENTRY, SPEC};
pub use crate::error::TonError;
pub use crate::method::Method;
pub use crate::node::TonNode;
pub use crate::wiring::{build, probe};
