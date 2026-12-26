//! Remote nodes are untrusted. This crate scans raw blocks itself, locates reorgs by
//! block id, and refuses a fee quote above a fixed ceiling.

#![deny(clippy::float_arithmetic)]
mod account;
mod adapter;
mod address;
mod balance;
mod broadcast;
mod config;
mod cursor;
mod daemon;
mod decoys;
mod entry;
mod error;
mod fee;
#[cfg(test)]
mod fixtures;
mod frame;
mod identity;
mod keys;
mod node;
mod params;
mod payload;
mod pending;
mod preview;
mod record;
mod rpc;
mod send;
mod sign;
mod state;
mod subaddress;
mod sync;
#[cfg(feature = "test-util")]
pub mod test_util;
mod watched;
mod wiring;

pub use crate::account::MoneroAccount;
pub use crate::adapter::{MoneroAdapter, MoneroAdapterBuilder};
pub use crate::balance::MoneroBalance;
pub use crate::broadcast::BroadcastReply;
pub use crate::config::MoneroConfig;
pub use crate::decoys::Distribution;
pub use crate::entry::{ENTRY, SPEC};
pub use crate::error::MoneroError;
pub use crate::fee::FeeLadder;
pub use crate::keys::MoneroKeys;
pub use crate::node::{BlockSource, MoneroNode};
pub use crate::wiring::{build, probe};
