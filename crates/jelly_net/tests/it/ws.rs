use std::slice::from_ref;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{ChainId, test_util::FakeClock};
use jelly_net::{
    Endpoint, Identity, IdentityCheck, NetError, RetryAfter, WsClient, WsSubscription,
    test_util::{FakeWs, WsAnswer},
};
use tokio::task::yield_now;
use tokio::time::{sleep, timeout};

use crate::common::{refused_handshake, rotate};

const NO_FLOOR: Duration = Duration::ZERO;

#[derive(Debug)]
struct AnswerCheck {
    method: &'static str,
    expected: &'static str,
}

#[async_trait]
impl IdentityCheck<WsClient> for AnswerCheck {
    async fn identify(
        &self,
        _endpoint: &Endpoint,
        connection: &WsClient,
    ) -> Result<Identity, NetError> {
        let found: String = connection.call(self.method, &[(); 0]).await?;
        if found == self.expected {
            return Ok(Identity::confirmed(found));
        }
        Ok(Identity::Mismatch { expected: self.expected.to_owned(), found })
    }
}

fn ethereum_check() -> Arc<AnswerCheck> {
    Arc::new(AnswerCheck { method: "eth_chainId", expected: "0x1" })
}

fn clock() -> Arc<FakeClock> {
    Arc::new(FakeClock::default())
}

fn heads() -> WsSubscription {
    WsSubscription::new("eth_subscribe", serde_json::json!(["newHeads"]))
}

fn logs() -> WsSubscription {
    WsSubscription::new("eth_subscribe", serde_json::json!(["logs"]))
}

fn subscribing_fake() -> FakeWs {
    let fake = FakeWs::new();
    fake.always("eth_subscribe", WsAnswer::Result(r#""0xsub""#.to_owned()));
    fake.always("eth_chainId", WsAnswer::Result(r#""0x1""#.to_owned()));
    fake
}

async fn client(fake: &FakeWs) -> WsClient {
    fake.client(clock()).await.expect("the handshake completes over the pipe")
}

#[tokio::test]
async fn a_call_round_trips_over_the_real_handshake() {
    let fake = subscribing_fake();
    let client = client(&fake).await;
    let answer: String = client.call("eth_chainId", &[(); 0]).await.expect("an answer");
    assert_eq!(answer, "0x1");
    assert_eq!(fake.sockets_opened(), 1);
}

#[tokio::test]
async fn an_rpc_error_reaches_the_caller_as_the_rpc_variant() {
    let fake = FakeWs::new();
    fake.always("eth_subscribe", WsAnswer::Error { code: -32601, message: "no subs".to_owned() });
    let client = client(&fake).await;
    let error = client.register(&[heads()]).await.expect_err("the refusal reaches the caller");
    assert!(matches!(error, NetError::Rpc { code: -32601, .. }), "{error}");
}

#[tokio::test(start_paused = true)]
async fn a_fresh_registration_wakes_once_and_a_push_wakes_the_next_wait() {
    let fake = subscribing_fake();
    let client = Arc::new(client(&fake).await);
    client.register(&[heads()]).await.expect("the registration goes out");
    assert_eq!(fake.calls_to("eth_subscribe").len(), 1);

    timeout(Duration::from_secs(5), client.wait_notice(NO_FLOOR))
        .await
        .expect("a fresh registration is itself a wake")
        .expect("the wake is an activity hint");

    let waiter = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.wait_notice(NO_FLOOR).await }
    });

    fake.push_notification("eth_subscription", r#"{"subscription":"0xsub","result":{}}"#);
    let _: String = client.call("eth_chainId", &[(); 0]).await.expect("a flushing request");

    timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the push wakes the wait")
        .expect("the waiter task runs")
        .expect("the woken wait is an activity hint");
}

#[tokio::test]
async fn a_grown_registration_set_sends_only_the_additions() {
    let fake = subscribing_fake();
    let client = client(&fake).await;
    let first = heads();
    let second =
        WsSubscription::new("eth_subscribe", serde_json::json!(["newPendingTransactions"]));

    client.register(from_ref(&first)).await.expect("one registration");
    assert_eq!(fake.calls_to("eth_subscribe").len(), 1);

    client.register(&[first, second]).await.expect("the grown set registers");
    assert_eq!(fake.calls_to("eth_subscribe").len(), 2, "the addition alone was sent");
}

#[tokio::test(start_paused = true)]
async fn a_notification_wait_does_not_block_new_registrations() {
    let fake = subscribing_fake();
    let client = client(&fake).await;
    client.register(&[heads()]).await.expect("the registration goes out");
    client.wait_notice(NO_FLOOR).await.expect("the gap cover");
    let waiting = client.wait_notice(NO_FLOOR);
    tokio::pin!(waiting);
    let subscriptions = [heads(), logs()];
    tokio::select! {
        biased;
        outcome = &mut waiting => panic!("no push was sent: {outcome:?}"),
        registered = timeout(Duration::from_secs(1), client.register(&subscriptions)) => {
            registered
                .expect("registration is not blocked by the waiter")
                .expect("the grown set registers");
        }
    }
    assert_eq!(fake.calls_to("eth_subscribe").len(), 2);
    fake.push_notification("eth_subscription", r#"{"result":1}"#);
    timeout(Duration::from_secs(1), waiting)
        .await
        .expect("the push wakes the wait")
        .expect("the woken wait is an activity hint");
}

#[tokio::test(start_paused = true)]
async fn registration_during_the_wake_floor_does_not_consume_a_canceled_fresh_wake() {
    let fake = subscribing_fake();
    let client = client(&fake).await;
    client.register(&[heads()]).await.expect("the registration goes out");
    let floor = Duration::from_secs(5);
    {
        let waiting = client.wait_notice(floor);
        tokio::pin!(waiting);
        let subscriptions = [heads(), logs()];
        tokio::select! {
            biased;
            outcome = &mut waiting => panic!("the floor has not elapsed: {outcome:?}"),
            registered = timeout(Duration::from_secs(1), client.register(&subscriptions)) => {
                registered
                    .expect("the wake floor does not lock registrations")
                    .expect("the grown set registers");
            }
        }
    }
    timeout(Duration::from_secs(1), client.wait_notice(NO_FLOOR))
        .await
        .expect("cancellation retains the fresh wake")
        .expect("the fresh wake is an activity hint");
}

#[tokio::test(start_paused = true)]
async fn a_dead_socket_fails_the_wait_and_reregistration_dials_afresh() {
    let fake = subscribing_fake();
    let client = Arc::new(client(&fake).await);
    client.register(&[heads()]).await.expect("the registration goes out");
    client.wait_notice(NO_FLOOR).await.expect("the gap cover");

    let waiter = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.wait_notice(NO_FLOOR).await }
    });

    fake.on("eth_chainId", WsAnswer::HangUp);
    let _ = client.call::<_, String>("eth_chainId", &[(); 0]).await;
    let outcome = timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the close wakes the wait")
        .expect("the waiter task runs");
    assert!(
        matches!(outcome, Err(NetError::Protocol { detail: "the websocket closed", .. })),
        "a dead socket is an error, not activity: {outcome:?}"
    );

    client.register(&[heads()]).await.expect("the re-registration");
    assert_eq!(fake.sockets_opened(), 2, "a fresh socket was dialed");
    assert_eq!(fake.calls_to("eth_subscribe").len(), 2, "the set was registered again");
}

#[tokio::test(start_paused = true)]
async fn pushes_inside_the_floor_collapse_into_one_wake() {
    let fake = subscribing_fake();
    let client = Arc::new(client(&fake).await);
    let floor = Duration::from_secs(5);
    client.register(&[heads()]).await.expect("the registration goes out");
    client.wait_notice(floor).await.expect("the gap cover");

    fake.push_notification("eth_subscription", r#"{"subscription":"0xsub","result":1}"#);
    let _: String = client.call("eth_chainId", &[(); 0]).await.expect("a flushing request");
    let waiter = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.wait_notice(floor).await }
    });

    // Paused time advances only once the waiter sleeps on the floor, so this push lands
    // inside it.
    sleep(Duration::from_secs(1)).await;
    fake.push_notification("eth_subscription", r#"{"subscription":"0xsub","result":2}"#);
    let _: String = client.call("eth_chainId", &[(); 0]).await.expect("a flushing request");

    waiter.await.expect("the waiter task runs").expect("both pushes are one wake");
    let starved = timeout(Duration::from_secs(1), client.wait_notice(floor)).await;
    assert!(starved.is_err(), "everything inside the floor was drained by the one wake");
}

#[tokio::test]
async fn the_pool_refuses_a_websocket_on_the_wrong_network() {
    let fake = FakeWs::new();
    fake.always("eth_chainId", WsAnswer::Result(r#""0x38""#.to_owned()));
    let pool = fake.pool(ChainId::Ethereum, clock(), ethereum_check());

    let error = pool
        .call("ws watch", rotate, async |client| {
            client.register(&[heads()]).await?;
            Ok(client)
        })
        .await
        .expect_err("a bsc answer is not an ethereum endpoint");
    assert!(matches!(error, NetError::AllFailed { .. }), "{error}");
}

const BAD_REQUEST: &str = "HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n";

#[tokio::test]
async fn a_websocket_url_with_a_query_on_its_root_asks_for_the_root_path() {
    let (head, _) =
        refused_handshake(|address| format!("ws://{address}/?api-key=KEY"), BAD_REQUEST)
            .await
            .expect("the handshake was read");

    let request_line = head.lines().next().expect("a request line");
    assert_eq!(
        request_line, "GET /?api-key=KEY HTTP/1.1",
        "the handshake should ask for the root path with the key in its query"
    );
}

#[tokio::test]
async fn the_websocket_handshake_presents_the_credentials_in_the_endpoint_url() {
    let (head, _) = refused_handshake(|address| format!("ws://user:secret@{address}"), BAD_REQUEST)
        .await
        .expect("the handshake was read");

    let has_credentials =
        head.lines().filter_map(|line| line.split_once(':')).any(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value.trim() == "Basic dXNlcjpzZWNyZXQ="
        });
    assert!(
        has_credentials,
        "the handshake should present the endpoint's credentials, but it asked without them: \
         {head}"
    );
}

#[tokio::test]
async fn the_pool_admits_a_websocket_that_answers_for_its_own_network() {
    let fake = subscribing_fake();
    let pool = fake.pool(ChainId::Ethereum, clock(), ethereum_check());

    let client = pool
        .call("ws watch", rotate, async |client| {
            client.register(&[heads()]).await?;
            Ok(client)
        })
        .await
        .expect("the endpoint is admitted and registered");
    client.wait_notice(NO_FLOOR).await.expect("the fresh registration is a wake");
}

#[tokio::test(start_paused = true)]
async fn bug_a_grown_registration_wakes_the_next_wait() {
    let fake = subscribing_fake();
    let client = client(&fake).await;
    client.register(&[heads()]).await.expect("the registration goes out");
    client.wait_notice(NO_FLOOR).await.expect("the gap cover");

    client.register(&[heads(), logs()]).await.expect("the addition goes out");

    timeout(Duration::from_secs(5), client.wait_notice(NO_FLOOR))
        .await
        .expect("nothing watched the addition until now, so sync has the same gap to cover")
        .expect("the wake is an activity hint");
}

#[tokio::test]
async fn bug_a_canceled_registration_keeps_what_the_server_already_took() {
    let fake = subscribing_fake();
    let client = client(&fake).await;
    let subscriptions = [heads(), logs()];
    let second_asked = async {
        while fake.calls_to("eth_subscribe").len() < 2 {
            yield_now().await;
        }
    };
    tokio::select! {
        biased;
        () = second_asked => {}
        registered = client.register(&subscriptions) => panic!("not cut off: {registered:?}"),
    }

    client.register(&subscriptions).await.expect("the rest goes out");

    let calls = fake.calls_to("eth_subscribe");
    let heads_asked = calls.iter().filter(|call| call.params == r#"["newHeads"]"#).count();
    assert_eq!(
        heads_asked, 1,
        "the server took the first subscription before the cancel, so only the rest should go \
         out: {calls:?}"
    );
}

#[tokio::test]
async fn bug_a_websocket_handshake_refused_with_429_is_a_rate_limit() {
    let (_, refused) = refused_handshake(
        |address| format!("ws://{address}"),
        "HTTP/1.1 429 Too Many Requests\r\nretry-after: 120\r\ncontent-length: 0\r\n\r\n",
    )
    .await
    .expect("the handshake was read");

    assert_eq!(
        refused.retry_after(),
        Some(RetryAfter::After(Duration::from_secs(120))),
        "the server asked to be left alone for 120 seconds: {refused}"
    );
}
