use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    ChainAdapter as _, ChainId, Clock,
    test_util::{FakeClock, MemoryCursorStore},
};
use jelly_evm::{EvmAdapter, Method};
use jelly_net::test_util::{FakeWs, WsAnswer};
use tokio::time::timeout;

use crate::common::{BSC, ETH, ETHEREUM, FakeNode, GWEI, Harness, PEER, Setup, pinned};

fn subscribing_fake() -> FakeWs {
    let fake = FakeWs::new();
    fake.always(Method::ChainId.as_str(), WsAnswer::Result(r#""0x1""#.to_owned()));
    fake.always("eth_subscribe", WsAnswer::Result(r#""0xsub""#.to_owned()));
    fake
}

fn adapter(fake: &FakeWs) -> EvmAdapter {
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
    EvmAdapter::builder(
        ETHEREUM,
        FakeNode::new(),
        Arc::new(MemoryCursorStore::new()),
        Arc::clone(&clock),
    )
    .pushes(fake.pool(ChainId::Ethereum, Arc::clone(&clock), Arc::new(*ETHEREUM)))
    .build()
}

#[tokio::test(start_paused = true)]
async fn a_new_head_push_resolves_the_activity_listener() {
    let fake = subscribing_fake();
    let adapter = Arc::new(adapter(&fake));

    // The first listen resolves at once, so sync covers the gap before the subscription.
    timeout(Duration::from_secs(30), adapter.wait_activity()).await.unwrap();
    assert!(
        fake.has_been_called(Method::ChainId.as_str()),
        "the identity check ran over the socket"
    );
    let registered = fake.calls_to("eth_subscribe");
    assert_eq!(registered.len(), 1);
    assert!(registered[0].params.contains("newHeads"), "the new-heads subscription was registered");
    timeout(Duration::from_secs(5), adapter.wait_activity())
        .await
        .expect_err("nothing happened since");

    let waiter = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        async move { adapter.wait_activity().await }
    });
    fake.push_notification("eth_subscription", r#"{"subscription":"0xsub","result":{}}"#);
    timeout(Duration::from_secs(30), waiter).await.expect("the push wakes the listener").unwrap();
    assert_eq!(fake.calls_to("eth_subscribe").len(), 1, "no re-registration was needed");
}

#[tokio::test(start_paused = true)]
async fn a_dead_websocket_is_redialed_and_reregistered() {
    let fake = subscribing_fake();
    let adapter = adapter(&fake);
    timeout(Duration::from_secs(30), adapter.wait_activity()).await.unwrap();
    assert_eq!(fake.sockets_opened(), 1);

    fake.hang_up_sockets();
    timeout(Duration::from_secs(60), adapter.wait_activity()).await.unwrap();
    assert_eq!(fake.sockets_opened(), 2, "a fresh socket was dialed");
    assert_eq!(fake.calls_to("eth_subscribe").len(), 2, "the subscription was registered again");
}

#[tokio::test(start_paused = true)]
async fn bug_a_fresh_send_is_looked_for_early_where_blocks_are_fast() {
    for (network, is_early) in [(BSC, true), (ETHEREUM, false)] {
        let harness = Harness::signer(Setup::on(network), 12).await;
        let wakes =
            async || timeout(Duration::from_secs(3), harness.adapter.wait_activity()).await.is_ok();
        assert!(!wakes().await, "nothing is on its way");
        harness.send(&pinned(PEER, network.native(), ETH, 5 * GWEI, GWEI, 21_000)).await;
        assert_eq!(wakes().await, is_early, "{:?}", network.chain);
        harness.clock.advance(Duration::from_secs(12));
        assert!(!wakes().await, "the polls look for one that takes longer");
    }
}
