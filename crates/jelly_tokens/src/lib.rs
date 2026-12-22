//! Finds tokens by name and draws their logos.
//!
//! Every answer here is a suggestion. The chain itself says whether a contract is a token and at
//! what scale.

#![deny(clippy::float_arithmetic)]

mod dexscreener;
mod error;
mod fetch;
mod gecko;
mod index;
mod logo;
mod relay;
mod stonfi;

pub use crate::error::{LogoError, SearchError};
pub use crate::fetch::{Fetch, Question};
pub use crate::index::{FoundToken, Listing, TokenIndex, index_name};
pub use crate::logo::{MAX_IMAGE_BYTES, draw};
