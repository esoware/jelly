//! Every fee comes from `fee::fee_for`.

mod adapter;
mod address;
mod build;
mod cancel;
mod claim;
mod cpfp;
mod cursor;
mod entry;
mod error;
mod fee;
mod fee_api;
#[cfg(test)]
mod fixtures;
mod legacy;
mod message;
mod original;
mod params;
mod pass;
mod payload;
mod preview;
mod prevout;
mod record;
mod replacement;
mod script;
mod select;
mod sent;
mod sign;
mod slp;
#[cfg(feature = "test-util")]
pub mod test_util;
mod token;
mod unsettled;
mod unspent;
mod utxo;
mod verify;
mod weight;
mod wif;
mod wiring;

pub use crate::adapter::UtxoAdapter;
pub use crate::address::{AddressCodec, AddressRefusal, UtxoCodec, check_refusals};
pub use crate::entry::UtxoEntry;
pub use crate::error::UtxoError;
pub use crate::fee_api::{FeeApi, MempoolFeeApi, RecommendedFees};
pub use crate::legacy::{Base58Versions, Legacy, decode_base58};
pub use crate::params::{
    AddressNote, Auction, BlockProof, BumpMethod, DustRule, FeeMarket, KnownBlock, UtxoParams,
};
pub use crate::select::HeldCoins;
pub use crate::wif::WifFormat;
pub use crate::wiring::{build, probe};
