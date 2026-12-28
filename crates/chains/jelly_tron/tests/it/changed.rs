use jelly_core::{
    ChainAdapter as _, TxRequest,
    test_util::{FakeEventSink, JsonChange, assert_reads_any, json_change},
};
use jelly_tron::{
    Route,
    test_util::{OWNER, OWNER_KEY, RECIPIENT, TRX_OWNER},
};
use proptest::prelude::*;
use tokio::runtime::Builder;

use crate::common::{
    Answer, Harness, TRX, USDT_ASSET, account, fixture, funded, head_json, history_page,
    key_material, last_page, pass, quiet_history, ready, request, sender, set_clock_after,
    transfer_row, watched,
};
use crate::pending::PAST_EXPIRY_SECS;
use jelly_tron::test_util::{TRX_OWNER_HEX, TRX_RECIPIENT_HEX};

/// Reads recorded histories, balances, and prices, and follows a payment of its own.
async fn session(is_sent_first: bool, change: JsonChange) {
    let fake = funded(100_000_000)
        .on_matching(Route::Account, TRX_OWNER, account(TRX_OWNER, 100_000_000))
        .always(Route::BroadcastHex, Answer::body(r#"{"result":true}"#))
        .always(Route::NativeHistory, last_page(fixture!("native_page1")))
        .always(Route::TokenHistory, last_page(fixture!("token_page1")))
        .always(Route::InternalHistory, Answer::body(fixture!("internal_page1")))
        .always(Route::TransactionById, Answer::body(fixture!("tx_trx")))
        .always(Route::TransactionInfoById, Answer::body(fixture!("tx_trx_info")));
    let harness = Harness::new(&fake);
    let addresses = [watched(1, OWNER), watched(4, TRX_OWNER)];
    harness.adapter.set_watch_set(&addresses).await.expect("the addresses are admitted");
    if !is_sent_first {
        fake.change_answer(change.clone());
    }
    let send = async |request: TxRequest| {
        let _ = harness.adapter.quote_fee(&request).await;
        let Ok(unsigned) = harness.adapter.build_tx(&request).await else { return };
        let Ok(signed) = harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]) else {
            return;
        };
        let _ = harness.adapter.broadcast(&signed).await;
    };
    send(request(TRX, RECIPIENT, 1_000_000)).await;
    if is_sent_first {
        fake.change_answer(change);
    }
    for _ in 0..2 {
        let _ = harness.adapter.sync(harness.deadline(), &FakeEventSink::new()).await;
        send(request(USDT_ASSET, RECIPIENT, 1)).await;
    }
}

#[test]
fn no_changed_answer_panics_a_session() {
    assert_reads_any(512, (any::<bool>(), json_change(24)), |(is_sent_first, change)| {
        let runtime = Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(session(is_sent_first, change));
    });
}

#[tokio::test]
async fn bug_a_history_row_dated_past_every_clock_does_not_panic_the_pass() {
    let row = transfer_row("ab", i64::MAX, TRX_OWNER_HEX, TRX_RECIPIENT_HEX, 5);
    let fake = quiet_history(&funded(100_000_000));
    fake.always(Route::NativeHistory, history_page(&[&row], None));
    let harness = ready(&fake).await;
    for _ in 0..2 {
        let sink = FakeEventSink::new();
        assert!(pass(&harness, &sink).await.is_history_complete);
    }
}

#[tokio::test]
async fn a_head_near_the_highest_number_panics_no_pass_with_a_payment_out() {
    for number in [u64::MAX, u64::MAX - 1, u64::MAX - 201, i64::MAX.unsigned_abs()] {
        let fake = sender()
            .always(Route::TransactionInfoById, Answer::body("{}"))
            .always(Route::TransactionById, Answer::body("{}"));
        let harness = ready(&fake).await;
        let unsigned =
            harness.adapter.build_tx(&request(TRX, RECIPIENT, 1_000_000)).await.expect("a build");
        let signed =
            harness.adapter.sign_tx(&unsigned, &[key_material(OWNER_KEY)]).expect("a signature");
        harness.adapter.broadcast(&signed).await.expect("the node takes it");
        for secs in [0, PAST_EXPIRY_SECS] {
            set_clock_after(&harness.clock, secs);
            let head = head_json(secs).replace(
                &format!("\"number\":{}", 85_304_913 + secs / 3),
                &format!("\"number\":{number}"),
            );
            assert!(head.contains(&number.to_string()), "{head}");
            fake.always(Route::NowBlock, Answer::body(&head));
            let _ = harness.adapter.sync(harness.deadline(), &FakeEventSink::new()).await;
        }
    }
}
