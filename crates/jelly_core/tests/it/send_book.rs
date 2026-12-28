use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    BookedPayment, ChainError, ChainId, CursorBytes, CursorScope, CursorStore, HeldSend, RawTx,
    ReservationSlot, SendBook, SignedTx, TxId, Undelivered, test_util::MemoryCursorStore,
};
use tokio::{join, select};

const SLOT: ReservationSlot = ReservationSlot::TronSends;

#[derive(Debug, Clone, PartialEq)]
struct Payment(String);

impl BookedPayment for Payment {
    const SLOT: ReservationSlot = SLOT;

    fn encode(sent: &[(Self, SignedTx)]) -> CursorBytes {
        let names: Vec<&str> = sent.iter().map(|(payment, _)| payment.0.as_str()).collect();
        CursorBytes::new(names.join(",").into_bytes())
    }

    fn decode(_address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        let names = str::from_utf8(payload).map_err(|error| error.to_string())?;
        let names = names.split(',').filter(|name| !name.is_empty());
        Ok(names.map(|name| (payment(name), signed(name))).collect())
    }
}

fn payment(name: &str) -> Payment {
    Payment(name.to_owned())
}

fn signed(name: &str) -> SignedTx {
    let raw = RawTx::from_bytes(name.as_bytes().to_vec());
    SignedTx { raw, txid: TxId::new(ChainId::Tron, name) }
}

fn txid(name: &str) -> TxId {
    signed(name).txid
}

fn book() -> (Arc<MemoryCursorStore>, SendBook<Payment>) {
    let store = Arc::new(MemoryCursorStore::new());
    let book = SendBook::new(Arc::<MemoryCursorStore>::clone(&store));
    (store, book)
}

fn sign(book: &SendBook<Payment>, address_ids: &[i64], name: &str) {
    book.track(address_ids.to_vec(), payment(name), signed(name));
}

async fn stored(store: &MemoryCursorStore, address_id: i64) -> Option<String> {
    let scope = CursorScope::Address(address_id);
    let payload = store.load_reservation(scope, SLOT).await.expect("the store reads")?;
    Some(payload.with_bytes(|bytes| String::from_utf8_lossy(bytes).into_owned()))
}

fn names(book: &SendBook<Payment>) -> Vec<String> {
    book.all().into_iter().map(|held| held.payment.0).collect()
}

async fn accepted(_payment: Payment) -> Result<(), Undelivered> {
    Ok(())
}

async fn refused(_payment: Payment) -> Result<(), Undelivered> {
    Err(Undelivered { error: ChainError::rpc("refused"), is_absent: true })
}

async fn lost(_payment: Payment) -> Result<(), Undelivered> {
    Err(Undelivered { error: ChainError::rpc("no answer"), is_absent: false })
}

#[tokio::test]
async fn a_send_is_stored_and_marked_before_its_attempt_starts() {
    let (store, book) = book();
    sign(&book, &[7], "one");
    let attempt = async |_payment| {
        assert_eq!(stored(&store, 7).await.as_deref(), Some("one"));
        assert!(book.has_left(&txid("one")) && book.find(&txid("one")).unwrap().is_sent());
        Ok(())
    };
    book.submit(&signed("one"), attempt).await.unwrap();
}

#[tokio::test]
async fn an_attempt_never_starts_for_a_send_that_could_not_be_stored() {
    let (store, book) = book();
    let never = async |_payment| unreachable!("the send isn't stored");
    sign(&book, &[7], "one");
    store.reservation_refusal().store(true, Ordering::SeqCst);
    let unwritten = book.submit(&signed("one"), never).await.unwrap_err();
    assert!(matches!(unwritten, ChainError::Storage { .. }), "{unwritten:?}");
    assert!(names(&book).is_empty() && !book.has_left(&txid("one")), "it is given up");

    store.reservation_refusal().store(false, Ordering::SeqCst);
    let gone = book.submit(&signed("one"), never).await.unwrap_err();
    assert!(matches!(gone, ChainError::Expired), "{gone:?}");

    sign(&book, &[7], "two");
    book.submit(&signed("two"), lost).await.unwrap_err();
    store.reservation_refusal().store(true, Ordering::SeqCst);
    let again = book.submit(&signed("two"), never).await.unwrap_err();
    assert!(matches!(again, ChainError::Unresolved(_)), "an endpoint may have it: {again:?}");
    assert_eq!(names(&book), ["two"], "so it is still followed");
}

#[tokio::test]
async fn only_a_first_attempt_that_no_endpoint_took_ends_a_send() {
    let (store, book) = book();
    sign(&book, &[7], "refused");
    let error = book.submit(&signed("refused"), refused).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
    assert!(names(&book).is_empty() && !book.has_left(&txid("refused")));
    assert_eq!(stored(&store, 7).await.as_deref(), Some(""), "it can't go out after a restart");

    sign(&book, &[7], "lost");
    for attempt in 1..3 {
        let error = if attempt == 1 {
            book.submit(&signed("lost"), lost).await.unwrap_err()
        } else {
            book.submit(&signed("lost"), refused).await.unwrap_err()
        };
        assert!(matches!(error, ChainError::Unresolved(_)), "attempt {attempt}: {error:?}");
        assert_eq!(names(&book), ["lost"], "attempt {attempt}");
        assert_eq!(stored(&store, 7).await.as_deref(), Some("lost"), "attempt {attempt}");
    }
}

#[tokio::test]
async fn a_refused_send_the_store_does_not_let_go_of_stays_followed() {
    let (store, book) = book();
    sign(&book, &[7], "one");
    let attempt = async |payment| {
        store.reservation_refusal().store(true, Ordering::SeqCst);
        refused(payment).await
    };
    let error = book.submit(&signed("one"), attempt).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    assert_eq!(names(&book), ["one"], "the stored one goes out again after a restart");
    assert!(book.has_left(&txid("one")));
}

#[tokio::test]
async fn a_pass_leaves_a_send_alone_while_its_first_attempt_is_out() {
    let (_store, book) = book();
    sign(&book, &[7], "one");
    let attempt = async |payment| {
        assert!(book.followed().is_empty() && book.followed_at(7).is_empty());
        assert_eq!(names(&book), ["one"]);
        lost(payment).await
    };
    book.submit(&signed("one"), attempt).await.unwrap_err();
    assert_eq!((book.followed().len(), book.followed_at(7).len()), (1, 1), "it is over");
    assert_eq!(book.followed_at(9), []);
    let again = async |payment| {
        assert_eq!(book.followed().len(), 1, "a pass can have sent it by now");
        accepted(payment).await
    };
    book.submit(&signed("one"), again).await.unwrap();
}

/// A pass gives up an expired build, and the write it runs beside can't be taken back.
#[tokio::test]
async fn a_send_given_up_while_it_is_being_stored_is_followed() {
    let (store, book) = book();
    sign(&book, &[7], "one");
    store.reservation_pause().store(true, Ordering::SeqCst);
    let one = signed("one");
    let (sent, ()) = join!(book.submit(&one, accepted), async {
        store.entered().notified().await;
        book.release_unsent(|_| true);
        store.resume().notify_one();
    });
    sent.unwrap();
    assert_eq!(names(&book), ["one"]);
    assert_eq!(stored(&store, 7).await.as_deref(), Some("one"));
}

#[tokio::test]
async fn an_ended_send_is_forgotten_only_once_the_store_has_let_go_of_it() {
    let (store, book) = book();
    for name in ["one", "two"] {
        sign(&book, &[7], name);
        book.submit(&signed(name), accepted).await.unwrap();
    }
    store.reservation_refusal().store(true, Ordering::SeqCst);
    book.settle(&txid("one")).await.unwrap_err();
    assert_eq!(names(&book), ["one", "two"], "its end is reported again");

    store.reservation_refusal().store(false, Ordering::SeqCst);
    assert!(book.settle(&txid("one")).await.unwrap());
    assert!(!book.settle(&txid("one")).await.unwrap(), "it is already gone");
    sign(&book, &[9], "unsent");
    assert!(!book.settle(&txid("unsent")).await.unwrap());
    book.release_unsent(|_| true);
    assert_eq!(names(&book), ["two"]);
    assert_eq!(stored(&store, 7).await.as_deref(), Some("two"));
    assert!(book.has_left(&txid("one")), "an endpoint had it");
}

#[tokio::test]
async fn a_send_from_several_addresses_is_stored_under_each_and_loads_as_one() {
    let (store, book) = book();
    sign(&book, &[7, 9], "pooled");
    sign(&book, &[9], "alone");
    for name in ["pooled", "alone"] {
        book.submit(&signed(name), accepted).await.unwrap();
    }
    assert_eq!(stored(&store, 7).await.as_deref(), Some("pooled"));
    assert_eq!(stored(&store, 9).await.as_deref(), Some("pooled,alone"));

    let restarted = SendBook::<Payment>::new(Arc::<MemoryCursorStore>::clone(&store));
    restarted.load(&[7, 9]).await.unwrap();
    restarted.load(&[9]).await.unwrap();
    assert_eq!(names(&restarted), ["pooled", "alone"]);
    assert!(restarted.all().iter().all(HeldSend::is_sent));
    assert!(restarted.has_left(&txid("pooled")));

    restarted.retain(&[9]);
    assert_eq!(restarted.at(7), []);
    restarted.settle(&txid("pooled")).await.unwrap();
    assert_eq!(stored(&store, 9).await.as_deref(), Some("alone"));
    restarted.retain(&[]);
    assert!(names(&restarted).is_empty());
}

#[tokio::test]
async fn an_unreadable_send_blocks_every_other_and_is_left_as_it_was() {
    let (store, book) = book();
    let scope = CursorScope::Address(7);
    store.reserve(scope, SLOT, CursorBytes::copied(&[0xff])).await.unwrap();
    sign(&book, &[9], "held");
    let never = async |_payment| unreachable!("every send is blocked");
    for _ in 0..2 {
        book.load(&[7]).await.unwrap_err();
        book.ensure_readable().unwrap_err();
        book.settle(&txid("held")).await.unwrap_err();
    }
    let held = book.submit(&signed("held"), never).await.unwrap_err();
    assert!(matches!(held, ChainError::Internal { .. }), "it never left: {held:?}");
    let unknown = book.submit(&signed("unknown"), never).await.unwrap_err();
    assert!(matches!(unknown, ChainError::Unresolved(_)), "it may be the stored one: {unknown:?}");
    assert_eq!(store.reserve_count(), 1, "nothing wrote over it");
}

#[tokio::test]
async fn an_address_that_takes_one_payment_at_a_time_replaces_only_an_unsent_one() {
    let (_store, book) = book();
    assert!(book.hold_alone(7, payment("first")));
    assert!(book.hold_alone(7, payment("second")));
    assert!(book.hold_alone(9, payment("other")));
    assert_eq!(names(&book), ["second", "other"]);
    book.attach_signed(&payment("first"), &signed("first")).unwrap_err();
    assert!(book.attach_signed(&payment("second"), &signed("second")).unwrap());
    book.submit(&signed("second"), accepted).await.unwrap();
    assert!(!book.hold_alone(7, payment("third")));
    assert!(!book.attach_signed(&payment("second"), &signed("second")).unwrap());
    book.release_unsent(|_| true);
    assert_eq!(names(&book), ["second"]);
}

#[tokio::test]
async fn a_send_whose_write_landed_but_was_reported_as_failed_is_taken_back() {
    let (store, book) = book();
    for name in ["sent", "failed"] {
        sign(&book, &[7], name);
    }
    book.submit(&signed("sent"), accepted).await.unwrap();
    store.lost_answer().store(true, Ordering::SeqCst);
    let never = async |_payment| unreachable!("the write failed");
    book.submit(&signed("failed"), never).await.unwrap_err();
    assert_eq!(stored(&store, 7).await.as_deref(), Some("sent"), "a restart would send it");
}

#[tokio::test]
async fn a_sent_payment_that_is_signed_again_goes_out_as_it_was() {
    let (_store, book) = book();
    sign(&book, &[7], "one");
    book.submit(&signed("one"), lost).await.unwrap_err();
    let again = SignedTx { raw: RawTx::from_bytes(b"new nonce".to_vec()), ..signed("one") };
    assert_eq!(book.track(vec![7], payment("one"), again), signed("one"));
    assert_eq!(names(&book), ["one"]);
}

#[tokio::test]
async fn an_adopted_payment_is_stored_and_followed_like_one_that_was_sent() {
    let (store, book) = book();
    book.adopt(vec![7, 9], payment("one"), signed("one")).await.unwrap();
    assert_eq!(stored(&store, 9).await.as_deref(), Some("one"));
    assert!(book.has_left(&txid("one")) && book.find(&txid("one")).unwrap().is_sent());
    let error = book.submit(&signed("one"), refused).await.unwrap_err();
    assert!(matches!(error, ChainError::Unresolved(_)), "an endpoint had it: {error:?}");
}

#[tokio::test]
async fn a_change_to_a_sent_payment_is_stored_once_the_store_takes_it() {
    let (store, book) = book();
    sign(&book, &[7], "one");
    sign(&book, &[9], "two");
    book.submit(&signed("one"), accepted).await.unwrap();
    let writes = store.reserve_count();
    let rename = |from: &str, to: &str| {
        book.edit(|payment| {
            let is_it = payment.0 == from;
            if is_it {
                to.clone_into(&mut payment.0);
            }
            is_it
        });
    };
    rename("two", "three");
    book.save().await.unwrap();
    assert_eq!(store.reserve_count(), writes, "only a sent one is stored");

    rename("one", "uno");
    store.reservation_refusal().store(true, Ordering::SeqCst);
    book.save().await.unwrap_err();
    assert_eq!(stored(&store, 7).await.as_deref(), Some("one"));
    store.reservation_refusal().store(false, Ordering::SeqCst);
    for _ in 0..2 {
        book.save().await.unwrap();
        assert_eq!(stored(&store, 7).await.as_deref(), Some("uno"));
        assert_eq!(store.reserve_count(), writes + 1, "it is written once");
    }

    book.edit(|payment| {
        "memory only".clone_into(&mut payment.0);
        false
    });
    book.save().await.unwrap();
    assert_eq!(stored(&store, 7).await.as_deref(), Some("uno"));
}

/// A pass dates a payment while the write before its broadcast is still running.
#[tokio::test]
async fn a_change_made_while_a_payment_is_being_stored_is_kept() {
    let (store, book) = book();
    sign(&book, &[7], "one");
    store.reservation_pause().store(true, Ordering::SeqCst);
    let one = signed("one");
    let (sent, ()) = join!(book.submit(&one, accepted), async {
        store.entered().notified().await;
        book.edit(|payment| {
            "changed".clone_into(&mut payment.0);
            true
        });
        store.resume().notify_one();
    });
    sent.unwrap();
    let held = book.find(&txid("one")).unwrap();
    assert_eq!((held.payment.0.as_str(), held.is_sent()), ("changed", true));
    book.save().await.unwrap();
    assert_eq!(stored(&store, 7).await.as_deref(), Some("changed"));
}

#[tokio::test]
async fn a_send_stays_followed_when_the_write_that_would_end_it_is_canceled() {
    let (store, book) = book();
    sign(&book, &[7], "one");
    book.submit(&signed("one"), accepted).await.unwrap();
    store.reservation_pause().store(true, Ordering::SeqCst);
    let one = txid("one");
    select! {
        settled = book.settle(&one) => panic!("the store is paused: {settled:?}"),
        () = store.entered().notified() => {}
    }
    assert_eq!(names(&book), ["one"]);
    assert_eq!(stored(&store, 7).await.as_deref(), Some("one"));
    assert!(book.settle(&one).await.unwrap());
    assert_eq!(stored(&store, 7).await.as_deref(), Some(""));
}

/// The address that comes first here sent only the later payment.
#[tokio::test]
async fn sends_load_oldest_first_whatever_addresses_they_came_from() {
    let (store, book) = book();
    for (address_ids, name) in [(&[7][..], "a"), (&[3, 7], "b"), (&[3], "c"), (&[7], "d")] {
        sign(&book, address_ids, name);
        book.submit(&signed(name), accepted).await.unwrap();
    }
    for order in [[3, 7], [7, 3]] {
        let cursors: Arc<dyn CursorStore> = Arc::<MemoryCursorStore>::clone(&store);
        let restarted = SendBook::<Payment>::new(cursors);
        restarted.load(&order).await.unwrap();
        let names = names(&restarted);
        let place = |name: &str| names.iter().position(|loaded| loaded == name).unwrap();
        assert!(place("a") < place("b"), "{names:?}");
        assert!(place("b") < place("c") && place("b") < place("d"), "{names:?}");
    }
}
