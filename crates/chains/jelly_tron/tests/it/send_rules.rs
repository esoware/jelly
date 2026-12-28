use std::sync::Arc;

use jelly_core::{
    Amount, ChainAdapter, CursorStore, KeyMaterial, ReservationSlot, SignedTx, TxPreview,
    TxRequest, WatchedAddress, send_rules,
    test_util::{ExpiringRig, FakeClock, Offer, SendRig},
};
use jelly_tron::{
    Route, TronAdapter,
    test_util::{OWNER, OWNER_KEY, RECIPIENT},
};

use crate::common::{
    Answer, FakeNode, TRX, clock_at_head, head_after, key_material, request, sender,
    set_clock_after, watched,
};
use crate::pending::PAST_EXPIRY_SECS;

/// Its nodes know of no transaction.
struct Rig {
    fake: Arc<FakeNode>,
    clock: Arc<FakeClock>,
}

impl Rig {
    fn new() -> Arc<Self> {
        let fake = sender()
            .always(Route::TransactionInfoById, Answer::body("{}"))
            .always(Route::TransactionById, Answer::body("{}"));
        Arc::new(Self { fake, clock: Arc::new(clock_at_head()) })
    }
}

impl SendRig for Rig {
    const SLOT: ReservationSlot = ReservationSlot::TronSends;

    fn open(self: &Arc<Self>, cursors: Arc<dyn CursorStore>) -> Box<dyn ChainAdapter> {
        let (fake, clock) =
            (Arc::<FakeNode>::clone(&self.fake), Arc::<FakeClock>::clone(&self.clock));
        Box::new(TronAdapter::new(fake, cursors, clock, &[]))
    }

    fn watched(&self) -> WatchedAddress {
        watched(1, OWNER)
    }

    fn request(&self) -> TxRequest {
        request(TRX, RECIPIENT, 1_000_000)
    }

    fn key(&self) -> KeyMaterial {
        key_material(OWNER_KEY)
    }

    fn answer_offers(&self, _signed: &SignedTx, offer: Offer) {
        let answer = match offer {
            Offer::Taken => Answer::body(r#"{"result":true}"#),
            Offer::Unanswered => Answer::Lost,
            Offer::Unreachable => Answer::Unreachable,
        };
        self.fake.always(Route::BroadcastHex, answer);
    }

    fn stated_fee(&self, _preview: &TxPreview) -> Option<Amount> {
        None
    }

    fn offers(&self) -> Vec<String> {
        let calls = self.fake.calls().into_iter();
        calls
            .filter(|call| call.route == Route::BroadcastHex)
            .filter_map(|call| call.body)
            .collect()
    }
}

impl ExpiringRig for Rig {
    fn expire(&self) {
        self.fake.always(Route::NowBlock, head_after(PAST_EXPIRY_SECS));
        set_clock_after(&self.clock, PAST_EXPIRY_SECS);
    }
}

send_rules! { Rig::new() =>
    a_payment_whose_end_was_lost_is_reported_again,
    a_payment_that_was_never_recorded_is_listed_after_a_restart,
    a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing,
    an_unreadable_stored_send_blocks_everything_and_is_left_as_it_was,
    an_unclear_broadcast_survives_a_discard_and_a_restart,
    a_pass_offers_an_unclear_payment_again_as_the_same_bytes,
    a_discarded_build_leaves_nothing_behind,
    a_payment_no_endpoint_was_offered_is_dropped_and_never_sent,
    a_payment_that_may_have_left_stays_followed_once_no_endpoint_is_up,
    a_payment_that_could_not_be_stored_is_never_sent,
    a_payment_stored_by_a_write_that_reported_a_failure_is_never_sent,
    a_second_attempt_that_cannot_be_stored_is_unresolved,
    watching_the_same_address_again_brings_no_settled_send_back,
}
