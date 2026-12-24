use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{
    Amount, ChainAdapter as _, ChainError, CoreError, CursorBytes, CursorScope, CursorStore,
    ErrorCode, HeldReservation, RawTx, RejectionKind, ReservationSlot, RetryPolicy, ScanAdvance,
    ScanStream, SignedTx,
    test_util::{FakeClock, MemoryCursorStore},
};
use jelly_monero::test_util::{account_balance, in_flight, key_images, refusal};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::timeout;

use crate::common::{
    ENDPOINT, FakeNode, Harness, base_chain, config, fixture_adapter, stored_scan, stored_sends,
};

#[tokio::test]
async fn a_broadcast_reserves_its_inputs_and_persists_before_the_bytes_go_out() {
    let harness = Harness::new().await;
    let held = account_balance(&harness.adapter, 0).total();
    let (_, signed) = harness.send(Some(1_000)).await;

    assert_eq!(harness.node.published().len(), 1);
    assert_eq!(in_flight(&harness.adapter), 1);
    let balance = account_balance(&harness.adapter, 0);
    assert_eq!(balance.total(), held, "an unspent coin is still held, not spent");
    assert!(balance.reserved() > Amount::ZERO, "and it is committed to the transaction");
    assert_eq!(
        balance.spendable().checked_add(balance.reserved()).unwrap(),
        held,
        "the coins it did not touch are still spendable"
    );

    let held_blob = stored_sends(&*harness.cursors)
        .await
        .unwrap()
        .expect("the send was recorded before it went out");
    let images = key_images(&signed);
    assert_eq!(images.len(), 1);
    let image = &images[0];
    assert!(
        held_blob.with_bytes(|bytes| bytes.windows(32).any(|window| window == image.as_slice())),
        "the reservation names the key image a second send must not reuse"
    );
    let raw = signed.raw.as_bytes();
    assert!(
        held_blob.with_bytes(|bytes| bytes.windows(raw.len()).any(|window| window == raw)),
        "and the bytes a rebroadcast would resend"
    );
    let scan = stored_scan(&*harness.cursors).await.unwrap().expect("the scan blob was written");
    assert!(
        scan.with_bytes(|bytes| !bytes.windows(raw.len()).any(|window| window == raw)),
        "a signed transaction is not part of scan progress"
    );
}

#[tokio::test]
async fn an_accepted_transaction_reports_the_id_of_its_own_bytes() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();

    let txid = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(txid, signed.txid);
    assert_eq!(harness.node.published()[0], signed.raw.as_bytes());
}

#[tokio::test]
async fn the_same_signed_bytes_may_be_offered_twice() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let reserved = account_balance(&harness.adapter, 0).reserved();

    let again = harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(again, signed.txid);
    assert_eq!(in_flight(&harness.adapter), 1, "one transaction, one reservation");
    assert_eq!(account_balance(&harness.adapter, 0).reserved(), reserved);
    assert_eq!(
        harness.node.broadcast_endpoints(),
        vec![Some(ENDPOINT.to_owned()), Some(ENDPOINT.to_owned())],
        "both offers go to the node that served the ring"
    );
}

#[tokio::test]
async fn a_broadcast_leaves_the_ring_node_only_when_it_cannot_be_reached() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    harness.node.set_named_unreachable(true);
    harness.adapter.broadcast(&signed).await.unwrap();
    assert_eq!(harness.node.broadcast_endpoints(), vec![Some(ENDPOINT.to_owned()), None]);
    assert_eq!(harness.node.published().len(), 1);

    let refused = Harness::new().await;
    refused.node.refuse_with(Some(refusal("fee too low")));
    let unsigned = refused.adapter.build_tx(&refused.request(Some(1_000))).await.unwrap();
    let signed = refused.adapter.sign_tx(&unsigned, &[refused.spend_key()]).unwrap();
    refused.adapter.broadcast(&signed).await.unwrap_err();
    assert_eq!(
        refused.node.broadcast_endpoints(),
        vec![Some(ENDPOINT.to_owned())],
        "a refusal is the ring node's answer, not a reason to ask another"
    );
}

#[derive(Debug)]
struct FailOnceReservationStore {
    stored: Arc<MemoryCursorStore>,
    node: Arc<FakeNode>,
    should_fail_reserve: AtomicBool,
    reserved_before_broadcast: Mutex<Option<CursorBytes>>,
}

#[async_trait]
impl CursorStore for FailOnceReservationStore {
    async fn load_scans(
        &self,
        scopes: &[CursorScope],
        streams: &[ScanStream],
    ) -> Result<Vec<ScanAdvance>, CoreError> {
        self.stored.load_scans(scopes, streams).await
    }

    async fn load_reservations(
        &self,
        scopes: &[CursorScope],
        slots: &[ReservationSlot],
    ) -> Result<Vec<HeldReservation>, CoreError> {
        self.stored.load_reservations(scopes, slots).await
    }

    async fn advance(
        &self,
        scope: CursorScope,
        stream: ScanStream,
        cursor: CursorBytes,
    ) -> Result<(), CoreError> {
        self.stored.advance(scope, stream, cursor).await
    }

    async fn reserve(
        &self,
        scope: CursorScope,
        slot: ReservationSlot,
        payload: CursorBytes,
    ) -> Result<(), CoreError> {
        if self.should_fail_reserve.swap(false, Ordering::SeqCst) {
            return Err(CoreError::internal_without_source("the reservation store is unavailable"));
        }
        self.stored.reserve(scope, slot, payload.clone()).await?;
        if self.node.broadcast_endpoints().is_empty() {
            *self.reserved_before_broadcast.lock() = Some(payload);
        }
        Ok(())
    }

    async fn reserve_all(&self, reservations: Vec<HeldReservation>) -> Result<(), CoreError> {
        self.stored.reserve_all(reservations).await
    }
}

#[tokio::test]
async fn retrying_after_reservation_persistence_fails_never_sends_untracked_bytes() {
    let mut harness = Harness::new().await;
    let cursors = Arc::new(FailOnceReservationStore {
        stored: Arc::clone(&harness.cursors),
        node: Arc::clone(&harness.node),
        should_fail_reserve: AtomicBool::new(false),
        reserved_before_broadcast: Mutex::new(None),
    });
    harness.adapter = fixture_adapter(
        Arc::<FakeNode>::clone(&harness.node),
        Arc::<FailOnceReservationStore>::clone(&cursors),
        Arc::<FakeClock>::clone(&harness.clock),
        config(),
    )
    .await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    cursors.should_fail_reserve.store(true, Ordering::SeqCst);

    let error = harness.adapter.broadcast(&signed).await.expect_err("reservation storage failed");
    assert_eq!(error.code(), ErrorCode::Internal, "{error:?}");
    assert!(!cursors.should_fail_reserve.load(Ordering::SeqCst));
    assert!(harness.node.broadcast_endpoints().is_empty());
    let raw = signed.raw.as_bytes();
    let stored = stored_sends(&*cursors).await.unwrap().expect("the build stored its ring");
    assert!(
        stored.with_bytes(|bytes| !bytes.windows(raw.len()).any(|window| window == raw)),
        "the failed reservation stored no send"
    );
    *cursors.reserved_before_broadcast.lock() = None;

    let retry = harness.adapter.broadcast(&signed).await;
    let published = harness.node.published();
    assert!(
        published.is_empty() || cursors.reserved_before_broadcast.lock().is_some(),
        "retry delivered {} transaction(s) without a successful reservation before delivery: {retry:?}",
        published.len()
    );
    if published.is_empty() {
        assert!(retry.is_err(), "a refused retry must report its failure");
        assert!(harness.node.broadcast_endpoints().is_empty());
    } else {
        assert_eq!(retry.unwrap(), signed.txid);
        assert_eq!(published, vec![signed.raw.as_bytes().to_vec()]);
        assert_eq!(in_flight(&harness.adapter), 1);
        assert!(account_balance(&harness.adapter, 0).reserved() > Amount::ZERO);
        let before = cursors.reserved_before_broadcast.lock().clone().unwrap();
        let after = stored_sends(&*cursors).await.unwrap().expect("the send is durable");
        let raw = signed.raw.as_bytes();
        for held in [before, after] {
            assert!(held.with_bytes(|bytes| bytes.windows(raw.len()).any(|window| window == raw)));
            for image in key_images(&signed) {
                assert!(held.with_bytes(|bytes| bytes.windows(32).any(|window| window == image)));
            }
        }
    }
}

#[tokio::test]
async fn a_refused_send_whose_release_cannot_be_stored_stays_unresolved() {
    let mut harness = Harness::new().await;
    let cursors = Arc::new(FailOnceReservationStore {
        stored: Arc::clone(&harness.cursors),
        node: Arc::clone(&harness.node),
        should_fail_reserve: AtomicBool::new(false),
        reserved_before_broadcast: Mutex::new(None),
    });
    harness.adapter = fixture_adapter(
        Arc::<FakeNode>::clone(&harness.node),
        Arc::<FailOnceReservationStore>::clone(&cursors),
        Arc::<FakeClock>::clone(&harness.clock),
        config(),
    )
    .await;
    harness.node.refuse_with(Some(refusal("fee too low")));
    harness.node.hook_broadcasts(move |_| {
        cursors.should_fail_reserve.store(true, Ordering::SeqCst);
        Box::pin(async {})
    });
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    let error = harness.adapter.broadcast(&signed).await.expect_err("the node refused it");
    assert_eq!(
        (error.code(), in_flight(&harness.adapter)),
        (ErrorCode::Unresolved, 1),
        "the stored reservation would have the next session send it again: {error}"
    );
}

#[tokio::test]
async fn a_send_that_already_landed_is_never_answered_as_if_it_had_not_gone_out() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let landed = harness.tip + 1;
    harness.node.serve(base_chain(harness.height).landed(landed, 1, &signed).finish());
    harness.node.set_tip(landed);
    harness.sync().await;
    assert_eq!(in_flight(&harness.adapter), 0, "the scan settled it");
    let error = harness.adapter.broadcast(&signed).await.expect_err("it is no longer in flight");
    assert_eq!(error.code(), ErrorCode::Unresolved, "{error}");
}

#[tokio::test]
async fn a_refusal_the_network_will_never_accept_releases_the_inputs_at_once() {
    let harness = Harness::new().await;
    let spendable = account_balance(&harness.adapter, 0).spendable();
    harness.node.refuse_with(Some(refusal("double spend")));

    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    let error = harness.adapter.broadcast(&signed).await.expect_err("a double spend");
    assert_eq!(error.code(), ErrorCode::Rejected, "{error}");
    assert!(
        matches!(&error, ChainError::Rejected(rejection)
            if rejection.kind == RejectionKind::DoubleSpend),
        "{error}"
    );

    assert_eq!(in_flight(&harness.adapter), 0, "nothing is in flight");
    assert_eq!(
        account_balance(&harness.adapter, 0).spendable(),
        spendable,
        "the inputs went straight back"
    );
    let raw = signed.raw.as_bytes();
    let blob = stored_sends(&*harness.cursors).await.unwrap().expect("the build stored its ring");
    assert!(
        blob.with_bytes(|bytes| !bytes.windows(raw.len()).any(|window| window == raw)),
        "a refused transaction is still reserved on disk"
    );
}

#[tokio::test]
async fn a_refusal_another_node_might_accept_keeps_the_reservation() {
    let harness = Harness::new().await;
    harness.node.refuse_with(Some(refusal("not relayed")));

    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    let error = harness.adapter.broadcast(&signed).await.expect_err("this node declined");
    assert_eq!(error.code(), ErrorCode::Unresolved, "{error}");
    assert_eq!(
        in_flight(&harness.adapter),
        1,
        "another node may accept it, so its inputs stay committed"
    );

    harness.node.refuse_with(None);
    assert_eq!(harness.adapter.broadcast(&signed).await.unwrap(), signed.txid);
    assert_eq!(
        harness.node.broadcast_endpoints(),
        vec![Some(ENDPOINT.to_owned()), Some(ENDPOINT.to_owned())]
    );
    assert_eq!(in_flight(&harness.adapter), 1);
}

#[tokio::test]
async fn bytes_that_are_not_one_monero_transaction_never_reach_a_node() {
    let harness = Harness::new().await;
    let (_, signed) = harness.send(Some(1_000)).await;
    let sent = harness.node.published().len();

    let mut trailing = signed.raw.as_bytes().to_vec();
    trailing.push(0);
    let extra = SignedTx { raw: RawTx::from_bytes(trailing), txid: signed.txid.clone() };
    let error = harness.adapter.broadcast(&extra).await.expect_err("trailing bytes");
    assert_eq!(error.code(), ErrorCode::Signing, "{error}");
    assert_eq!(harness.node.published().len(), sent, "nothing went out");
}

#[tokio::test]
async fn a_refusal_that_says_it_did_not_land_releases_the_inputs() {
    let harness = Harness::new().await;
    let spendable = account_balance(&harness.adapter, 0).spendable();
    harness.node.refuse_with(Some(refusal("transaction fee is too low")));

    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    let error = harness.adapter.broadcast(&signed).await.expect_err("a fee below the floor");
    assert!(
        matches!(&error, ChainError::Rejected(rejection)
            if rejection.retry == RetryPolicy::DidNotLand),
        "{error}"
    );

    assert_eq!(
        in_flight(&harness.adapter),
        0,
        "the transaction is in no mempool, so nothing may follow it up and resend it"
    );
    assert_eq!(
        account_balance(&harness.adapter, 0).spendable(),
        spendable,
        "the rebuild the refusal asks for needs these inputs back"
    );
}

#[tokio::test]
async fn bug_a_refusal_from_another_node_keeps_a_send_whose_ring_node_may_have_taken_it() {
    let harness = Harness::new().await;
    harness.node.lose_named_answers();
    harness.node.refuse_with(Some(refusal("busy")));

    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    let error = harness.adapter.broadcast(&signed).await.expect_err("no node confirmed it");
    assert_eq!(
        harness.node.published(),
        vec![signed.raw.as_bytes().to_vec()],
        "the ring node took the bytes and only its answer was lost"
    );

    assert_eq!(
        (error.code(), in_flight(&harness.adapter)),
        (ErrorCode::Unresolved, 1),
        "expected the send to stay unresolved with its inputs reserved, since the ring node may \
         relay it, but a second node's refusal released them: {error}"
    );
}

#[tokio::test(start_paused = true)]
async fn bug_a_refused_first_attempt_keeps_a_send_an_overlapping_pass_delivered() {
    let harness = Harness::new().await;
    let unsigned = harness.adapter.build_tx(&harness.request(Some(1_000))).await.unwrap();
    let signed = harness.adapter.sign_tx(&unsigned, &[harness.spend_key()]).unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    harness.node.hook_broadcasts({
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        move |endpoint| {
            let should_hold = endpoint.is_some();
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Box::pin(async move {
                if should_hold {
                    entered.notify_one();
                    release.notified().await;
                }
            })
        }
    });

    let overlapping = async {
        entered.notified().await;
        harness.node.set_named_unreachable(true);
        let _ = timeout(Duration::from_secs(60), harness.sync()).await;
        harness.node.set_named_unreachable(false);
        harness.node.refuse_with(Some(refusal("invalid input")));
        release.notify_one();
    };
    let (sent, ()) = tokio::join!(harness.adapter.broadcast(&signed), overlapping);

    let delivered = harness.node.published().len();
    let is_reported_unsent = matches!(sent, Err(ChainError::Rejected(_)));
    assert!(
        delivered == 0 || (in_flight(&harness.adapter) == 1 && !is_reported_unsent),
        "expected a send another node took from a pass to stay in flight, but the refusal the ring \
         node gave the first attempt released its inputs: {delivered} delivered, {} in flight, and \
         the broadcast answered {sent:?}",
        in_flight(&harness.adapter)
    );
}
