use jelly_core::{ChainAdapter as _, ChainId};
use jelly_ton::SPEC;

use super::common::Node;

#[tokio::test]
async fn the_chain_spec_declares_exactly_the_capabilities_this_adapter_implements() {
    let node = Node::new();
    let adapter = node.adapter().await;

    assert_eq!(adapter.chain(), ChainId::Ton);
    assert_eq!(SPEC.chain, ChainId::Ton);
    assert_eq!(
        adapter.fee_bump().is_some(),
        SPEC.can_bump_fee,
        "the interface offers a fee bump exactly when this adapter can plan one"
    );
    assert_eq!(
        adapter.subaddresses().is_some(),
        SPEC.has_subaddresses,
        "the interface asks for a subaddress exactly when this adapter derives one"
    );
    assert_eq!(
        adapter.token_reader().is_some(),
        SPEC.has_tokens,
        "the interface offers to add a token exactly when this adapter can read one"
    );
    assert!(adapter.pending_tracker().is_some());
    assert!(
        adapter.script_probe().is_some(),
        "a TON key enters the wallet with its other wallet versions checked"
    );
}
