use std::sync::Arc;

use jelly_core::{
    Amount, ChainAdapter, ChainId, CursorStore, KeyMaterial, ReservationSlot, SignedTx, TxPreview,
    TxRequest, WatchedAddress, send_rules,
    test_util::{FakeClock, Offer, SendRig},
};
use jelly_evm::{EvmAdapter, Method};

use crate::common::{
    Answer, ETH, ETHEREUM, FakeNode, PEER, SIGNER, TEST_KEY, fixture, key_material, payment,
    quantity, sheet, watched,
};

/// Its node lists every transaction as pending.
struct Rig {
    node: Arc<FakeNode>,
    clock: Arc<FakeClock>,
}

impl Rig {
    fn new() -> Arc<Self> {
        let node = FakeNode::new();
        node.quiet(&sheet(5 * ETH))
            .always(Method::FeeHistory, Answer::ok(&fixture("fee_history.json", "result")))
            .always(Method::GetTransactionCount, Answer::ok(&quantity(7)))
            .always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)))
            .always(Method::GetTransactionReceipt, Answer::ok("null"))
            .always(Method::GetTransactionByHash, Answer::ok(r#"{"blockNumber":null}"#));
        Arc::new(Self { node, clock: Arc::default() })
    }
}

impl SendRig for Rig {
    const SLOT: ReservationSlot = ReservationSlot::EvmNonces;

    fn open(self: &Arc<Self>, cursors: Arc<dyn CursorStore>) -> Box<dyn ChainAdapter> {
        let (node, clock) =
            (Arc::<FakeNode>::clone(&self.node), Arc::<FakeClock>::clone(&self.clock));
        Box::new(EvmAdapter::builder(ETHEREUM, node, cursors, clock).build())
    }

    fn watched(&self) -> WatchedAddress {
        watched(7, ChainId::Ethereum, SIGNER)
    }

    fn request(&self) -> TxRequest {
        payment(PEER, 7)
    }

    fn key(&self) -> KeyMaterial {
        key_material(TEST_KEY)
    }

    fn answer_offers(&self, signed: &SignedTx, offer: Offer) {
        let answer = match offer {
            Offer::Taken => Answer::ok(&format!("\"{}\"", signed.txid.value())),
            Offer::Unanswered => Answer::Lost,
            Offer::Unreachable => Answer::Unreachable,
        };
        self.node.always(Method::SendRawTransaction, answer);
    }

    fn stated_fee(&self, _preview: &TxPreview) -> Option<Amount> {
        None
    }

    fn offers(&self) -> Vec<String> {
        let calls = self.node.calls_to(Method::SendRawTransaction).into_iter();
        calls.map(|call| call.params).collect()
    }
}

send_rules! { Rig::new() =>
    a_payment_that_was_never_recorded_is_listed_after_a_restart,
    a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing,
    an_unreadable_stored_send_blocks_everything_and_is_left_as_it_was,
    an_unclear_broadcast_survives_a_discard_and_a_restart,
    a_discarded_build_leaves_nothing_behind,
    a_payment_no_endpoint_was_offered_is_dropped_and_never_sent,
    a_payment_that_may_have_left_stays_followed_once_no_endpoint_is_up,
    a_payment_that_could_not_be_stored_is_never_sent,
    a_payment_stored_by_a_write_that_reported_a_failure_is_never_sent,
    a_second_attempt_that_cannot_be_stored_is_unresolved,
}
