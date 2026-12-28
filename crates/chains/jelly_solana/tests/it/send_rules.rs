use std::sync::Arc;

use jelly_core::{
    Amount, ChainAdapter, CursorStore, KeyMaterial, ReservationSlot, SignedTx, TxPreview,
    TxRequest, WatchedAddress, send_rules,
    test_util::{ExpiringRig, FakeClock, Offer, SendRig},
};
use jelly_solana::{Method, SolanaAdapter};
use serde_json::json;

use crate::common::{
    Answer, EXPIRY_HEIGHT, FakeNode, OWNER, PEER, native, owner_key, request, watched,
};

struct Rig {
    node: Arc<FakeNode>,
    clock: Arc<FakeClock>,
}

impl Rig {
    fn new() -> Arc<Self> {
        let node = FakeNode::new();
        node.priced();
        Arc::new(Self { node, clock: Arc::default() })
    }
}

impl SendRig for Rig {
    const SLOT: ReservationSlot = ReservationSlot::SolanaSends;

    fn open(self: &Arc<Self>, cursors: Arc<dyn CursorStore>) -> Box<dyn ChainAdapter> {
        let (node, clock) =
            (Arc::<FakeNode>::clone(&self.node), Arc::<FakeClock>::clone(&self.clock));
        Box::new(SolanaAdapter::new(node, cursors, clock, Vec::new()))
    }

    fn watched(&self) -> WatchedAddress {
        watched(7, OWNER)
    }

    fn request(&self) -> TxRequest {
        request(PEER, native(), 1_000)
    }

    fn key(&self) -> KeyMaterial {
        owner_key()
    }

    fn answer_offers(&self, signed: &SignedTx, offer: Offer) {
        let answer = match offer {
            Offer::Taken => Answer::ok(&json!(signed.txid.value())),
            Offer::Unanswered => Answer::Lost,
            Offer::Unreachable => Answer::Unreachable,
        };
        self.node.always(Method::SendTransaction, answer);
    }

    fn stated_fee(&self, _preview: &TxPreview) -> Option<Amount> {
        None
    }

    fn offers(&self) -> Vec<String> {
        self.node.first_params(Method::SendTransaction)
    }
}

impl ExpiringRig for Rig {
    fn expire(&self) {
        self.node.set_block_height(EXPIRY_HEIGHT + 1);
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
