use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use super::{ControlledCursorStore, FakeEventSink, MemoryCursorStore};
use crate::adapter::ChainAdapter;
use crate::address::WatchedAddress;
use crate::amount::Amount;
use crate::clock::Deadline;
use crate::cursor::{CursorBytes, CursorScope, CursorStore, ReservationSlot};
use crate::error::{ChainError, ErrorCode};
use crate::record::{TxDirection, TxOutcome, TxRecord, TxSource};
use crate::secret::KeyMaterial;
use crate::send::{SignedTx, TxPreview, TxRequest, UnsignedTx};
use crate::txid::TxId;

/// What becomes of a payment the wallet offers to the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Taken,
    /// The bytes left, and no answer came back.
    Unanswered,
    /// No endpoint is up, so nothing leaves.
    Unreachable,
}

/// A scripted network with one funded address, for the rules the sends of every chain keep.
///
/// Every adapter made of one rig shares its network and its clock.
pub trait SendRig: Send + Sync {
    const SLOT: ReservationSlot;

    /// Whether the request can't be paid twice while the first payment is held or can still land.
    const IS_ONE_AT_A_TIME: bool = false;

    /// Of the first session. A node that checks what is stored before it takes a payment shares
    /// them.
    fn cursors(&self) -> Arc<MemoryCursorStore> {
        Arc::default()
    }

    fn open(self: &Arc<Self>, cursors: Arc<dyn CursorStore>) -> Box<dyn ChainAdapter>;

    fn watched(&self) -> WatchedAddress;

    fn request(&self) -> TxRequest;

    fn key(&self) -> KeyMaterial;

    /// From now on. A node that takes `signed` can have to answer with its id.
    fn answer_offers(&self, signed: &SignedTx, offer: Offer);

    /// What a pass states as the fee of a payment that is still followed.
    fn stated_fee(&self, preview: &TxPreview) -> Option<Amount> {
        Some(preview.fee)
    }

    /// The payments offered so far, as they were encoded for the node. One that met no endpoint
    /// may be left out.
    fn offers(&self) -> Vec<String>;
}

/// For a chain where a payment can only land for a while.
pub trait ExpiringRig: SendRig {
    /// Moves the network and the clock past the time a payment made so far can land in.
    fn expire(&self);
}

/// Makes a test of each named rule over a new rig.
#[macro_export]
macro_rules! send_rules {
    ($rig:expr => $($rule:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $rule() {
                $crate::test_util::$rule(|| $rig).await;
            }
        )+
    };
}

struct Session<R> {
    rig: Arc<R>,
    cursors: Arc<MemoryCursorStore>,
    adapter: Box<dyn ChainAdapter>,
}

impl<R: SendRig> Session<R> {
    async fn new(rig: Arc<R>) -> Self {
        let cursors = rig.cursors();
        Self::over(rig, cursors).await
    }

    async fn over(rig: Arc<R>, cursors: Arc<MemoryCursorStore>) -> Self {
        let adapter = rig.open(Arc::<MemoryCursorStore>::clone(&cursors));
        adapter.set_watch_set(&[rig.watched()]).await.expect("the address is admitted");
        Self { rig, cursors, adapter }
    }

    async fn restarted(self) -> Self {
        Self::over(self.rig, self.cursors).await
    }

    async fn assert_held(&self) {
        if R::IS_ONE_AT_A_TIME {
            let second = self.adapter.build_tx(&self.rig.request()).await;
            second.expect_err("the first payment keeps what it takes");
        }
    }

    async fn build(&self) -> UnsignedTx {
        self.adapter.build_tx(&self.rig.request()).await.expect("the address can pay")
    }

    async fn signed(&self) -> (UnsignedTx, SignedTx) {
        let unsigned = self.build().await;
        let signed = self.adapter.sign_tx(&unsigned, &[self.rig.key()]).expect("the owner signs");
        (unsigned, signed)
    }

    async fn sent(&self) -> (UnsignedTx, SignedTx) {
        let (unsigned, signed) = self.signed().await;
        self.offer(&signed, Offer::Taken).await.expect("the node takes it");
        (unsigned, signed)
    }

    async fn offer(&self, signed: &SignedTx, offer: Offer) -> Result<(), ChainError> {
        self.rig.answer_offers(signed, offer);
        self.adapter.broadcast(signed).await
    }

    #[track_caller]
    fn refuse(offered: Result<(), ChainError>, code: ErrorCode) {
        let refused = offered.expect_err("the payment does not go through");
        assert_eq!(refused.code(), code, "{refused:?}");
    }

    async fn discard(&self, unsigned: &UnsignedTx) {
        let tracker = self.adapter.pending_tracker().expect("the chain tracks its sends");
        tracker.discard(unsigned).await.expect("a discard needs no node");
    }

    async fn rows(&self, txid: &TxId) -> (bool, Vec<TxRecord>) {
        let sink = FakeEventSink::new();
        let passed = self.adapter.sync(Deadline::NEVER, &sink).await;
        let rows = sink.detected().into_iter().filter(|record| record.txid == *txid);
        (passed.is_ok(), rows.collect())
    }

    async fn assert_ends(&self, txid: &TxId, has_passed: bool, outcomes: &[TxOutcome]) {
        let (passed, rows) = self.rows(txid).await;
        let ends = rows.iter().filter(|row| row.source != TxSource::Broadcast);
        let ends: Vec<TxOutcome> = ends.map(|row| row.outcome).collect();
        assert_eq!((passed, ends.as_slice()), (has_passed, outcomes), "{rows:?}");
    }

    async fn assert_forgotten(&self, txid: &TxId) {
        let (passed, rows) = self.rows(txid).await;
        assert!(passed && rows.is_empty(), "passed: {passed}, {rows:?}");
    }

    async fn followed(&self, txid: &TxId) -> TxRecord {
        let (passed, mut rows) = self.rows(txid).await;
        rows.retain(|row| row.source == TxSource::Broadcast);
        assert!(passed && rows.len() == 1, "passed: {passed}, {rows:?}");
        self.assert_held().await;
        rows.remove(0)
    }

    async fn stored(&self) -> CursorBytes {
        let scope = CursorScope::Address(self.rig.watched().id);
        let stored = self.cursors.load_reservation(scope, R::SLOT).await;
        stored.expect("the memory store reads").expect("a send is stored")
    }

    async fn store(&self, bytes: CursorBytes) {
        let scope = CursorScope::Address(self.rig.watched().id);
        self.cursors.reserve(scope, R::SLOT, bytes).await.expect("the memory store writes");
    }

    fn refuse_writes(&self, is_refusing: bool) {
        self.cursors.reservation_refusal().store(is_refusing, Ordering::SeqCst);
    }

    fn assert_never_offered(&self) {
        let offers = self.rig.offers();
        assert!(offers.is_empty(), "{offers:?}");
    }
}

/// The store refuses to drop a payment whose last row it lost.
pub async fn a_payment_whose_end_was_lost_is_reported_again<R: ExpiringRig>(rig: fn() -> Arc<R>) {
    for has_restarted in [false, true] {
        let mut session = Session::new(rig()).await;
        let (_, signed) = session.sent().await;
        session.rig.expire();
        session.refuse_writes(true);
        session.assert_ends(&signed.txid, false, &[TxOutcome::Failed]).await;
        session.refuse_writes(false);
        if has_restarted {
            session = session.restarted().await;
        }
        session.assert_ends(&signed.txid, true, &[TxOutcome::Failed]).await;
        session.assert_forgotten(&signed.txid).await;
    }
}

/// The app can stop between the broadcast and the row the engine writes after it.
pub async fn a_payment_that_was_never_recorded_is_listed_after_a_restart<R: SendRig>(
    rig: fn() -> Arc<R>,
) {
    let session = Session::new(rig()).await;
    let (UnsignedTx { preview, .. }, signed) = session.sent().await;
    let session = session.restarted().await;
    let row = session.followed(&signed.txid).await;
    assert_eq!(
        (row.outcome, row.direction, row.timestamp),
        (TxOutcome::Unknown, TxDirection::Outgoing, None),
        "{row:?}"
    );
    let fee = session.rig.stated_fee(&preview);
    assert_eq!(
        (row.asset, row.amount, row.fee, row.counterparty),
        (preview.asset, preview.amount, fee, Some(preview.to)),
        "the row states what the review showed"
    );
}

pub async fn a_failed_read_of_stored_state_can_be_retried_and_blocks_nothing<R: SendRig>(
    rig: fn() -> Arc<R>,
) {
    let rig = rig();
    let cursors = Arc::new(ControlledCursorStore::default());
    let adapter = rig.open(Arc::<ControlledCursorStore>::clone(&cursors));
    let (watched, request) = ([rig.watched()], rig.request());
    for is_watched in [false, true] {
        cursors.reservation_failure().store(true, Ordering::SeqCst);
        let refreshed = adapter.set_watch_set(&watched).await;
        assert_eq!(refreshed.is_ok(), is_watched, "only a new address is read: {refreshed:?}");
        cursors.reservation_failure().store(false, Ordering::SeqCst);
        let quoted = adapter.quote_fee(&request).await;
        assert_eq!(quoted.is_ok(), is_watched, "only an address that was read pays: {quoted:?}");
        adapter.set_watch_set(&watched).await.expect("the store reads again");
    }
    for _ in 0..2 {
        cursors.scan_failure().store(true, Ordering::SeqCst);
        let pass = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
        pass.expect_err("a pass reads how far the last one came");
        cursors.scan_failure().store(false, Ordering::SeqCst);
        let pass = adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await;
        pass.expect("the store reads again");
    }
    adapter.build_tx(&request).await.expect("the address can pay");
}

pub async fn an_unreadable_stored_send_blocks_everything_and_is_left_as_it_was<R: SendRig>(
    rig: fn() -> Arc<R>,
) {
    let original = Session::new(rig()).await;
    let (_, signed) = original.sent().await;
    let stored = original.stored().await;
    let mut newer: Value =
        stored.with_bytes(|bytes| serde_json::from_slice(bytes)).expect("a json record");
    newer["version"] = json!(99);
    let offers = original.rig.offers();
    for bytes in [b"not json".to_vec(), newer.to_string().into_bytes(), br#"{"version":1}"#.into()]
    {
        let cursors = Arc::new(MemoryCursorStore::new());
        let adapter = original.rig.open(Arc::<MemoryCursorStore>::clone(&cursors));
        let session = Session { rig: Arc::clone(&original.rig), cursors, adapter };
        session.store(CursorBytes::copied(&bytes)).await;
        let adapter = &session.adapter;
        for _ in 0..2 {
            adapter.set_watch_set(&[session.rig.watched()]).await.expect_err("a watch");
            adapter.build_tx(&session.rig.request()).await.expect_err("a build");
            adapter.broadcast(&signed).await.expect_err("a broadcast");
            adapter.sync(Deadline::NEVER, &FakeEventSink::new()).await.expect_err("a pass");
        }
        let is_kept = session.stored().await.with_bytes(|stored| stored == bytes);
        assert!(is_kept && session.cursors.reserve_count() == 1, "the record was written over");
        assert_eq!(session.rig.offers(), offers, "nothing is sent");
    }
}

pub async fn an_unclear_broadcast_survives_a_discard_and_a_restart<R: SendRig>(
    rig: fn() -> Arc<R>,
) {
    let session = Session::new(rig()).await;
    let (unsigned, signed) = session.signed().await;
    let offered = session.offer(&signed, Offer::Unanswered).await;
    Session::<R>::refuse(offered, ErrorCode::Unresolved);
    session.discard(&unsigned).await;
    session.followed(&signed.txid).await;
    session.restarted().await.followed(&signed.txid).await;
}

pub async fn a_pass_offers_an_unclear_payment_again_as_the_same_bytes<R: SendRig>(
    rig: fn() -> Arc<R>,
) {
    let session = Session::new(rig()).await;
    let (_, signed) = session.signed().await;
    let offered = session.offer(&signed, Offer::Unanswered).await;
    Session::<R>::refuse(offered, ErrorCode::Unresolved);
    let session = session.restarted().await;
    session.followed(&signed.txid).await;
    let offers = session.rig.offers();
    assert!(matches!(offers.as_slice(), [first, second] if first == second), "{offers:?}");
}

pub async fn a_discarded_build_leaves_nothing_behind<R: SendRig>(rig: fn() -> Arc<R>) {
    let session = Session::new(rig()).await;
    let (unsigned, signed) = session.signed().await;
    session.assert_held().await;
    session.discard(&unsigned).await;
    session.discard(&unsigned).await;
    assert!(session.cursors.is_empty(), "a build is stored only once it is sent");
    let refused = session.offer(&signed, Offer::Taken).await.expect_err("it was given up");
    assert_ne!(refused.code(), ErrorCode::Unresolved, "{refused:?}");
    session.assert_forgotten(&signed.txid).await;
    session.assert_never_offered();
    session.build().await;
}

pub async fn a_payment_no_endpoint_was_offered_is_dropped_and_never_sent<R: SendRig>(
    rig: fn() -> Arc<R>,
) {
    let session = Session::new(rig()).await;
    let (_, signed) = session.signed().await;
    let offered = session.offer(&signed, Offer::Unreachable).await;
    Session::<R>::refuse(offered, ErrorCode::EndpointsDown);
    let offers = session.rig.offers();
    session.rig.answer_offers(&signed, Offer::Taken);
    session.assert_forgotten(&signed.txid).await;
    let unsigned = session.build().await;
    session.discard(&unsigned).await;
    let session = session.restarted().await;
    session.assert_forgotten(&signed.txid).await;
    session.build().await;
    assert_eq!(session.rig.offers(), offers, "no pass sends it");
}

pub async fn a_payment_that_may_have_left_stays_followed_once_no_endpoint_is_up<R: SendRig>(
    rig: fn() -> Arc<R>,
) {
    let session = Session::new(rig()).await;
    let (_, signed) = session.signed().await;
    for offer in [Offer::Unanswered, Offer::Unreachable] {
        let offered = session.offer(&signed, offer).await;
        Session::<R>::refuse(offered, ErrorCode::Unresolved);
    }
    session.restarted().await.followed(&signed.txid).await;
}

/// The caller was told that the send failed, so one made in its place would land beside it.
pub async fn a_payment_that_could_not_be_stored_is_never_sent<R: SendRig>(rig: fn() -> Arc<R>) {
    let session = Session::new(rig()).await;
    let (_, signed) = session.signed().await;
    session.refuse_writes(true);
    let offered = session.offer(&signed, Offer::Taken).await;
    Session::<R>::refuse(offered, ErrorCode::Storage);
    session.refuse_writes(false);
    session.assert_forgotten(&signed.txid).await;
    session.assert_never_offered();
    session.build().await;
}

/// The write lands and is still reported as failed, as when the disk refuses the last sync.
pub async fn a_payment_stored_by_a_write_that_reported_a_failure_is_never_sent<R: SendRig>(
    rig: fn() -> Arc<R>,
) {
    let session = Session::new(rig()).await;
    let (_, signed) = session.signed().await;
    session.cursors.lost_answer().store(true, Ordering::SeqCst);
    let offered = session.offer(&signed, Offer::Taken).await;
    Session::<R>::refuse(offered, ErrorCode::Storage);
    let session = session.restarted().await;
    session.assert_forgotten(&signed.txid).await;
    session.assert_never_offered();
}

pub async fn a_second_attempt_that_cannot_be_stored_is_unresolved<R: SendRig>(rig: fn() -> Arc<R>) {
    let session = Session::new(rig()).await;
    let (_, signed) = session.sent().await;
    session.refuse_writes(true);
    let offered = session.offer(&signed, Offer::Taken).await;
    Session::<R>::refuse(offered, ErrorCode::Unresolved);
    assert_eq!(session.rig.offers().len(), 1, "the second attempt never leaves");
}

pub async fn watching_the_same_address_again_brings_no_settled_send_back<R: ExpiringRig>(
    rig: fn() -> Arc<R>,
) {
    let session = Session::new(rig()).await;
    let (_, signed) = session.sent().await;
    let stored = session.stored().await;
    session.rig.expire();
    session.assert_ends(&signed.txid, true, &[TxOutcome::Failed]).await;
    session.store(stored).await;
    let watched = [session.rig.watched()];
    let (first, second) = tokio::join!(
        session.adapter.set_watch_set(&watched),
        session.adapter.set_watch_set(&watched)
    );
    first.expect("the address is still admitted");
    second.expect("the address is still admitted");
    session.assert_forgotten(&signed.txid).await;
    session.build().await;
}
