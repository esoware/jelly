use std::sync::Arc;
use std::time::Duration;

use jelly_core::{Clock, FiatCurrency};
use tokio::sync::watch;

use crate::book::{PriceBook, PriceSnapshot, Published};
use crate::config::PriceFeedConfig;
use crate::fetch::Fetch;
use crate::poll::PricePoller;
use crate::quote::Quotes;

#[derive(Debug, Clone)]
pub struct PriceFeed {
    book: watch::Sender<PriceBook>,
}

impl PriceFeed {
    pub fn new(
        config: &PriceFeedConfig,
        currency: FiatCurrency,
        fetch: Arc<dyn Fetch>,
        clock: Arc<dyn Clock>,
    ) -> (Self, PricePoller) {
        let feed = Self { book: watch::Sender::new(PriceBook::new(currency)) };
        let poller = PricePoller::new(feed.clone(), &config.tickers, fetch, clock);
        (feed, poller)
    }

    pub fn snapshot(&self) -> PriceSnapshot {
        self.book.borrow().snapshot()
    }

    pub fn subscribe(&self) -> watch::Receiver<PriceBook> {
        self.book.subscribe()
    }

    pub fn currency(&self) -> FiatCurrency {
        self.book.borrow().currency()
    }

    pub fn set_currency(&self, currency: FiatCurrency) {
        self.book.send_if_modified(|book| book.set_currency(currency));
    }

    pub(crate) fn clear(&self) {
        self.book.send_if_modified(PriceBook::clear);
    }

    pub(crate) fn until_expiry(&self, now_unix_secs: i64) -> Option<Duration> {
        self.book.borrow().until_expiry(now_unix_secs)
    }

    pub(crate) fn publish(&self, quotes: &Quotes, now_unix_secs: i64) -> Published {
        let mut published = Published::default();
        self.book.send_if_modified(|book| {
            published = book.apply_pass(quotes, now_unix_secs);
            published.has_changes()
        });
        published
    }
}
