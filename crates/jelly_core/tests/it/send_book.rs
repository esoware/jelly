use std::sync::Arc;
use std::sync::atomic::Ordering;

use jelly_core::{
    BookedPayment, ChainError, ChainId, CursorBytes, CursorScope, CursorStore, RawTx,
    ReservationSlot, SendBook, SignedTx, TxId, Undelivered, test_util::MemoryCursorStore,
};

#[derive(Debug, Clone, PartialEq)]
struct Payment(String);

impl BookedPayment for Payment {
    const SLOT: ReservationSlot = ReservationSlot::TronSends;

    fn encode(sent: &[(&Self, &SignedTx)]) -> CursorBytes {
        let names: Vec<&str> = sent.iter().map(|(payment, _)| payment.0.as_str()).collect();
        CursorBytes::new(names.join(",").into_bytes())
    }

    fn decode(_address_id: i64, payload: &[u8]) -> Result<Vec<(Self, SignedTx)>, String> {
        let names = str::from_utf8(payload).map_err(|error| error.to_string())?;
        let names = names.split(',').filter(|name| !name.is_empty());
        Ok(names.map(|name| (Self(name.to_owned()), signed(name))).collect())
    }
}

fn signed(name: &str) -> SignedTx {
    let raw = RawTx::from_bytes(name.as_bytes().to_vec());
    SignedTx { raw, txid: TxId::new(ChainId::Tron, name) }
}

fn book_over(store: &Arc<MemoryCursorStore>) -> SendBook<Payment> {
    SendBook::new(Arc::<MemoryCursorStore>::clone(store))
}

fn sign(book: &SendBook<Payment>, address_ids: &[i64], name: &str) {
    book.track(address_ids.to_vec(), Payment(name.to_owned()), signed(name));
}

async fn stored(store: &MemoryCursorStore, address_id: i64) -> String {
    let scope = CursorScope::Address(address_id);
    let row = store.load_reservation(scope, Payment::SLOT).await.expect("the store reads");
    row.expect("a row").with_bytes(|bytes| String::from_utf8_lossy(bytes).into_owned())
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

#[tokio::test]
async fn a_send_is_stored_before_its_attempt_and_no_pass_touches_it_meanwhile() {
    let store = Arc::new(MemoryCursorStore::new());
    let book = book_over(&store);
    sign(&book, &[7], "one");
    let attempt = async |_payment| {
        assert_eq!(stored(&store, 7).await, "one");
        assert!(book.followed().is_empty() && book.followed_at(7).is_empty());
        Ok(())
    };
    book.submit(&signed("one"), attempt).await.unwrap();
    assert_eq!((book.followed().len(), book.followed_at(7).len()), (1, 1));
}

#[tokio::test]
async fn a_send_that_could_not_be_stored_never_leaves_and_no_restart_sends_it() {
    let store = Arc::new(MemoryCursorStore::new());
    let book = book_over(&store);
    let never = async |_payment| unreachable!("the send isn't stored");
    for name in ["sent", "failed"] {
        sign(&book, &[7], name);
    }
    book.submit(&signed("sent"), accepted).await.unwrap();
    store.lost_answer().store(true, Ordering::SeqCst);
    let unwritten = book.submit(&signed("failed"), never).await.unwrap_err();
    assert!(matches!(unwritten, ChainError::Storage { .. }), "{unwritten:?}");
    assert_eq!((names(&book), stored(&store, 7).await), (vec!["sent".into()], "sent".into()));
    let gone = book.submit(&signed("failed"), never).await.unwrap_err();
    assert!(matches!(gone, ChainError::Expired), "{gone:?}");

    store.reservation_refusal().store(true, Ordering::SeqCst);
    let again = book.submit(&signed("sent"), never).await.unwrap_err();
    assert!(matches!(again, ChainError::Unresolved(_)), "an endpoint may have it: {again:?}");
    book.settle(&signed("sent").txid).await.unwrap_err();
    assert_eq!(names(&book), ["sent"], "its end is reported again");
}

#[tokio::test]
async fn only_a_first_attempt_that_no_endpoint_took_ends_a_send() {
    let store = Arc::new(MemoryCursorStore::new());
    let book = book_over(&store);
    sign(&book, &[7], "one");
    let error = book.submit(&signed("one"), refused).await.unwrap_err();
    assert!(matches!(error, ChainError::Rpc(_)), "{error:?}");
    assert!(names(&book).is_empty() && stored(&store, 7).await.is_empty());

    sign(&book, &[7], "one");
    let lost =
        async |_payment| Err(Undelivered { error: ChainError::rpc("no answer"), is_absent: false });
    let first = book.submit(&signed("one"), lost).await.unwrap_err();
    let second = book.submit(&signed("one"), refused).await.unwrap_err();
    for error in [first, second] {
        assert!(matches!(error, ChainError::Unresolved(_)), "{error:?}");
    }
    assert_eq!((names(&book), stored(&store, 7).await), (vec!["one".into()], "one".into()));

    let resigned = SignedTx { raw: RawTx::from_bytes(b"new nonce".to_vec()), ..signed("one") };
    let kept = book.track(vec![7], Payment("one".to_owned()), resigned);
    assert_eq!(kept, signed("one"), "what was sent goes out again as it was");
}

#[tokio::test]
async fn sends_from_several_addresses_load_once_each_and_oldest_first() {
    let store = Arc::new(MemoryCursorStore::new());
    let book = book_over(&store);
    for (address_ids, name) in [(&[7][..], "a"), (&[3, 7], "b"), (&[3], "c"), (&[7], "d")] {
        sign(&book, address_ids, name);
        book.submit(&signed(name), accepted).await.unwrap();
    }
    let reversed = book_over(&store);
    reversed.load(&[7, 3]).await.unwrap();
    assert_eq!(names(&reversed), ["a", "b", "d", "c"]);
    let restarted = book_over(&store);
    restarted.load(&[3, 7]).await.unwrap();
    assert_eq!(names(&restarted), ["a", "b", "c", "d"]);

    restarted.retain(&[3]);
    assert!(restarted.settle(&signed("b").txid).await.unwrap());
    assert!(!restarted.settle(&signed("b").txid).await.unwrap(), "it is already gone");
    assert_eq!((names(&restarted), stored(&store, 3).await), (vec!["c".into()], "c".into()));
}

#[tokio::test]
async fn an_unreadable_send_blocks_every_other_and_is_left_as_it_was() {
    let store = Arc::new(MemoryCursorStore::new());
    let book = book_over(&store);
    let scope = CursorScope::Address(7);
    store.reserve(scope, Payment::SLOT, CursorBytes::copied(&[0xff])).await.unwrap();
    sign(&book, &[7], "held");
    let never = async |_payment| unreachable!("every send is blocked");
    for _ in 0..2 {
        book.load(&[7]).await.unwrap_err();
        book.ensure_readable().unwrap_err();
        book.settle(&signed("held").txid).await.unwrap_err();
    }
    let held = book.submit(&signed("held"), never).await.unwrap_err();
    assert!(matches!(held, ChainError::Internal { .. }), "it never left: {held:?}");
    assert_eq!(store.reserve_count(), 1, "nothing wrote over it");
}

#[tokio::test]
async fn an_address_that_takes_one_payment_at_a_time_replaces_only_an_unsent_one() {
    let book = book_over(&Arc::new(MemoryCursorStore::new()));
    let [first, second, other] = ["first", "second", "other"].map(|name| Payment(name.to_owned()));
    assert!(book.hold_alone(7, first.clone()));
    assert!(book.hold_alone(7, second.clone()));
    assert!(book.hold_alone(9, other));
    assert_eq!(names(&book), ["second", "other"]);
    let gone = book.attach_signed(&first, &signed("first")).unwrap_err();
    assert!(matches!(gone, ChainError::Expired), "{gone:?}");
    book.attach_signed(&second, &signed("second")).unwrap();
    book.submit(&signed("second"), accepted).await.unwrap();
    assert!(!book.hold_alone(7, first));
    book.attach_signed(&second, &signed("second")).expect_err("a sent one is not signed again");
    book.release_unsent(|_| true);
    assert_eq!(names(&book), ["second"]);
}
