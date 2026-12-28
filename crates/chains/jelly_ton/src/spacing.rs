use std::sync::Arc;
use std::time::Duration;

use jelly_core::{Clock, Deadline};
use jelly_net::Endpoint;
use parking_lot::Mutex;
use tokio::time::sleep;

/// Without a key, TON Center answers one request per second.
const INTERVAL: Duration = Duration::from_millis(1_100);

/// Shared by the reads and the identity check in front of one, since TON Center counts both.
#[derive(Debug)]
pub(crate) struct Spacing {
    clock: Arc<dyn Clock>,
    next: Mutex<Deadline>,
}

impl Spacing {
    /// An adapter that was just replaced can have asked a moment ago.
    pub(crate) fn new(clock: Arc<dyn Clock>) -> Self {
        let next = Mutex::new(clock.deadline_in(INTERVAL));
        Self { clock, next }
    }

    pub(crate) async fn run<T>(
        &self,
        endpoint: &Endpoint,
        request: impl Future<Output = T> + Send,
    ) -> T {
        if !is_limited(endpoint) {
            return request.await;
        }
        let wait = {
            let mut next = self.next.lock();
            let wait = next.remaining(self.clock.as_ref());
            *next = self.clock.deadline_in(wait + INTERVAL);
            wait
        };
        sleep(wait).await;
        let answer = request.await;
        let after_answer = self.clock.deadline_in(INTERVAL);
        let mut next = self.next.lock();
        *next = after_answer.max(*next);
        drop(next);
        answer
    }
}

fn is_limited(endpoint: &Endpoint) -> bool {
    endpoint.label().host() == "toncenter.com" && !endpoint.url().contains("api_key=")
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use jelly_core::{Transport, test_util::FakeClock};
    use tokio::time::timeout;

    use super::*;
    use crate::config::CHAIN;

    const TON_CENTER: &str = "https://toncenter.com/api/v2/jsonRPC";

    fn endpoint(url: &str) -> Endpoint {
        Endpoint::parse(CHAIN, Transport::HttpJsonrpc, url).expect("a valid endpoint")
    }

    #[tokio::test]
    async fn a_request_waits_only_for_what_is_left_of_the_interval() {
        let clock = Arc::new(FakeClock::default());
        let spacing = Spacing::new(Arc::<FakeClock>::clone(&clock));
        let ton_center = endpoint(TON_CENTER);
        let ask = || timeout(Duration::from_millis(200), spacing.run(&ton_center, ready(())));
        ask().await.expect_err("the adapter was built just now");
        // The request that was given up keeps its turn.
        clock.advance(INTERVAL * 2);
        ask().await.expect("the last request is long past");
        ask().await.expect_err("the last request was just answered");
        clock.advance(INTERVAL * 2);
        // One that hangs holds nobody else up.
        timeout(Duration::from_millis(20), spacing.run(&ton_center, pending::<()>()))
            .await
            .expect_err("no answer comes");
        clock.advance(INTERVAL);
        ask().await.expect("the next request is due");
    }

    #[test]
    fn only_ton_center_without_a_key_is_limited() {
        for (url, expected) in [
            (TON_CENTER, true),
            ("https://toncenter.com/api/v2/jsonRPC?api_key=abc", false),
            ("https://ton.example.com/api/v2/jsonRPC", false),
            ("http://127.0.0.1:8081/jsonRPC", false),
        ] {
            assert_eq!(is_limited(&endpoint(url)), expected, "{url}");
        }
    }
}
