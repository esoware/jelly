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
mod poll;
mod price;
mod quote;
mod schedule;
mod switch;
mod ticker;

pub use crate::book::{PriceBook, PriceSnapshot};
pub use crate::candle::{CandleInterval, CandleRequest};
pub use crate::chart::{PriceChart, PriceCharts};
pub use crate::config::PriceFeedConfig;
pub use crate::error::PriceError;
pub use crate::feed::PriceFeed;
pub use crate::fetch::Fetch;
pub use crate::history::{PriceHistory, PriceHistoryFeed, PriceHistoryLoader};
pub use crate::poll::PricePoller;
pub use crate::price::Price;
pub use crate::quote::QuoteRequest;
pub use crate::ticker::Ticker;
