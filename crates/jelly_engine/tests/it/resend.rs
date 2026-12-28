use std::sync::atomic::Ordering;
use std::time::Duration;

use jelly_core::{
    Amount, AssetId, ChainError, ChainId, CoreError, RejectionKind, RetryPolicy, TxDirection, TxId,
    TxOutcome, TxRecord, UnseenTx, WalletEvent, test_util::TxRequestBuilder,
};
use jelly_engine::{TxEntry, TxQuery, test_util};
use tokio::join;
use tokio::time::timeout;

use crate::common::{Harness, PASSWORD, add_synced_address, harness, secret};

const RECIPIENT: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
const EVM_RECIPIENT: &str = "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed";

/// A payment that no server answered for.
async fn unresolved(chain: ChainId, to: &str) -> (Harness, TxId) {
    let harness = harness().await;
    harness.builder.install(&[chain]);
    harness.seed_wallet("sender").await;
    test_util::wait_for_pass(&harness.engine, chain, 0).await;
    let from = add_synced_address(&harness, chain).await.id;
    harness.builder.state(chain).leave_unresolved();
    let amount = Amount::from_base_units(10_000);
    let request = TxRequestBuilder::new(from, to, AssetId::Native(chain), amount).build();
    let prepared = harness.engine.prepare_tx(request).await.expect("the payment builds");
    let sent = harness.engine.submit_tx(prepared.id, secret(PASSWORD)).await;
    let Err(CoreError::Unresolved { txid, .. }) = sent else { panic!("{sent:?}") };
    (harness, txid)
}

async fn entry(harness: &Harness, txid: &TxId) -> TxEntry {
    let query = TxQuery { txid: Some(txid.value().to_owned()), ..TxQuery::default() };
    let rows = harness.engine.list_txs(query).await.expect("the wallet is open").rows;
    let [entry] = rows.as_slice() else { panic!("{rows:?}") };
    entry.clone()
}

#[tokio::test]
async fn only_a_payment_no_server_shows_is_listed_as_unseen() {
    let (harness, txid) = unresolved(ChainId::Bitcoin, RECIPIENT).await;
    let shown = entry(&harness, &txid).await;
    assert_eq!((shown.is_unseen, shown.can_resend), (false, false));
    let state = harness.builder.state(ChainId::Bitcoin);
    for can_resend in [true, false] {
        *state.unseen.lock() = vec![UnseenTx { txid: txid.clone(), can_resend }];
        let shown = entry(&harness, &txid).await;
        assert_eq!((shown.is_unseen, shown.can_resend), (true, can_resend));
    }

    let from = shown.sender_ids[0];
    let asset = AssetId::Native(ChainId::Bitcoin);
    let amount = Amount::from_base_units(10_000);
    let mined = TxRecord::builder(asset, from, txid.clone(), TxDirection::Outgoing, amount)
        .confirmed_at(100, None, 100)
        .build();
    test_util::event_sink(&harness.engine).emit(WalletEvent::TxDetected(mined)).await;
    test_util::settled(&harness.engine).await;
    let shown = entry(&harness, &txid).await;
    assert_eq!((shown.is_unseen, shown.can_resend), (false, false), "it is in a block");
}

#[tokio::test]
async fn a_payment_is_sent_again_only_when_asked() {
    let (harness, txid) = unresolved(ChainId::Bitcoin, RECIPIENT).await;
    let state = harness.builder.state(ChainId::Bitcoin);
    let passes = test_util::sync_passes(&harness.engine, ChainId::Bitcoin);
    test_util::wait_for_pass(&harness.engine, ChainId::Bitcoin, passes).await;
    assert!(state.resent.lock().is_empty(), "a pass never does");

    let passes = test_util::sync_passes(&harness.engine, ChainId::Bitcoin);
    harness.engine.resend_tx(&txid).await.unwrap();
    assert_eq!(*state.resent.lock(), [txid]);
    test_util::wait_for_pass(&harness.engine, ChainId::Bitcoin, passes).await;
}

#[tokio::test]
async fn a_refused_resend_names_the_reason_and_leaves_the_payment_pending() {
    let (harness, txid) = unresolved(ChainId::Bitcoin, RECIPIENT).await;
    let state = harness.builder.state(ChainId::Bitcoin);
    state.refuse(RejectionKind::BelowRelayFee, RetryPolicy::DidNotLand);
    let refused = harness.engine.resend_tx(&txid).await;
    let Err(CoreError::Chain(ChainError::Rejected(rejection))) = refused else {
        panic!("{refused:?}")
    };
    assert_eq!(rejection.kind, RejectionKind::BelowRelayFee);
    assert_eq!(entry(&harness, &txid).await.outcome, TxOutcome::Unknown);
    assert_eq!(state.discards(), 0, "it may have gone out the first time");
}

#[tokio::test]
async fn only_a_payment_of_the_wallet_on_a_chain_that_leaves_it_to_the_user_is_sent_again() {
    let (harness, _) = unresolved(ChainId::Bitcoin, RECIPIENT).await;
    let foreign = TxId::new(ChainId::Bitcoin, "ab".repeat(32));
    let refused = harness.engine.resend_tx(&foreign).await;
    assert!(matches!(refused, Err(CoreError::NotFound { .. })), "{refused:?}");
    assert!(harness.builder.state(ChainId::Bitcoin).resent.lock().is_empty());

    let (harness, txid) = unresolved(ChainId::Ethereum, EVM_RECIPIENT).await;
    let refused = harness.engine.resend_tx(&txid).await;
    assert!(matches!(refused, Err(CoreError::Unsupported(_))), "{refused:?}");
}

#[tokio::test]
async fn a_lock_never_waits_for_a_resend() {
    let (harness, txid) = unresolved(ChainId::Bitcoin, RECIPIENT).await;
    let state = harness.builder.state(ChainId::Bitcoin);
    state.should_hang_reads.store(true, Ordering::SeqCst);
    let locking = async {
        state.read_started.notified().await;
        harness.engine.lock_wallet().await;
    };
    let both = async { join!(harness.engine.resend_tx(&txid), locking) };
    let (resent, ()) = timeout(Duration::from_secs(20), both).await.expect("the lock goes first");
    assert!(matches!(resent, Err(CoreError::Locked)), "{resent:?}");
}
