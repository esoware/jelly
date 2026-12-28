use std::sync::Arc;
use std::time::Duration;

use bitcoin::ScriptBuf;
use jelly_electrum::{
    ElectrumError, Method,
    test_util::{Answer, FakeElectrum, bitcoin_genesis_header, script_hash},
};
use tokio::time::{sleep, timeout};

use crate::common::script;

fn watching_fake() -> FakeElectrum {
    let fake = FakeElectrum::new();
    let tip = format!(r#"{{"height":100,"hex":"{}"}}"#, bitcoin_genesis_header());
    fake.always(Method::HeadersSubscribe, Answer::Result(tip));
    fake.always(Method::ScripthashSubscribe, Answer::Result("null".to_owned()));
    fake
}

#[tokio::test]
async fn a_fresh_registration_resolves_immediately_and_registers_both_subscriptions() {
    let fake = watching_fake();
    let client = fake.client().await.expect("the fake negotiates");
    client.watch(&[script()]).await.expect("a fresh registration resolves");
    assert!(fake.has_been_called(Method::HeadersSubscribe), "the tip registration went out");
    assert_eq!(fake.calls_to(Method::ScripthashSubscribe).len(), 1, "one script registration");
}

#[tokio::test(start_paused = true)]
async fn a_server_push_wakes_a_waiting_watch() {
    let fake = watching_fake();
    let client = Arc::new(fake.client().await.expect("the fake negotiates"));
    client.watch(&[]).await.expect("the registration pass");
    timeout(Duration::from_secs(5), client.watch(&[])).await.expect_err("nothing happened since");

    let waiter = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.watch(&[]).await }
    });

    // The fake sends queued pushes with its next answer.
    fake.push_notification(Method::HeadersSubscribe, r#"[{"height":101}]"#);
    client.tip().await.expect("a request that flushes the push");

    timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the push wakes the watch")
        .expect("the waiter task runs")
        .expect("the woken watch is an activity hint");
}

#[tokio::test(start_paused = true)]
async fn a_changed_script_set_reregisters_before_waiting() {
    let fake = watching_fake();
    let client = fake.client().await.expect("the fake negotiates");
    client.watch(&[]).await.expect("the registration pass");
    assert!(
        fake.calls_to(Method::ScripthashSubscribe).is_empty(),
        "an empty set registers nothing"
    );

    // The push arrives with the re-registration's answer, so this one call registers
    // and wakes.
    fake.push_notification(Method::ScripthashSubscribe, r#"["ab","cd"]"#);
    timeout(Duration::from_secs(5), client.watch(&[script()]))
        .await
        .expect("the re-registration is woken by the push")
        .expect("the woken watch is an activity hint");
    assert_eq!(fake.calls_to(Method::ScripthashSubscribe).len(), 1, "the new set was registered");
}

#[tokio::test]
async fn a_refused_script_registration_degrades_to_headers_instead_of_failing() {
    for (code, message) in [(1, "history too large"), (-101, "excessive resource usage")] {
        let fake = watching_fake();
        let refusal = Answer::Error { code, message: message.to_owned() };
        fake.always(Method::ScripthashSubscribe, refusal);
        let client = fake.client().await.expect("the fake negotiates");
        client.watch(&[script()]).await.expect("a refusal costs granularity, not the watch");
        assert!(fake.has_been_called(Method::HeadersSubscribe), "the header registration stands");
    }
}

#[tokio::test]
async fn bug_a_script_the_server_refuses_never_keeps_the_later_ones_from_registering() {
    let scripts: Vec<ScriptBuf> =
        (0..25).map(|seed| ScriptBuf::from_bytes(vec![seed; 22])).collect();
    // The fake writes this in place of a result, so it ends that field and adds the error.
    let refused = r#"null,"error":{"code":1,"message":"history too large"}"#;
    let answers = scripts.iter().enumerate().map(|(index, script)| {
        (script_hash(script), if index == 0 { refused } else { "null" }.to_owned())
    });
    let fake = watching_fake();
    fake.always(Method::ScripthashSubscribe, Answer::Keyed(answers.collect()));
    let client = fake.client().await.expect("the fake negotiates");
    client.watch(&scripts).await.expect("one refusal costs one address its pushes");
    assert_eq!(fake.calls_to(Method::ScripthashSubscribe).len(), scripts.len());
}

#[tokio::test(start_paused = true)]
async fn a_dead_socket_fails_the_watch_and_the_next_call_reregisters() {
    let fake = watching_fake();
    let client = Arc::new(fake.client().await.expect("the fake negotiates"));
    client.watch(&[]).await.expect("the registration pass");
    let sockets_before = fake.sockets_opened();

    let waiter = tokio::spawn({
        let client = Arc::clone(&client);
        async move { client.watch(&[]).await }
    });

    fake.on(Method::HeadersSubscribe, Answer::HangUp);
    let _ = client.tip().await;
    let outcome = timeout(Duration::from_secs(5), waiter)
        .await
        .expect("the close wakes the watch")
        .expect("the waiter task runs");
    assert!(matches!(outcome, Err(ElectrumError::Closed { .. })), "{outcome:?}");

    let registrations_before = fake.calls_to(Method::HeadersSubscribe).len();
    client.watch(&[]).await.expect("the re-registration resolves");
    assert!(fake.sockets_opened() > sockets_before, "a fresh socket was dialed");
    assert!(
        fake.calls_to(Method::HeadersSubscribe).len() > registrations_before,
        "the tip was registered again"
    );
}

/// Less than the watch waits, and far more than the fake takes to answer.
const FLOOR: Duration = Duration::from_secs(1);

#[tokio::test(start_paused = true)]
async fn bug_a_server_that_never_stops_pushing_wakes_the_watch_no_faster_than_a_floor() {
    let fake = watching_fake();
    let client = fake.client().await.expect("the fake negotiates");
    client.watch(&[]).await.expect("the registration pass");
    let woken = async || {
        fake.push_notification(Method::HeadersSubscribe, r#"[{"height":101}]"#);
        client.tip().await.expect("a request that flushes the push");
        client.watch(&[]).await.expect("the push wakes the watch");
    };
    let ten_wakes = async {
        for _ in 0..10 {
            woken().await;
        }
    };
    timeout(FLOOR * 10, ten_wakes).await.expect_err("each wake is a whole sync");

    sleep(Duration::from_mins(1)).await;
    timeout(FLOOR / 10, woken()).await.expect("the first push after a quiet spell is immediate");
}

#[tokio::test(start_paused = true)]
async fn bug_a_server_that_keeps_hanging_up_wakes_the_watch_no_faster_than_a_floor() {
    let fake = watching_fake();
    let client = fake.client().await.expect("the fake negotiates");
    client.watch(&[]).await.expect("the registration pass");
    let five_wakes = async {
        for _ in 0..5 {
            for _ in 0..2 {
                fake.on(Method::FeeHistogram, Answer::HangUp);
            }
            client.fee_histogram().await.expect_err("the server closes each socket");
            client.watch(&[]).await.expect("a new socket registers afresh");
        }
    };
    timeout(FLOOR * 5, five_wakes).await.expect_err("each wake is a whole sync");
}

#[tokio::test(start_paused = true)]
async fn a_push_whose_wait_was_canceled_at_the_floor_still_wakes_the_next() {
    let fake = watching_fake();
    let client = fake.client().await.expect("the fake negotiates");
    client.watch(&[]).await.expect("the registration pass");
    fake.push_notification(Method::HeadersSubscribe, r#"[{"height":101}]"#);
    client.tip().await.expect("a request that flushes the push");
    timeout(FLOOR / 10, client.watch(&[])).await.expect_err("the floor holds it back");
    timeout(Duration::from_secs(5), client.watch(&[]))
        .await
        .expect("the push still counts")
        .expect("the socket is alive");
}
