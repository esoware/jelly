use jelly_core::{
    AssetId, ChainAdapter as _, FeeSelection, TokenId, TxOutcome,
    test_util::{StoredCase, detected, record_stored, stored_cases},
};
use jelly_evm::{Method, test_util::FakeHistory};

use crate::common::{
    ARBITRUM, Answer, ETH, ETHEREUM, GWEI, Harness, PEER, SIGNER, Setup, detail, fixture, payment,
    pinned, quantity, receipt_for, request, sheet, sheets_on, usdt, watched, word,
};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");
const NONCE: u64 = 12;

/// Has read its newest blocks, and none below them.
async fn synced(setup: Setup) -> Harness {
    let network = setup.params;
    let harness = Harness::signer(setup, NONCE).await;
    harness.node.quiet(&sheets_on(network, 1, 5 * ETH));
    harness.sync().await.expect("the pass completes");
    harness.node.always(Method::EstimateGas, Answer::ok(&quantity(21_000)));
    harness
}

async fn replaced(should_cancel: bool) -> Harness {
    let harness = synced(Setup::default().one_window()).await;
    let signed = harness.send(&payment(PEER, NONCE)).await;
    let fee = FeeSelection::NORMAL;
    let replacement = if should_cancel {
        harness
            .adapter
            .tx_cancel()
            .expect("Ethereum can cancel")
            .build_cancel(&signed.txid, &fee)
            .await
    } else {
        harness
            .adapter
            .fee_bump()
            .expect("Ethereum can replace")
            .build_bump(&signed.txid, &fee)
            .await
    };
    let replacement = harness.send_built(&replacement.expect("it builds")).await;
    if should_cancel {
        mine(&harness, replacement.txid.value(), 1);
        harness.sync().await.expect("the pass completes");
    }
    harness
}

/// The last of the sends of one nonce lands, after the others are asked for.
fn mine(harness: &Harness, txid: &str, others: usize) {
    harness.node.quiet(&sheet(4 * ETH));
    harness.node.always(Method::GetTransactionReceipt, Answer::Unreachable);
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(u128::from(NONCE) + 1)));
    for _ in 0..others {
        harness.node.on(Method::GetTransactionReceipt, Answer::ok("null"));
    }
    let receipt = Answer::ok(&receipt_for(txid, 18_000_001));
    harness.node.on(Method::GetTransactionReceipt, receipt);
}

fn indexed() -> Setup {
    let history = FakeHistory::new();
    let empty = fixture("etherscan.json", "empty");
    history.serve(&empty, &empty);
    Setup::with_history(history)
}

#[tokio::test]
#[ignore = "records what this version stores, once its number is raised"]
async fn regenerate_stored() {
    let sent = synced(Setup::default().one_window()).await;
    sent.send(&payment(PEER, NONCE)).await;
    let token = synced(Setup::default().one_window()).await;
    token.node.always(Method::Call, Answer::ok(&word(5_000_000)));
    token.send(&pinned(PEER, usdt(), 1_000_000, 40 * GWEI, 2 * GWEI, 65_000)).await;
    let (sped_up, canceled) = (replaced(false).await, replaced(true).await);
    let indexed = synced(indexed()).await;
    let arbitrum = synced(Setup::on(ARBITRUM).one_window()).await;
    let cases = [
        ("payment", &*sent.cursors),
        ("token", &token.cursors),
        ("sped_up", &sped_up.cursors),
        ("canceled", &canceled.cursors),
        ("indexed", &indexed.cursors),
        ("arbitrum", &arbitrum.cursors),
    ];
    record_stored(STORED, env!("CARGO_PKG_VERSION"), &cases);
}

async fn reopened(case: &StoredCase, setup: Setup) -> Harness {
    let network = setup.params;
    let harness = Harness::new(setup);
    case.restore(&*harness.cursors).await;
    harness.watch(&[watched(7, network.chain, SIGNER)]).await.expect("the address is watched");
    harness.node.quiet(&sheets_on(network, 1, 5 * ETH));
    harness.node.always(Method::GetTransactionCount, Answer::ok(&quantity(u128::from(NONCE))));
    harness.node.always(Method::GetTransactionReceipt, Answer::ok("null"));
    harness.node.always(Method::SendRawTransaction, Answer::Unreachable);
    harness.node.always(Method::GetBalance, Answer::ok(&quantity(5 * ETH)));
    harness
}

#[tokio::test]
async fn every_send_a_release_stored_is_followed_to_its_end() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        let count = match case.name.as_str() {
            "payment" | "token" => 1,
            "sped_up" => 2,
            _ => continue,
        };
        let harness = reopened(&case, Setup::default().one_window()).await;
        assert_eq!(harness.adapter.in_flight(), count, "{case:?}");
        harness.sync().await.unwrap();
        assert!(harness.node.calls_to(Method::GetLogs).is_empty(), "the logs are read: {case:?}");
        let sent = detected(&harness.drain());
        assert_eq!(sent.len(), count, "{case:?}: {sent:?}");
        assert!(sent.iter().all(|record| record.outcome == TxOutcome::Unknown), "{sent:?}");
        let next = harness.adapter.build_tx(&request(PEER, ETHEREUM.native(), 1)).await.unwrap();
        assert_eq!(detail(&next.preview.details, "Nonce"), "13", "{case:?}");
        harness.adapter.pending_tracker().unwrap().discard(&next).await.unwrap();

        let last = sent.last().unwrap();
        mine(&harness, last.txid.value(), count - 1);
        harness.sync().await.unwrap();
        let ended = harness.records();
        for record in &sent {
            let ended = ended.iter().find(|end| end.txid == record.txid).expect("its end");
            assert_ne!(ended.outcome, TxOutcome::Unknown, "{case:?}");
        }
        assert_eq!(harness.adapter.in_flight(), 0, "{case:?}");
    }
}

#[tokio::test]
async fn every_history_a_release_stored_is_read_only_where_it_left_off() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        let setup = match case.name.as_str() {
            "indexed" => indexed(),
            "arbitrum" => Setup::on(ARBITRUM).one_window(),
            "canceled" => Setup::default().one_window(),
            _ => continue,
        };
        let harness = reopened(&case, setup).await;
        if case.name == "canceled" {
            harness.node.quiet(&sheet(4 * ETH));
            let used = Answer::ok(&quantity(u128::from(NONCE) + 1));
            harness.node.always(Method::GetTransactionCount, used);
        }
        harness.sync().await.unwrap();
        assert_eq!(harness.records(), [], "{case:?}");
        if let Some(service) = &harness.history {
            // The history 0.4.0 read began at the oldest listed token.
            let is_whole = case.release == "0.4.0";
            assert_eq!(service.reads()[0].1 == 0, is_whole, "{case:?}");
            continue;
        }
        // Both listed no WBTC on Arbitrum.
        let is_missing_token =
            case.name == "arbitrum" && ["0.4.0", "0.5.0"].contains(&case.release.as_str());
        let has_read_logs = !harness.node.calls_to(Method::GetLogs).is_empty();
        assert_eq!(has_read_logs, is_missing_token, "{case:?}");
    }
}

/// Version 0.5.0 sent WBTC on Arbitrum as a token its user added, which this version lists.
#[tokio::test]
async fn bug_a_payment_of_an_added_token_ends_under_the_listed_one() {
    let cases = stored_cases(STORED, env!("CARGO_PKG_VERSION"));
    let case = cases.iter().find(|case| case.name == "added_wbtc").expect("it is recorded");
    let harness = reopened(case, Setup::on(ARBITRUM).one_window()).await;
    harness.sync().await.unwrap();
    let [sent] = detected(&harness.drain()).try_into().expect("the payment");
    assert_eq!(sent.asset, AssetId::Token(TokenId::WbtcArbitrum.into()));
}
