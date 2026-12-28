use jelly_core::{
    ChainAdapter as _, ChainId, TxRequest, TxWarning, TxWarningKind,
    test_util::{record_stored, stored_cases},
};
use jelly_electrum::Method;
use jelly_utxo::UtxoParams;

use crate::common::{
    BITCOIN, BITCOIN_CASH, DOGECOIN, Harness, LITECOIN, Setup, TABLES, Wallet, kind_of, quoted,
};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");
const SAT_PER_COIN: u64 = 100_000_000;

fn wallet(params: &UtxoParams) -> Wallet {
    Wallet::new(params, kind_of(params), &[SAT_PER_COIN])
}

fn payment(harness: &Harness, wallet: &Wallet) -> TxRequest {
    let rate = if harness.params.chain == ChainId::Dogecoin { "1000" } else { "5" };
    harness.request(wallet.theirs.address(), 30_000_000, rate)
}

/// Paid once, and with a payment on its way that no server lists yet.
async fn sent(params: &UtxoParams) -> Harness {
    let harness = Harness::new(Setup::on(params));
    let wallet = wallet(params);
    harness.watch(&[wallet.address()]).await.expect("the address is watched");
    wallet.ledger().serve(&harness);
    harness.sync().await.expect("the pass completes");
    let unsigned = harness.adapter.build_tx(&payment(&harness, &wallet)).await.expect("it builds");
    let signed = harness.adapter.sign_tx(&unsigned, &[wallet.ours.material()]).expect("it signs");
    harness.serve(Method::Broadcast, &quoted(signed.txid.value()));
    harness.adapter.broadcast(&signed).await.expect("it goes out");
    // The next pass still reads the list from before it.
    harness.sync().await.expect("the pass completes");
    harness
}

#[tokio::test]
#[ignore = "records what this version stores, once its number is raised"]
async fn regenerate_stored() {
    let bitcoin = sent(&BITCOIN).await;
    let litecoin = sent(&LITECOIN).await;
    let bitcoin_cash = sent(&BITCOIN_CASH).await;
    let dogecoin = sent(&DOGECOIN).await;
    let cases = [
        ("bitcoin", &*bitcoin.cursors),
        ("litecoin", &litecoin.cursors),
        ("bitcoin_cash", &bitcoin_cash.cursors),
        ("dogecoin", &dogecoin.cursors),
    ];
    record_stored(STORED, env!("CARGO_PKG_VERSION"), &cases);
}

#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    for case in stored_cases(STORED, env!("CARGO_PKG_VERSION")) {
        let params = TABLES.into_iter().find(|params| params.chain.as_str() == case.name).unwrap();
        let harness = Harness::new(Setup::on(&params));
        case.restore(&*harness.cursors).await;
        let wallet = wallet(&params);
        harness.watch(&[wallet.address()]).await.unwrap();
        wallet.ledger().serve(&harness);
        assert!(harness.sync().await.unwrap().is_history_complete, "{case:?}");
        assert_eq!(harness.calls(Method::GetTransaction), 0, "it is read again: {case:?}");
        // Both left the payment to the servers.
        let is_sent_stored = !["0.4.0", "0.5.0"].contains(&case.release.as_str());
        let sent = harness.events.detected();
        assert_eq!(sent.len(), usize::from(is_sent_stored), "{case:?}: {sent:?}");
        let next = harness.adapter.build_tx(&payment(&harness, &wallet)).await.unwrap();
        let replaces = |warning: &TxWarning| warning.kind == TxWarningKind::Replacement;
        let is_replacing = next.preview.warnings.iter().any(replaces);
        assert_eq!(is_replacing, is_sent_stored, "{case:?}");
    }
}
