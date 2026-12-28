use jelly_core::{
    AssetId, ChainId, CursorBytes, CursorScope, CursorStore as _, ScanStream, TxDetection,
    TxDirection,
};
use jelly_evm::Method;

use crate::common::{
    Answer, ETH, Harness, OWNER, PEER, POLYGON, Setup, TIP, TIP_HEX, aggregate, quantity,
    sheets_on, watched,
};

const BOR_NATIVE_TOKEN: &str = "0x0000000000000000000000000000000000001010";

const LOG_TRANSFER: &str = "0xe6497e3ee548a3372136af2fcb0696db31fc6cf20260707645068bd3fe97f3c4";

const TXID: &str = "0x5fd95c954f348b49476646930ef10ef2c8ea122fab68ccac55c3b191e9b46409";

const POL: AssetId = AssetId::Native(ChainId::Polygon);

fn word(address: &str) -> String {
    format!("0x{:0>64}", address.trim_start_matches("0x").to_lowercase())
}

fn native_log(from: &str, to: &str, value: u128, block: u64) -> String {
    format!(
        r#"[{{"address":"{BOR_NATIVE_TOKEN}","topics":["{LOG_TRANSFER}","{}","{}","{}"],
            "data":"0x{value:064x}{zeros}","blockNumber":"{block:#x}",
            "transactionHash":"{TXID}","logIndex":"0x29","removed":false}}]"#,
        word(BOR_NATIVE_TOKEN),
        word(from),
        word(to),
        zeros = "0".repeat(4 * 64),
    )
}

async fn quiet_wallet() -> Harness {
    let harness = Harness::new(Setup::on(POLYGON).one_window());
    harness.watch(&[watched(7, ChainId::Polygon, OWNER)]).await.expect("the owner is watched");
    harness.node.always(Method::BlockNumber, Answer::ok(TIP_HEX));
    harness.node.always(Method::GetLogs, Answer::ok("[]"));
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheets_on(POLYGON, 1, 5 * ETH))));
    harness.sync().await.expect("the quiet pass syncs");
    harness.drain();
    harness.node.forget_calls();
    harness
}

/// Filters go out as tokens sent, tokens received, coin sent and coin received.
fn answer_payment(harness: &Harness, block: u64) {
    for _ in 0..3 {
        harness.node.on(Method::GetLogs, Answer::ok("[]"));
    }
    harness.node.on(Method::GetLogs, Answer::ok(&native_log(PEER, OWNER, 2 * ETH, block)));
}

#[tokio::test]
async fn a_native_payment_the_walk_finds_is_a_full_record_and_never_a_delta() {
    let harness = quiet_wallet().await;
    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 10))));
    answer_payment(&harness, TIP + 5);
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheets_on(POLYGON, 1, 7 * ETH))));
    harness.sync().await.unwrap();

    let records = harness.records();
    assert_eq!(records.len(), 1, "one transfer, and no delta beside it: {records:?}");
    let record = &records[0];
    assert_eq!(record.asset, POL);
    assert_eq!(record.detection, TxDetection::Full);
    assert_eq!(record.direction, TxDirection::Incoming);
    assert_eq!(record.amount.base_units(), 2 * ETH);
    assert_eq!(record.counterparty.as_deref(), Some(PEER));
    assert_eq!(record.txid.value(), TXID);
    assert_eq!(record.height.value(), Some(TIP + 5));

    let filters = harness.node.calls_to(Method::GetLogs);
    assert_eq!(filters.len(), 4, "both sides of the tokens and of the coin");
    for filter in filters.iter().skip(2) {
        assert!(filter.params.contains(BOR_NATIVE_TOKEN), "{}", filter.params);
        assert!(filter.params.contains(LOG_TRANSFER), "{}", filter.params);
    }
}

/// Version 0.5.0 counted coin sent through the `0x1010` contract twice.
#[tokio::test]
async fn native_history_an_older_version_read_from_logs_is_read_again_once() {
    let harness = quiet_wallet().await;
    let mut cursor = harness.stored_cursor().await;
    let read_to = cursor["forwardTo"].clone();
    assert_eq!(read_to, TIP);
    cursor.as_object_mut().expect("a cursor").remove("countsCoinOnce").expect("the mark");

    for (is_indexed, is_read_again) in [(false, true), (true, false)] {
        let harness = Harness::new(Setup::on(POLYGON).one_window());
        cursor["indexed"] = is_indexed.into();
        let stored = CursorBytes::new(cursor.to_string().into_bytes());
        let scope = CursorScope::Address(7);
        harness.cursors.advance(scope, ScanStream::EvmLogScan, stored).await.unwrap();
        harness.watch_owner().await.unwrap();
        harness.node.quiet(&sheets_on(POLYGON, 1, 5 * ETH));
        for asked in [4, 0] {
            harness.node.forget_calls();
            harness.sync().await.unwrap();
            let asked = if is_read_again { asked } else { 0 };
            assert_eq!(
                harness.node.calls_to(Method::GetLogs).len(),
                asked,
                "indexed before: {is_indexed}"
            );
        }
        assert_eq!(harness.stored_cursor().await["countsCoinOnce"], true);
    }
}

#[tokio::test]
async fn a_change_the_walk_has_not_reached_yet_waits_for_the_walk_instead_of_becoming_a_delta() {
    let harness = quiet_wallet().await;
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheets_on(POLYGON, 1, 7 * ETH))));
    harness.sync().await.unwrap();
    assert!(harness.records().is_empty(), "the tip has not moved, so nothing explains it yet");

    harness.node.always(Method::BlockNumber, Answer::ok(&quantity(u128::from(TIP + 3))));
    answer_payment(&harness, TIP + 1);
    harness.node.on(Method::Call, Answer::ok(&aggregate(&sheets_on(POLYGON, 1, 7 * ETH))));
    harness.sync().await.unwrap();

    let records = harness.records();
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record.detection, TxDetection::Full);
    assert_eq!(record.amount.base_units(), 2 * ETH);
}
