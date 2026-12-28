use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    ChainAdapter, CursorStore, KeyMaterial, ReservationSlot, SignedTx, TxRequest, WatchedAddress,
    send_rules,
    test_util::{ExpiringRig, MemoryCursorStore, Offer, SendRig},
};

use crate::common::{self, Node};

impl SendRig for Node {
    const SLOT: ReservationSlot = ReservationSlot::TonSends;
    const IS_ONE_AT_A_TIME: bool = true;

    fn cursors(&self) -> Arc<MemoryCursorStore> {
        Arc::clone(&self.cursors)
    }

    fn open(self: &Arc<Self>, cursors: Arc<dyn CursorStore>) -> Box<dyn ChainAdapter> {
        Box::new(self.adapter_over(cursors))
    }

    fn watched(&self) -> WatchedAddress {
        common::watched()
    }

    fn request(&self) -> TxRequest {
        common::request()
    }

    fn key(&self) -> KeyMaterial {
        common::key()
    }

    fn answer_offers(&self, _signed: &SignedTx, offer: Offer) {
        let mut state = self.state.lock();
        state.has_submission_error = offer == Offer::Unanswered;
        state.is_unreachable = offer == Offer::Unreachable;
    }

    fn offers(&self) -> Vec<String> {
        self.state.lock().submissions.clone()
    }
}

impl ExpiringRig for Node {
    fn expire(&self) {
        self.clock.advance(Duration::from_secs(301));
    }
}

send_rules! { Node::new() =>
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
