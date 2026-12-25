use std::future::pending;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use jelly_core::{ChainId, Clock, EndpointLabel, FailureKind, Transport, test_util::FakeClock};
use jelly_net::{
    BestAnswer, Connect, Endpoint, EndpointOrigin, HealthClass, HttpEndpoint, HttpRequest,
    Identity, NetError, NetRuntime, Outcome, PacerPolicy, Pool, Standing, TimeoutPolicy,
    json_rpc_outcome,
    test_util::{LoopbackHttp, http_pool},
};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

use crate::common::{
    ENDPOINT_A, ENDPOINT_B, ENDPOINT_C, FakeConnection, Harness, endpoint, harness, harness_with,
    rotate,
};

const fn fail(_: &NetError) -> Outcome {
    Outcome::Fail
}

const fn accept(_: &NetError) -> Outcome {
    Outcome::Accept
}

const fn skip(_: &NetError) -> Outcome {
    Outcome::Skip
}

fn refused() -> NetError {
    NetError::protocol(&EndpointLabel::new("https", "a.example", None), "refused by the test")
}

#[tokio::test(start_paused = true)]
async fn the_walk_returns_the_first_endpoint_that_answers() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);
    harness.connector.refused_urls.lock().extend([ENDPOINT_A.to_owned(), ENDPOINT_B.to_owned()]);

    let answered = harness
        .pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect("the third endpoint answers");

    assert_eq!(answered, ENDPOINT_C);
    assert_eq!(
        *harness.connector.connects.lock(),
        vec![ENDPOINT_A.to_owned(), ENDPOINT_B.to_owned(), ENDPOINT_C.to_owned()]
    );
    assert_eq!(
        harness.health().entry(harness.pool.chain(), ENDPOINT_C).class,
        HealthClass::Healthy
    );
    assert_eq!(harness.health().entry(harness.pool.chain(), ENDPOINT_A).health.failures, 1);
}

#[tokio::test(start_paused = true)]
async fn a_deterministic_rejection_stops_at_the_first_endpoint() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);
    let calls = AtomicU32::new(0);

    let error = harness
        .pool
        .call("send", fail, |_connection| {
            calls.fetch_add(1, Ordering::SeqCst);
            async move { Err::<(), _>(refused()) }
        })
        .await
        .expect_err("the classifier stops the walk");

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(error, NetError::Protocol { .. }));
    let state = harness.health().entry(harness.pool.chain(), ENDPOINT_A).health;
    assert_eq!(state.failures, 0, "a deterministic refusal is not the endpoint's fault");
    assert_eq!(state.successes, 0);
}

#[tokio::test(start_paused = true)]
async fn an_accepted_answer_credits_the_endpoint() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);

    let error = harness
        .pool
        .call("send", accept, async |_connection| Err::<(), _>(refused()))
        .await
        .expect_err("the answer is an error the caller asked for");

    assert!(matches!(error, NetError::Protocol { .. }));
    assert_eq!(harness.health().entry(harness.pool.chain(), ENDPOINT_A).health.successes, 1);
    assert_eq!(harness.connector.connects.lock().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_skipped_endpoint_is_passed_over_without_a_penalty() {
    let policy = PacerPolicy {
        backoff_floor: Duration::from_secs(5),
        backoff_ceiling: Duration::from_secs(5),
        ..PacerPolicy::UNTHROTTLED
    };
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], policy);

    let answered = harness
        .pool
        .call("logs", skip, async |connection| {
            if connection.url == ENDPOINT_A { Err(refused()) } else { Ok(connection.url.clone()) }
        })
        .await
        .expect("the second endpoint answers");
    assert_eq!(answered, ENDPOINT_B);
    let state = harness.health().entry(harness.pool.chain(), ENDPOINT_A).health;
    assert_eq!(state.failures, 0, "a skipped endpoint is not blamed");

    let answered = harness
        .pool
        .call("balance", rotate, async |connection| {
            if connection.url == ENDPOINT_B { Err(refused()) } else { Ok(connection.url.clone()) }
        })
        .await
        .expect("the skipped endpoint is not cooling down");
    assert_eq!(answered, ENDPOINT_A);
}

#[tokio::test(start_paused = true)]
async fn a_reported_attempt_names_the_reason_and_not_only_its_class() {
    let harness = harness(&[ENDPOINT_A]);
    harness.connector.refused_urls.lock().push(ENDPOINT_A.to_owned());

    let error = harness
        .pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect_err("the only endpoint refuses");

    let NetError::AllFailed { attempts, .. } = error else {
        panic!("an exhausted walk reports every attempt");
    };
    let attempt = attempts.first().expect("one attempt");
    assert_eq!(attempt.kind, FailureKind::Connect);
    assert!(attempt.message.contains("a.example"), "{}", attempt.message);
    assert!(attempt.message.contains("connect"), "{}", attempt.message);
    assert!(attempt.message.contains("refused"), "{}", attempt.message);
}

#[tokio::test(start_paused = true)]
async fn the_walk_deadline_stops_the_rotation_early() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);
    // The walk has 45 seconds and each dial burns 20.
    *harness.connector.advance_on_connect.lock() = Duration::from_secs(20);
    harness.connector.refused_urls.lock().extend([
        ENDPOINT_A.to_owned(),
        ENDPOINT_B.to_owned(),
        ENDPOINT_C.to_owned(),
    ]);

    let error = harness
        .pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect_err("no endpoint answers");

    let NetError::AllFailed { attempts, .. } = &error else {
        panic!("expected three reported attempts, got {error}");
    };
    assert_eq!(attempts.len(), 3);
    assert_eq!(harness.connector.connects.lock().len(), 3);

    let four: Vec<_> = [ENDPOINT_A, ENDPOINT_B, ENDPOINT_C, "https://d.example"]
        .iter()
        .map(|url| endpoint(url).expect("a canonical url"))
        .collect();
    let pool = harness.pool_over(four);
    harness.connector.connects.lock().clear();
    harness.connector.refused_urls.lock().push("https://d.example".to_owned());
    let _ = pool.call("head", rotate, async |connection| Ok(connection.url.clone())).await;
    assert_eq!(harness.connector.connects.lock().len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_hanging_attempt_times_out_and_rotates() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);

    let answered = harness
        .pool
        .call("head", rotate, async |connection| {
            if connection.url == ENDPOINT_A {
                pending::<()>().await;
            }
            Ok(connection.url.clone())
        })
        .await
        .expect("the second endpoint answers");

    assert_eq!(answered, ENDPOINT_B);
    let first = harness.health().entry(harness.pool.chain(), ENDPOINT_A).health;
    assert_eq!(first.failures, 1);
    assert_eq!(first.last_error.as_deref(), Some("https://a.example: timed out after 15000 ms"));
}

#[tokio::test(start_paused = true)]
async fn a_slow_dial_leaves_the_call_only_what_is_left_of_the_attempt() {
    let harness = harness(&[ENDPOINT_A]);
    *harness.connector.advance_on_connect.lock() = Duration::from_secs(12);

    let error = harness
        .pool
        .call("head", rotate, async |_connection| pending::<Result<String, NetError>>().await)
        .await
        .expect_err("the only endpoint never answers");

    let NetError::AllFailed { attempts, .. } = error else {
        panic!("an exhausted walk reports every attempt");
    };
    let attempt = attempts.first().expect("one attempt");
    assert_eq!(attempt.kind, FailureKind::Timeout);
    assert!(attempt.message.contains("3000 ms"), "{}", attempt.message);
}

#[tokio::test(start_paused = true)]
async fn an_identity_check_that_never_answers_times_out_and_rotates() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
    harness.connector.silent_identity_urls.lock().push(ENDPOINT_A.to_owned());

    let answered = harness
        .pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect("the second endpoint answers");

    assert_eq!(answered, ENDPOINT_B);
    let first = harness.health().entry(harness.pool.chain(), ENDPOINT_A).health;
    assert_eq!(first.failures, 1);
    assert_eq!(first.last_error.as_deref(), Some("https://a.example: timed out after 15000 ms"));
}

#[tokio::test(start_paused = true)]
async fn an_endpoint_on_the_wrong_network_is_never_tried_again() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
    harness.connector.wrong_network_urls.lock().push(ENDPOINT_A.to_owned());

    let answered = harness
        .pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect("the second endpoint answers");
    assert_eq!(answered, ENDPOINT_B);

    // Past the mismatch's cooldown, so only the disqualification keeps a out.
    harness.connector.clock.advance(Duration::from_secs(1));
    harness.connector.identity_checks.lock().clear();
    harness.connector.connects.lock().clear();
    let error = harness
        .pool
        .call("head", rotate, async |connection| {
            if connection.url == ENDPOINT_B { Err(refused()) } else { Ok(connection.url.clone()) }
        })
        .await
        .expect_err("b refuses and a is not tried");

    let NetError::AllFailed { attempts, .. } = error else {
        panic!("an exhausted walk reports every attempt");
    };
    let hosts: Vec<&str> = attempts.iter().map(|attempt| attempt.endpoint.host()).collect();
    assert_eq!(hosts, ["b.example"]);
    assert_eq!(*harness.connector.connects.lock(), Vec::<String>::new(), "b is still cached");
    assert_eq!(*harness.connector.identity_checks.lock(), Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn a_mismatch_rotates_even_when_the_classifier_would_stop() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
    harness.connector.wrong_network_urls.lock().push(ENDPOINT_A.to_owned());

    let answered = harness
        .pool
        .call("head", fail, async |connection| Ok(connection.url.clone()))
        .await
        .expect("the second endpoint answers");

    assert_eq!(answered, ENDPOINT_B);
}

#[tokio::test(start_paused = true)]
async fn the_identity_check_runs_once_per_endpoint() {
    let harness = harness(&[ENDPOINT_A]);

    for _ in 0..3u8 {
        let _ =
            harness.pool.call("head", rotate, async |connection| Ok(connection.url.clone())).await;
    }

    assert_eq!(*harness.connector.identity_checks.lock(), vec![ENDPOINT_A.to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn an_empty_pool_reports_no_endpoints() {
    let harness = harness(&[]);

    let error = harness
        .pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect_err("nothing to try");

    assert!(matches!(error, NetError::NoEndpoints { .. }));
}

#[tokio::test(start_paused = true)]
async fn a_broadcast_passes_over_an_endpoint_it_never_reached() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);
    harness.connector.refused_urls.lock().push(ENDPOINT_A.to_owned());

    let sent = harness
        .pool
        .broadcast_once("broadcast", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect("the second endpoint takes it");

    assert_eq!(sent, ENDPOINT_B);
    assert_eq!(harness.connector.connects.lock().len(), 2);
}

const ONE_AT_A_TIME: PacerPolicy = PacerPolicy {
    min_interval: Duration::from_millis(200),
    burst: 1,
    max_concurrent: 1,
    backoff_floor: Duration::from_secs(5),
    backoff_ceiling: Duration::from_secs(5),
};

/// The pacer reads the fake clock but the walk sleeps on tokio's, so this moves the fake
/// clock once the walk is asleep.
async fn advance_while_asleep(harness: &Harness, by: Duration) {
    sleep(Duration::from_millis(1)).await;
    harness.connector.clock.advance(by);
}

async fn echo(connection: Arc<FakeConnection>) -> Result<String, NetError> {
    Ok(connection.url.clone())
}

#[tokio::test(start_paused = true)]
async fn a_walk_waits_for_its_only_endpoint_to_be_paced_back_in() {
    let harness = harness_with(&[ENDPOINT_A], ONE_AT_A_TIME);
    harness.pool.call("head", rotate, echo).await.expect("the first call spends the token");

    let (answered, ()) = tokio::join!(
        harness.pool.call("head", rotate, echo),
        advance_while_asleep(&harness, Duration::from_millis(200)),
    );

    assert_eq!(answered.expect("the walk waited for the next token"), ENDPOINT_A);
}

#[tokio::test(start_paused = true)]
async fn calls_at_one_endpoint_are_paced_past_its_burst() {
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], ONE_AT_A_TIME);

    for _ in 0..8u8 {
        let (answered, ()) = tokio::join!(
            harness.pool.call_at(ENDPOINT_B, "ring members", rotate, echo),
            advance_while_asleep(&harness, Duration::from_millis(200)),
        );
        assert_eq!(answered.expect("every read reaches b"), ENDPOINT_B);
    }
    assert_eq!(*harness.connector.connects.lock(), vec![ENDPOINT_B.to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn a_walk_comes_back_to_a_paced_endpoint_after_the_others_fail() {
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], ONE_AT_A_TIME);
    harness.pool.call_at(ENDPOINT_A, "head", rotate, echo).await.expect("a spends its token");
    harness.connector.refused_urls.lock().push(ENDPOINT_B.to_owned());

    let (answered, ()) = tokio::join!(
        harness.pool.call("head", rotate, echo),
        advance_while_asleep(&harness, Duration::from_millis(200)),
    );

    assert_eq!(answered.expect("a answers once it is paced back in"), ENDPOINT_A);
    assert_eq!(
        *harness.connector.connects.lock(),
        vec![ENDPOINT_A.to_owned(), ENDPOINT_B.to_owned()]
    );
    assert_eq!(harness.health().entry(harness.pool.chain(), ENDPOINT_B).health.failures, 1);
}

#[tokio::test(start_paused = true)]
async fn a_broadcast_waits_for_a_paced_endpoint_but_never_sends_twice() {
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], ONE_AT_A_TIME);
    for url in [ENDPOINT_A, ENDPOINT_B] {
        harness.pool.call_at(url, "head", rotate, echo).await.expect("each spends its token");
    }
    let sends = AtomicU32::new(0);

    let (sent, ()) = tokio::join!(
        harness.pool.broadcast_once("broadcast", rotate, |_connection| {
            sends.fetch_add(1, Ordering::SeqCst);
            async { Err::<(), _>(refused()) }
        }),
        advance_while_asleep(&harness, Duration::from_millis(200)),
    );

    let error = sent.expect_err("the one attempt failed");
    assert!(matches!(error, NetError::AllFailed { .. }), "{error}");
    assert_eq!(sends.load(Ordering::SeqCst), 1);
}

async fn broadcast_after(
    failure: fn(EndpointLabel) -> NetError,
) -> (Result<String, NetError>, u32) {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
    let sends = AtomicU32::new(0);
    let sent = harness
        .pool
        .broadcast_once("broadcast", rotate, async |connection| {
            sends.fetch_add(1, Ordering::SeqCst);
            if connection.url == ENDPOINT_A {
                Err(failure(EndpointLabel::new("https", "a.example", None)))
            } else {
                Ok(connection.url.clone())
            }
        })
        .await;
    (sent, sends.load(Ordering::SeqCst))
}

#[tokio::test(start_paused = true)]
async fn a_broadcast_an_endpoint_turned_away_unread_goes_to_the_next() {
    let (sent, sends) =
        broadcast_after(|endpoint| NetError::RateLimited { endpoint, retry_after: None }).await;
    assert_eq!(sent.expect("the second endpoint takes it"), ENDPOINT_B);
    assert_eq!(sends, 2);
}

#[tokio::test(start_paused = true)]
async fn a_broadcast_whose_fate_is_unknown_is_never_repeated() {
    for failure in
        [(|endpoint| NetError::Timeout { endpoint, elapsed_millis: 1 }) as fn(_) -> _, |endpoint| {
            NetError::Status { endpoint, status: 502 }
        }]
    {
        let (sent, sends) = broadcast_after(failure).await;
        assert!(matches!(sent, Err(NetError::AllFailed { .. })), "{sent:?}");
        assert_eq!(sends, 1);
    }
}

#[tokio::test(start_paused = true)]
async fn a_broadcast_goes_on_past_an_endpoint_it_never_reached() {
    for is_dial_silent in [true, false] {
        let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
        let connector = &harness.connector;
        let silent = if is_dial_silent {
            &connector.silent_connect_urls
        } else {
            &connector.silent_identity_urls
        };
        silent.lock().push(ENDPOINT_A.to_owned());
        let sent = harness
            .pool
            .broadcast_once("broadcast", rotate, async |connection| Ok(connection.url.clone()))
            .await;
        assert_eq!(sent.expect("the second endpoint takes it"), ENDPOINT_B);
    }
}

#[tokio::test(start_paused = true)]
async fn a_broadcast_no_endpoint_read_says_so() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
    harness.connector.refused_urls.lock().extend([ENDPOINT_A.to_owned(), ENDPOINT_B.to_owned()]);
    let error = harness.pool.broadcast_once("broadcast", rotate, echo).await.unwrap_err();
    assert!(matches!(error, NetError::AllFailed { has_sent: false, .. }), "{error}");

    let (sent, _) =
        broadcast_after(|endpoint| NetError::Timeout { endpoint, elapsed_millis: 1 }).await;
    assert!(matches!(sent, Err(NetError::AllFailed { has_sent: true, .. })), "{sent:?}");
}

#[tokio::test(start_paused = true)]
async fn a_cooldown_longer_than_the_walk_is_not_waited_for() {
    let policy = PacerPolicy {
        backoff_floor: Duration::from_secs(60),
        backoff_ceiling: Duration::from_secs(60),
        ..ONE_AT_A_TIME
    };
    let harness = harness_with(&[ENDPOINT_A], policy);
    harness.connector.refused_urls.lock().push(ENDPOINT_A.to_owned());
    let _ = harness.pool.call("head", rotate, echo).await;

    let error = timeout(Duration::from_millis(1), harness.pool.call("head", rotate, echo))
        .await
        .expect("nothing waited")
        .expect_err("a is cooling down");

    assert!(matches!(error, NetError::NoneReady { .. }), "{error}");
    assert_eq!(harness.connector.connects.lock().len(), 1, "nothing was sent");
}

#[tokio::test(start_paused = true)]
async fn a_quarantined_pin_falls_behind_an_untried_endpoint() {
    let harness = harness(&[]);
    let first = endpoint(ENDPOINT_A).expect("a canonical url").with_origin(EndpointOrigin::Pinned);
    let second = endpoint(ENDPOINT_B).expect("a canonical url");
    let pool = harness.pool_over(vec![first.clone(), second]);

    let answered = pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect("the pin answers while it is healthy");
    assert_eq!(answered, ENDPOINT_A);

    for _ in 0..3u8 {
        harness
            .health()
            .record_failure(&first, &NetError::timed_out(first.label(), Duration::from_secs(15)));
    }
    assert_eq!(harness.health().entry(pool.chain(), ENDPOINT_A).class, HealthClass::Quarantined);
    assert_eq!(harness.health().entry(pool.chain(), ENDPOINT_B).class, HealthClass::Unknown);

    harness.connector.connects.lock().clear();
    let answered = pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect("b answers");

    assert_eq!(answered, ENDPOINT_B);
    assert_eq!(*harness.connector.connects.lock(), vec![ENDPOINT_B.to_owned()]);
}

fn ranked(endpoint: &Endpoint) -> Standing {
    match endpoint.url() {
        ENDPOINT_A => Standing::Fallback,
        ENDPOINT_B => Standing::Excluded,
        _ => Standing::Preferred,
    }
}

const fn nowhere(_: &Endpoint) -> Standing {
    Standing::Excluded
}

#[tokio::test(start_paused = true)]
async fn a_ranked_walk_asks_the_preferred_endpoint_then_the_fallback_and_never_an_excluded_one() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);

    let error = harness
        .pool
        .call_ranked("head", rotate, ranked, async |_connection| Err::<String, _>(refused()))
        .await
        .expect_err("every endpoint asked refuses");

    let NetError::AllFailed { attempts, .. } = error else {
        panic!("an exhausted walk reports every attempt");
    };
    let hosts: Vec<&str> = attempts.iter().map(|attempt| attempt.endpoint.host()).collect();
    assert_eq!(hosts, ["c.example", "a.example"]);
    assert_eq!(
        *harness.connector.connects.lock(),
        vec![ENDPOINT_C.to_owned(), ENDPOINT_A.to_owned()]
    );
}

#[tokio::test(start_paused = true)]
async fn a_ranked_broadcast_tries_only_the_preferred_endpoint() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);

    let error = harness
        .pool
        .broadcast_once_ranked("broadcast", rotate, ranked, async |connection| {
            if connection.url == ENDPOINT_C { Err(refused()) } else { Ok(connection.url.clone()) }
        })
        .await
        .expect_err("the one endpoint tried refused");

    let NetError::AllFailed { attempts, .. } = error else {
        panic!("a failed broadcast reports its attempt");
    };
    let hosts: Vec<&str> = attempts.iter().map(|attempt| attempt.endpoint.host()).collect();
    assert_eq!(hosts, ["c.example"]);
    assert_eq!(*harness.connector.connects.lock(), vec![ENDPOINT_C.to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn an_untried_preferred_endpoint_goes_before_a_fallback_that_has_answered() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_C]);
    let proven = endpoint(ENDPOINT_A).expect("a canonical url");
    harness.health().record_success(&proven, Duration::from_millis(50));
    let echo = async |connection: Arc<FakeConnection>| Ok(connection.url.clone());

    let unranked = harness.pool.call("head", rotate, echo).await.expect("a answers");
    assert_eq!(unranked, ENDPOINT_A);

    let answered = harness.pool.call_ranked("head", rotate, ranked, echo).await.expect("c answers");
    assert_eq!(answered, ENDPOINT_C);
}

#[tokio::test(start_paused = true)]
async fn a_failing_preferred_endpoint_falls_behind_a_healthy_fallback() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_C]);
    let failing = endpoint(ENDPOINT_C).expect("a canonical url");
    harness.health().record_failure(&failing, &refused());
    assert_eq!(
        harness.health().entry(harness.pool.chain(), ENDPOINT_C).class,
        HealthClass::Degraded
    );

    let answered = harness
        .pool
        .call_ranked("head", rotate, ranked, async |connection| Ok(connection.url.clone()))
        .await
        .expect("the fallback answers");

    assert_eq!(answered, ENDPOINT_A);
    assert_eq!(*harness.connector.connects.lock(), vec![ENDPOINT_A.to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn a_walk_that_excludes_every_endpoint_sends_nothing() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);

    let error = harness
        .pool
        .call_ranked("history", rotate, nowhere, async |connection| Ok(connection.url.clone()))
        .await
        .expect_err("no endpoint serves the request");

    assert!(matches!(error, NetError::NoEndpoints { .. }), "{error}");
    assert!(harness.connector.connects.lock().is_empty(), "nothing was sent");
}

#[derive(Debug)]
struct RefusingIdentity {
    refusing: &'static str,
}

#[async_trait]
impl Connect<FakeConnection> for RefusingIdentity {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<FakeConnection>, NetError> {
        Ok(Arc::new(FakeConnection { url: endpoint.url().to_owned() }))
    }

    async fn identify(
        &self,
        endpoint: &Endpoint,
        _connection: &FakeConnection,
    ) -> Result<Identity, NetError> {
        if endpoint.url() == self.refusing {
            return Err(NetError::Rpc {
                endpoint: endpoint.label().clone(),
                code: -32601,
                message: "Method not found".to_owned(),
            });
        }
        Ok(Identity::confirmed("chain id 1"))
    }
}

const fn by_rpc_code(error: &NetError) -> Outcome {
    if let NetError::Rpc { code, .. } = *error { json_rpc_outcome(code) } else { Outcome::Rotate }
}

#[tokio::test(start_paused = true)]
async fn an_identity_check_that_errors_rotates_even_when_the_classifier_would_stop() {
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
    let runtime = NetRuntime::with_pacing(clock, PacerPolicy::UNTHROTTLED);
    let pool = runtime.pool(
        ChainId::Ethereum,
        Transport::HttpJsonrpc,
        Arc::new(RefusingIdentity { refusing: ENDPOINT_A }),
        vec![
            endpoint(ENDPOINT_A).expect("a canonical url"),
            endpoint(ENDPOINT_B).expect("a canonical url"),
        ],
    );

    let answered =
        pool.call("head", by_rpc_code, async |connection| Ok(connection.url.clone())).await;

    assert_eq!(
        answered.as_ref().ok().map(String::as_str),
        Some(ENDPOINT_B),
        "the walk stopped at the host that failed its identity check: {answered:?}"
    );
}

#[derive(Debug, Default)]
struct SlowConfirmationThenMismatch {
    checks: AtomicU32,
    first_check_started: Notify,
    release_first_check: Notify,
}

#[async_trait]
impl Connect<FakeConnection> for SlowConfirmationThenMismatch {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<FakeConnection>, NetError> {
        Ok(Arc::new(FakeConnection { url: endpoint.url().to_owned() }))
    }

    async fn identify(
        &self,
        _endpoint: &Endpoint,
        _connection: &FakeConnection,
    ) -> Result<Identity, NetError> {
        if self.checks.fetch_add(1, Ordering::SeqCst) == 0 {
            self.first_check_started.notify_one();
            self.release_first_check.notified().await;
            return Ok(Identity::confirmed("chain id 1"));
        }
        Ok(Identity::Mismatch { expected: "1".to_owned(), found: "56".to_owned() })
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_confirmation_never_readmits_an_endpoint_disqualified_for_another_network() {
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
    let runtime = NetRuntime::with_pacing(clock, PacerPolicy::UNTHROTTLED);
    let connector = Arc::new(SlowConfirmationThenMismatch::default());
    let pool: Arc<Pool<FakeConnection>> = Arc::new(runtime.pool(
        ChainId::Ethereum,
        Transport::HttpJsonrpc,
        Arc::<SlowConfirmationThenMismatch>::clone(&connector),
        vec![endpoint(ENDPOINT_A).expect("a canonical url")],
    ));
    let echo = async |connection: Arc<FakeConnection>| Ok(connection.url.clone());

    let slow = tokio::spawn({
        let pool = Arc::clone(&pool);
        async move { pool.call("head", rotate, echo).await }
    });
    connector.first_check_started.notified().await;

    let mismatched = pool.call("head", rotate, echo).await;
    assert!(
        matches!(mismatched, Err(NetError::AllFailed { .. })),
        "the second check found another network: {mismatched:?}"
    );

    connector.release_first_check.notify_one();
    let _ = slow.await.expect("the slow walk ran");

    let after = pool.call("head", rotate, echo).await;
    assert!(
        matches!(after, Err(NetError::NoneReady { .. })),
        "an endpoint disqualified for serving another network should never be asked \
         again this session, but the next walk was answered by it: {after:?}"
    );
}

#[test]
fn every_transport_has_a_budget_and_monero_gets_the_slow_one() {
    for transport in Transport::ALL {
        let policy = TimeoutPolicy::for_transport(transport);
        assert!(policy.connect <= policy.per_attempt, "{transport}");
        assert!(policy.per_attempt < policy.walk, "{transport}");
        assert!(policy.floor < policy.per_attempt, "{transport}");
    }
    let slow = TimeoutPolicy::for_transport(Transport::MoneroRpc);
    assert!(slow.per_attempt > TimeoutPolicy::for_transport(Transport::HttpJsonrpc).per_attempt);
}

#[tokio::test(start_paused = true)]
async fn a_call_at_one_endpoint_reaches_that_endpoint_and_no_other() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);

    let answered = harness
        .pool
        .call_at(ENDPOINT_B, "follow up", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect("the named endpoint answers");
    assert_eq!(answered, ENDPOINT_B);
    assert_eq!(*harness.connector.connects.lock(), vec![ENDPOINT_B.to_owned()]);

    harness.connector.refused_urls.lock().push(ENDPOINT_C.to_owned());
    let error = harness
        .pool
        .call_at(ENDPOINT_C, "follow up", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect_err("the named endpoint refused the dial");
    assert!(error.is_unsent(), "{error}");
    assert_eq!(
        *harness.connector.connects.lock(),
        vec![ENDPOINT_B.to_owned(), ENDPOINT_C.to_owned()],
        "a failure there is not rotated to another endpoint"
    );
    assert_eq!(harness.health().entry(harness.pool.chain(), ENDPOINT_C).health.failures, 1);
}

#[tokio::test(start_paused = true)]
async fn a_call_at_an_endpoint_that_answered_badly_was_sent() {
    let harness = harness(&[ENDPOINT_A]);
    let error = harness
        .pool
        .call_at(ENDPOINT_A, "follow up", rotate, async |_connection| Err::<(), _>(refused()))
        .await
        .expect_err("the endpoint refused");
    assert!(!error.is_unsent(), "it answered: {error}");
}

#[tokio::test(start_paused = true)]
async fn a_call_at_a_removed_or_disqualified_endpoint_is_unsent() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
    let error = harness
        .pool
        .call_at(ENDPOINT_C, "follow up", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect_err("that endpoint is not configured");
    assert!(matches!(error, NetError::NoEndpoints { .. }), "{error}");
    assert!(error.is_unsent());
    assert!(harness.connector.connects.lock().is_empty(), "nothing was dialed");

    harness.connector.wrong_network_urls.lock().push(ENDPOINT_A.to_owned());
    let _ = harness.pool.call("head", rotate, async |connection| Ok(connection.url.clone())).await;
    let error = harness
        .pool
        .call_at(ENDPOINT_A, "follow up", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect_err("a serves another network");
    assert!(matches!(error, NetError::WrongNetwork { .. }), "{error}");
    assert!(error.is_unsent());
}

#[tokio::test(start_paused = true)]
async fn the_best_answer_set_aside_stands_once_no_endpoint_improves_on_it() {
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);
    let walk = async |ranks: [u64; 3], last: Outcome| {
        let best = BestAnswer::default();
        let answered = harness
            .pool
            .call("head", rotate, async |connection| {
                let label = EndpointLabel::from_url(&connection.url);
                let index = harness.pool.endpoints().iter().position(|one| *one.label() == label);
                let index = index.expect("the pool dialed one of its endpoints");
                if index == 2 && last == Outcome::Accept {
                    return Ok(connection.url.clone());
                }
                Err(best.set_aside(&label, ranks[index], connection.url.clone()))
            })
            .await;
        best.settle(answered).expect("every endpoint gave an answer")
    };

    assert_eq!(walk([1, 2, 1], Outcome::Skip).await, ENDPOINT_B, "the highest rank stands");
    assert_eq!(walk([1, 1, 1], Outcome::Skip).await, ENDPOINT_A, "the first of equals stands");
    assert_eq!(walk([3, 3, 0], Outcome::Accept).await, ENDPOINT_C, "a full answer beats any");
    for url in [ENDPOINT_A, ENDPOINT_B, ENDPOINT_C] {
        assert_eq!(harness.health().entry(harness.pool.chain(), url).health.failures, 0, "{url}");
    }
}

async fn set_aside_by_b(harness: &Harness) -> Result<String, NetError> {
    let best = BestAnswer::default();
    let answered = harness
        .pool
        .call("head", rotate, async |connection| {
            if connection.url == ENDPOINT_A {
                return Ok(connection.url.clone());
            }
            let label = EndpointLabel::from_url(&connection.url);
            Err(best.set_aside(&label, 0, connection.url.clone()))
        })
        .await;
    best.settle(answered)
}

const fn backing_off_for(backoff: Duration) -> PacerPolicy {
    PacerPolicy { backoff_floor: backoff, backoff_ceiling: backoff, ..PacerPolicy::UNTHROTTLED }
}

#[tokio::test(start_paused = true)]
async fn bug_an_answer_to_settle_for_does_not_wait_out_the_cooldown_of_an_endpoint_that_is_down() {
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], backing_off_for(Duration::from_secs(40)));
    harness.connector.refused_urls.lock().push(ENDPOINT_A.to_owned());
    for walk in ["the walk that finds a down", "the walk during its cooldown"] {
        let settled = timeout(Duration::from_secs(3), set_aside_by_b(&harness)).await;
        let settled = settled.unwrap_or_else(|_| panic!("{walk} held b's answer back"));
        assert_eq!(settled.expect("b answered"), ENDPOINT_B, "{walk}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_better_answer_a_moment_away_is_waited_for() {
    let cooldown = Duration::from_millis(500);
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], backing_off_for(cooldown));
    harness.connector.refused_urls.lock().push(ENDPOINT_A.to_owned());
    assert_eq!(harness.pool.call("head", rotate, echo).await.expect("b answers"), ENDPOINT_B);

    harness.connector.refused_urls.lock().clear();
    let (settled, ()) =
        tokio::join!(set_aside_by_b(&harness), advance_while_asleep(&harness, cooldown));
    assert_eq!(settled.expect("both endpoints are up"), ENDPOINT_A);
}

fn pinned_a_beside_b(harness: &Harness) -> Pool<FakeConnection> {
    let pinned = endpoint(ENDPOINT_A).expect("a canonical url").with_origin(EndpointOrigin::Pinned);
    harness.pool_over(vec![pinned, endpoint(ENDPOINT_B).expect("a canonical url")])
}

#[tokio::test(start_paused = true)]
async fn bug_a_pin_that_failed_once_goes_first_again_after_a_day() {
    let harness = harness(&[]);
    let pool = pinned_a_beside_b(&harness);
    harness.connector.refused_urls.lock().push(ENDPOINT_A.to_owned());
    let answered = pool.call("head", rotate, echo).await.expect("b answers while the pin is down");
    assert_eq!(answered, ENDPOINT_B);

    harness.connector.refused_urls.lock().clear();
    harness.connector.clock.advance(Duration::from_hours(24));

    assert_eq!(
        pool.call("head", rotate, echo).await.expect("both endpoints are up"),
        ENDPOINT_A,
        "one failure a day ago should not keep a pinned endpoint behind a default one"
    );
}

#[tokio::test(start_paused = true)]
async fn bug_a_healthy_pin_out_of_tokens_is_waited_for_and_not_passed_over() {
    let harness = harness_with(&[], ONE_AT_A_TIME);
    let pool = pinned_a_beside_b(&harness);
    assert_eq!(pool.call("head", rotate, echo).await.expect("the pin answers"), ENDPOINT_A);

    let (answered, ()) = tokio::join!(
        pool.call("head", rotate, echo),
        advance_while_asleep(&harness, Duration::from_millis(200)),
    );

    assert_eq!(
        answered.expect("both endpoints are up"),
        ENDPOINT_A,
        "the pin has not failed and is ready in 200 milliseconds, so no other endpoint should \
         learn of the request"
    );
}

#[tokio::test(start_paused = true)]
async fn a_pin_that_stays_out_of_tokens_does_not_use_up_the_walk() {
    let harness = harness_with(&[], ONE_AT_A_TIME);
    let pool = pinned_a_beside_b(&harness);
    assert_eq!(pool.call("head", rotate, echo).await.expect("the pin answers"), ENDPOINT_A);

    let answered = timeout(Duration::from_secs(20), pool.call("head", rotate, echo))
        .await
        .expect("other requests can take every token, so the wait for one has a limit");
    assert_eq!(answered.expect("b is up"), ENDPOINT_B);
}

#[tokio::test(start_paused = true)]
async fn a_healthy_pin_that_is_cooling_down_or_busy_is_passed_over_at_once() {
    let harness = harness_with(&[], PacerPolicy { burst: 9, ..ONE_AT_A_TIME });
    let pool = pinned_a_beside_b(&harness);
    let pin = &pool.endpoints()[0];
    for _ in 0..9u8 {
        harness.health().record_success(pin, Duration::from_millis(10));
    }
    let at_once = Duration::from_millis(1);

    let while_busy = pool
        .call("outer", rotate, async |connection| {
            if connection.url == ENDPOINT_A {
                return timeout(at_once, pool.call("inner", rotate, echo)).await.expect("no wait");
            }
            Ok(connection.url.clone())
        })
        .await;
    assert_eq!(while_busy.expect("b answers the inner call"), ENDPOINT_B);

    let after_a_failure = pool
        .call("head", rotate, async |connection| {
            if connection.url == ENDPOINT_A { Err(refused()) } else { Ok(connection.url.clone()) }
        })
        .await;
    assert_eq!(after_a_failure.expect("b answers"), ENDPOINT_B);
    assert_eq!(harness.health().entry(pool.chain(), ENDPOINT_A).class, HealthClass::Healthy);
    let while_cooling = timeout(at_once, pool.call("head", rotate, echo)).await.expect("no wait");
    assert_eq!(while_cooling.expect("b answers"), ENDPOINT_B);
}

#[tokio::test]
async fn bug_a_broadcast_answered_with_503_is_not_repeated_elsewhere() {
    let first = LoopbackHttp::start(|_| ("503 Service Unavailable", String::new()))
        .await
        .expect("a loopback server");
    let second =
        LoopbackHttp::start(|_| ("200 OK", String::new())).await.expect("a loopback server");
    let pool = http_pool(
        ChainId::Ethereum,
        Transport::HttpJsonrpc,
        Arc::new(FakeClock::default()),
        &[first.url(), second.url()],
    );

    let sent = pool
        .broadcast_once("broadcast", rotate, async |node: Arc<HttpEndpoint>| {
            let request = HttpRequest::post_json("{}", Duration::from_secs(5));
            node.send("", request).await?.into_body()
        })
        .await;

    // Envoy also answers 503 when the node behind it took the request and then dropped the
    // connection, its UC response flag.
    assert_eq!(
        (first.requests().len(), second.requests().len()),
        (1, 0),
        "a 503 does not prove the transaction went unread, so only the first endpoint should \
         get it: {sent:?}"
    );
}
