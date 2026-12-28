use std::collections::BTreeMap;
use std::time::Duration;

use parking_lot::Mutex;

use crate::chain::ChainId;
use crate::clock::{Backoff, Clock};
use crate::event::{EventSink, WalletEvent};
use crate::wire_enum;

wire_enum! {
    /// Whose keys move the coins of an address.
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum AddressControl {
        /// The wallet's own, as far as anybody looked.
        Sole => "sole",
        /// Another key or a contract can move them too. The user may have set that up.
        Shared => "shared",
        /// The wallet's own can't, because the rights to the account went elsewhere.
        Lost => "lost",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlUpdate {
    pub chain: ChainId,
    pub address_id: i64,
    pub control: AddressControl,
}

/// How long to wait before the endpoints are asked again about a change that only one of them
/// reports.
const FIRST_RECHECK: Duration = Duration::from_mins(1);
const LONGEST_RECHECK: Duration = Duration::from_mins(10);

#[derive(Debug, Clone, Copy, Default)]
struct Watched {
    control: Option<AddressControl>,
    recheck: Backoff,
}

/// What an adapter has told of its addresses.
///
/// A user who is told that someone else can move their coins moves them in a hurry, so no change
/// counts by the word of one endpoint, which can lie or be behind. Neither does the end of one. A
/// single endpoint, or a pin, never has a second one to agree with it.
#[derive(Debug)]
pub struct ControlWatch {
    chain: ChainId,
    watched: Mutex<BTreeMap<i64, Watched>>,
}

impl ControlWatch {
    pub const fn new(chain: ChainId) -> Self {
        Self { chain, watched: Mutex::new(BTreeMap::new()) }
    }

    /// For a chain where even the first look costs a request.
    pub fn is_due(&self, address_id: i64, clock: &dyn Clock) -> bool {
        self.watched.lock().get(&address_id).is_none_or(|watched| watched.recheck.is_due(clock))
    }

    /// `second` is what an endpoint other than the one that said `seen` answers, and `None` without
    /// one. It is asked only about a change. Returns whether `seen` is what the wallet goes by now.
    pub async fn observe(
        &self,
        address_id: i64,
        seen: AddressControl,
        second: impl Future<Output = Option<AddressControl>> + Send,
        clock: &dyn Clock,
        events: &dyn EventSink,
    ) -> bool {
        let known = self.watched.lock().get(&address_id).copied().unwrap_or_default();
        if known.control == Some(seen) {
            return true;
        }
        // What the interface takes for granted needs no one's word.
        let is_expected = known.control.is_none() && seen == AddressControl::Sole;
        if !is_expected {
            if !known.recheck.is_due(clock) {
                return false;
            }
            if second.await != Some(seen) {
                self.put_off(address_id, clock);
                return false;
            }
        }
        self.watched
            .lock()
            .insert(address_id, Watched { control: Some(seen), recheck: Backoff::default() });
        let update = ControlUpdate { chain: self.chain, address_id, control: seen };
        events.emit(WalletEvent::ControlChanged(update)).await;
        true
    }

    /// After a look that failed.
    pub fn put_off(&self, address_id: i64, clock: &dyn Clock) {
        let mut watched = self.watched.lock();
        let recheck = &mut watched.entry(address_id).or_default().recheck;
        recheck.back_off(FIRST_RECHECK, LONGEST_RECHECK, clock);
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;

    use super::AddressControl::{Lost, Shared, Sole};
    use super::*;
    use crate::test_util::{FakeClock, FakeEventSink, controls};

    async fn told(
        watch: &ControlWatch,
        seen: AddressControl,
        second: Option<AddressControl>,
        clock: &FakeClock,
    ) -> Vec<(i64, AddressControl)> {
        let events = FakeEventSink::new();
        let is_settled = watch.observe(7, seen, ready(second), clock, &events).await;
        let told = controls(&events.drain());
        assert!(is_settled || told.is_empty());
        told
    }

    #[tokio::test]
    async fn a_change_and_its_end_each_take_two_endpoints() {
        let clock = FakeClock::default();
        let watch = ControlWatch::new(ChainId::Tron);
        assert_eq!(told(&watch, Sole, None, &clock).await, [(7, Sole)], "nothing to agree on");
        for (known, seen) in [(Sole, Shared), (Shared, Lost), (Lost, Sole)] {
            for second in [None, Some(known)] {
                assert_eq!(told(&watch, seen, second, &clock).await, [], "{seen:?}: {second:?}");
                assert_eq!(told(&watch, seen, Some(seen), &clock).await, [], "asked too soon");
                assert!(!watch.is_due(7, &clock));
                clock.advance(LONGEST_RECHECK);
                assert!(watch.is_due(7, &clock));
            }
            assert_eq!(told(&watch, seen, Some(seen), &clock).await, [(7, seen)]);
            assert_eq!(told(&watch, seen, None, &clock).await, [], "told already");
        }
    }

    #[tokio::test]
    async fn the_first_look_at_an_address_raises_nothing_by_itself() {
        let clock = FakeClock::default();
        let watch = ControlWatch::new(ChainId::Tron);
        assert_eq!(told(&watch, Lost, None, &clock).await, []);
        assert_eq!(told(&watch, Sole, None, &clock).await, [(7, Sole)]);
    }

    #[tokio::test]
    async fn an_endpoint_that_goes_on_alone_is_doubted_ever_less_often() {
        let clock = FakeClock::default();
        let watch = ControlWatch::new(ChainId::Tron);
        told(&watch, Sole, None, &clock).await;
        for minutes in [1, 2, 4, 8, 10, 10] {
            assert_eq!(told(&watch, Shared, Some(Sole), &clock).await, []);
            clock.advance(Duration::from_mins(minutes).saturating_sub(Duration::from_secs(1)));
            assert!(!watch.is_due(7, &clock), "not before {minutes} minutes");
            clock.advance(Duration::from_secs(1));
            assert!(watch.is_due(7, &clock), "after {minutes} minutes");
        }
    }
}
