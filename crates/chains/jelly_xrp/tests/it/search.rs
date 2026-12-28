use jelly_core::{ChainId, test_util::search_for};

use super::common::{Node, OWNER, RECIPIENT};

#[tokio::test]
async fn an_account_on_the_ledger_is_found() {
    let node = Node::new();
    let adapter = node.adapter().await;
    node.state.lock().recipient.is_funded = false;
    let asked = [OWNER, RECIPIENT];
    let (found, outcome) = search_for(&adapter, ChainId::Xrp, &asked).await;
    outcome.unwrap();
    assert_eq!(found, [OWNER]);

    node.state.lock().has_timeouts = true;
    let (found, outcome) = search_for(&adapter, ChainId::Xrp, &asked).await;
    outcome.unwrap_err();
    assert!(found.is_empty());
}
