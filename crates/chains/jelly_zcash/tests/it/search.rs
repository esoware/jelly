use jelly_core::test_util::search_for;

use super::common::{CHAIN, Node, OWNER, RECIPIENT};

#[tokio::test]
async fn an_address_with_any_history_is_found() {
    let node = Node::new();
    let adapter = node.adapter().await;
    let unused = "t1M72Sfpbz1BPpXFHz9m3CdqATR44Jvaydd";
    {
        let mut state = node.state.lock();
        state.balance = String::from("0");
        state.address_history.insert(unused.to_owned(), Vec::new());
        state.address_history.insert(RECIPIENT.to_owned(), vec!["ab".repeat(32)]);
    }
    let asked = [OWNER, unused, RECIPIENT];
    let (found, outcome) = search_for(&adapter, CHAIN, &asked).await;
    outcome.unwrap();
    assert_eq!(found, [OWNER, RECIPIENT], "one that is empty now was used too");
}
