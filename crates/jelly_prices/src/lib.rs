#![deny(clippy::float_arithmetic)]
mod book;
mod candle;
mod chart;
mod config;
mod error;
mod feed;
mod fetch;
#[cfg(test)]
mod fixtures;
mod history;
mod kraken;
mod llama;
mod price;
mod prices;
mod quote;
mod schedule;
mod switch;
mod ticker;
mod token_feed;

pub use crate::book::{PriceBook, PriceSnapshot};
pub use crate::candle::{CandleInterval, CandleRequest};
pub use crate::chart::PriceChart;
pub use crate::config::PriceFeedConfig;
pub use crate::error::PriceError;
pub use crate::fetch::Fetch;
pub use crate::history::PriceHistory;
pub use crate::llama::TokenQuoteRequest;
pub use crate::price::Price;
pub use crate::prices::Prices;
pub use crate::quote::QuoteRequest;
pub use crate::ticker::Ticker;
