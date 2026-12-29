use jelly_core::{ChainAdapter as _, ChainId, TxWarningKind, test_util::stored_cases};
use jelly_electrum::Method;

use crate::common::{Harness, Setup, TABLES, Wallet, kind_of};

const STORED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/stored");
const SAT_PER_COIN: u64 = 100_000_000;

/// Each release was paid once, and sent a payment that no server lists.
#[tokio::test]
async fn what_every_release_stored_is_read_and_followed_to_its_end() {
    let cases = stored_cases(STORED);
    assert_eq!(cases.len(), 8);
    for case in cases {
        let params = TABLES.into_iter().find(|params| params.chain.as_str() == case.name).unwrap();
        let harness = Harness::new(Setup::on(&params));
        case.restore(&*harness.cursors).await;
        let wallet = Wallet::new(&params, kind_of(&params), &[SAT_PER_COIN]);
        harness.watch(&[wallet.address()]).await.unwrap();
        wallet.ledger().serve(&harness);
        assert!(harness.sync().await.unwrap().is_history_complete, "{case:?}");
        assert_eq!(harness.calls(Method::GetTransaction), 0, "it is read again: {case:?}");
        // Both left the payment to the servers.
        assert_eq!(harness.records(), [], "{case:?}");
        let rate = if params.chain == ChainId::Dogecoin { "1000" } else { "5" };
        let payment = harness.request(wallet.theirs.address(), 30_000_000, rate);
        let next = harness.adapter.build_tx(&payment).await.unwrap();
        let mut warnings = next.preview.warnings.iter();
        assert!(warnings.all(|warning| warning.kind != TxWarningKind::Replacement), "{case:?}");
    }
}
