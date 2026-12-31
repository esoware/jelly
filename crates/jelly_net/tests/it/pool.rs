use std::future::pending;
use std::io::{self, ErrorKind};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::join_all;
use jelly_core::{
    ChainId, Clock, EndpointAttempt, EndpointLabel, FailureKind, SystemClock, Transport,
    test_util::FakeClock,
};
use jelly_net::{
    BestAnswer, Connect, Endpoint, EndpointOrigin, HealthClass, HttpEndpoint, HttpRequest,
    Identity, NetError, NetRuntime, Outcome, PacerPolicy, Pool, Standing, TimeoutPolicy,
    test_util::{LoopbackHttp, ServedRequest, http_pool, overlap_dials},
};
use tokio::sync::{Barrier, Notify};
use tokio::time::{sleep, timeout};

use crate::common::{
    ENDPOINT_A, ENDPOINT_B, ENDPOINT_C, FakeConnection, FakeConnector, Harness, ONE_ANSWER,
    ONE_FAILURE, TWO_FAILURES, UNTRIED, endpoint, harness, harness_with, rotate,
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

fn cut_off() -> NetError {
    let label = EndpointLabel::new("https", "a.example", None);
    NetError::endpoint(&label, FailureKind::Transport, io::Error::from(ErrorKind::ConnectionReset))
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
    let first = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
    assert_eq!(first.score_permille, ONE_FAILURE);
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
    let state = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
    assert_eq!(state.score_permille, UNTRIED, "a deterministic refusal says nothing of it");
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
    assert_eq!(harness.health().entry(harness.pool.chain(), ENDPOINT_A).score_permille, ONE_ANSWER);
    assert_eq!(harness.connector.connects.lock().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_skipped_endpoint_is_passed_over_without_a_penalty() {
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], backing_off_for(Duration::from_secs(5)));

    let answered = harness
        .pool
        .call("logs", skip, async |connection| {
            if connection.url == ENDPOINT_A { Err(refused()) } else { Ok(connection.url.clone()) }
        })
        .await
        .expect("the second endpoint answers");
    assert_eq!(answered, ENDPOINT_B);
    let state = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
    assert_eq!(state.score_permille, UNTRIED, "a skipped endpoint is not blamed");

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
    let harness = harness(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C, "https://d.example"]);
    // The walk has 45 seconds and each dial burns 20.
    *harness.connector.advance_on_connect.lock() = Duration::from_secs(20);
    harness.connector.refused_urls.lock().extend([
        ENDPOINT_A.to_owned(),
        ENDPOINT_B.to_owned(),
        ENDPOINT_C.to_owned(),
        "https://d.example".to_owned(),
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
    let first = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
    assert_eq!(first.score_permille, ONE_FAILURE, "the one never asked may be up");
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
    let first = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
    assert_eq!(first.score_permille, ONE_FAILURE);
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

    let answered = timeout(Duration::from_secs(16), harness.pool.call("head", fail, echo))
        .await
        .expect("the check has one attempt's 15 seconds and not the walk's 45")
        .expect("the second endpoint answers");

    assert_eq!(answered, ENDPOINT_B);
    let first = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
    assert_eq!(first.score_permille, ONE_FAILURE);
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

    harness.pool.call("head", rotate, echo).await.expect("the first dial answers");
    harness
        .pool
        .call_at(ENDPOINT_A, "head", rotate, async |_connection| Err::<(), _>(cut_off()))
        .await
        .expect_err("the failure drops the connection");
    harness.connector.clock.advance(PacerPolicy::UNTHROTTLED.backoff_ceiling);
    harness.pool.call("head", rotate, echo).await.expect("the second dial answers");
    let unusable = async |_connection| Err::<(), _>(refused());
    harness.pool.call_at(ENDPOINT_A, "head", rotate, unusable).await.expect_err("it answers badly");
    harness.connector.clock.advance(PacerPolicy::UNTHROTTLED.backoff_ceiling);
    harness.pool.call("head", rotate, echo).await.expect("the connection was kept");

    assert_eq!(harness.connector.connects.lock().len(), 2);
    assert_eq!(*harness.connector.identity_checks.lock(), vec![ENDPOINT_A.to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn a_shipped_endpoint_proves_its_network_once_and_any_other_in_every_pool() {
    for (origin, transport, checks) in [
        (EndpointOrigin::Default, Transport::HttpJsonrpc, 1),
        (EndpointOrigin::User, Transport::HttpJsonrpc, 2),
        (EndpointOrigin::Pinned, Transport::HttpJsonrpc, 2),
        (EndpointOrigin::Default, Transport::ElectrumSsl, 2),
    ] {
        let harness = harness(&[]);
        let parsed = Endpoint::parse(ChainId::Bitcoin, transport, "https://a.example:50002");
        let endpoint = parsed.expect("a canonical url").with_origin(origin);
        for _ in 0..2u8 {
            let connector = Arc::<FakeConnector>::clone(&harness.connector);
            let endpoints = vec![endpoint.clone()];
            let pool = harness.runtime.pool(ChainId::Bitcoin, transport, connector, endpoints);
            pool.call("head", rotate, echo).await.expect("a answers");
        }
        assert_eq!(harness.connector.connects.lock().len(), 2, "each pool dials for itself");
        let checked = harness.connector.identity_checks.lock().len();
        assert_eq!(checked, checks, "{origin:?} over {transport}");
    }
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
    let fail = async |_connection| Err::<(), _>(refused());
    harness.pool.call_at(ENDPOINT_A, "head", rotate, fail).await.expect_err("a fails once");
    harness.connector.refused_urls.lock().push(ENDPOINT_B.to_owned());

    let (answered, ()) = tokio::join!(
        harness.pool.call("head", rotate, echo),
        advance_while_asleep(&harness, ONE_AT_A_TIME.backoff_floor),
    );

    assert_eq!(answered.expect("a answers once it is paced back in"), ENDPOINT_A);
    assert_eq!(
        *harness.connector.connects.lock(),
        vec![ENDPOINT_A.to_owned(), ENDPOINT_B.to_owned()]
    );
    let failed = harness.health().entry(harness.pool.chain(), ENDPOINT_B);
    assert_eq!(failed.score_permille, ONE_FAILURE);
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
    let (sent, sends) = broadcast_after(|endpoint| NetError::rate_limited(&endpoint)).await;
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
        assert!(matches!(sent, Err(NetError::AllFailed { has_sent: true, .. })), "{sent:?}");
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
    let before = harness.health().entry(harness.pool.chain(), ENDPOINT_A);

    let error = timeout(Duration::from_millis(1), harness.pool.call("head", rotate, echo))
        .await
        .expect("nothing waited")
        .expect_err("a is cooling down");

    assert!(matches!(error, NetError::NoneReady { .. }), "{error}");
    assert_eq!(harness.connector.connects.lock().len(), 1, "nothing was sent");
    assert!(error.is_unsent(), "{error}");
    assert_eq!(harness.health().entry(harness.pool.chain(), ENDPOINT_A), before);
}

#[tokio::test(start_paused = true)]
async fn a_failing_pin_keeps_its_place_for_a_read_and_loses_it_for_a_broadcast() {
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
    assert_eq!(harness.health().entry(pool.chain(), ENDPOINT_A).class, HealthClass::Degraded);
    assert_eq!(harness.health().entry(pool.chain(), ENDPOINT_B).class, HealthClass::Unknown);

    harness.connector.connects.lock().clear();
    let answered = pool.broadcast_once("broadcast", rotate, echo).await.expect("b answers");

    assert_eq!(answered, ENDPOINT_B);
    assert_eq!(*harness.connector.connects.lock(), vec![ENDPOINT_B.to_owned()]);
    assert_eq!(pool.call("head", rotate, echo).await.expect("the pin answers"), ENDPOINT_A);
}

fn ranked(endpoint: &Endpoint) -> Standing {
    match endpoint.url() {
        ENDPOINT_A => Standing::Fallback,
        ENDPOINT_B => Standing::Excluded,
        _ => Standing::Preferred,
    }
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
    let clock = Arc::new(FakeClock::default());
    let runtime =
        NetRuntime::with_pacing(Arc::<FakeClock>::clone(&clock), PacerPolicy::UNTHROTTLED);
    let connector = Arc::new(SlowConfirmationThenMismatch::default());
    let build = || -> Arc<Pool<FakeConnection>> {
        Arc::new(runtime.pool(
            ChainId::Ethereum,
            Transport::HttpJsonrpc,
            Arc::<SlowConfirmationThenMismatch>::clone(&connector),
            vec![endpoint(ENDPOINT_A).expect("a canonical url")],
        ))
    };
    let pool = build();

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

    clock.advance(Duration::from_secs(1));
    let rebuilt = build().call("head", rotate, echo).await;
    assert!(rebuilt.is_err(), "the late confirmation left a proof behind: {rebuilt:?}");
    assert_eq!(connector.checks.load(Ordering::SeqCst), 3, "a new pool asks for the network again");
}

#[test]
fn every_transport_has_a_budget_and_monero_gets_the_slow_one() {
    for transport in Transport::ALL {
        let policy = TimeoutPolicy::for_transport(transport);
        assert!(policy.per_attempt < policy.walk, "{transport}");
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
    let failed = harness.health().entry(harness.pool.chain(), ENDPOINT_C);
    assert_eq!(failed.score_permille, ONE_FAILURE);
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

#[test]
fn an_endpoint_answered_unless_none_was_reached_or_every_one_turned_the_call_away() {
    let label = EndpointLabel::new("https", "node.invalid", None);
    let failed = |kinds: &[FailureKind]| {
        let attempt = |kind: &FailureKind| EndpointAttempt::new(label.clone(), *kind, "");
        let attempts = kinds.iter().map(attempt).collect();
        NetError::AllFailed { chain: ChainId::Ton, operation: "read", attempts, has_sent: true }
    };
    for (error, expected) in [
        (failed(&[FailureKind::Protocol]), true),
        (failed(&[FailureKind::MissingData]), true),
        (failed(&[FailureKind::Timeout, FailureKind::Server]), true),
        (failed(&[FailureKind::Connect, FailureKind::RateLimited]), false),
        (failed(&[FailureKind::Unavailable, FailureKind::Timeout]), false),
        (NetError::NoneReady { chain: ChainId::Ton, operation: "read" }, false),
        (NetError::NoEndpoints { chain: ChainId::Ton }, false),
        (NetError::TooLarge { endpoint: label.clone(), max_bytes: 1 }, true),
        (NetError::rate_limited(&label), false),
    ] {
        assert_eq!(error.has_answer(), expected, "{error:?}");
    }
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
        let class = harness.health().entry(harness.pool.chain(), url).class;
        assert_ne!(class, HealthClass::Degraded, "{url}");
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
            node.send("", HttpRequest::post_json("{}")).await?.into_body()
        })
        .await;

    // Envoy's UC flag: a 503 after the node behind it took the request and dropped the connection.
    assert_eq!(
        (first.requests().len(), second.requests().len()),
        (1, 0),
        "a 503 does not prove the transaction went unread, so only the first endpoint should \
         get it: {sent:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn bug_a_lone_endpoint_is_asked_again_only_when_that_can_help() {
    for (failure, is_broadcast, expected) in
        [(cut_off as fn() -> NetError, false, 2), (refused, false, 1), (cut_off, true, 1)]
    {
        let harness = harness_with(&[ENDPOINT_A], backing_off_for(Duration::from_millis(500)));
        let asked = AtomicU32::new(0);
        let fail_once = async |connection: Arc<FakeConnection>| {
            if asked.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(failure())
            } else {
                echo(connection).await
            }
        };
        let walk = async {
            if is_broadcast {
                harness.pool.broadcast_once("broadcast", rotate, fail_once).await
            } else {
                harness.pool.call("head", rotate, fail_once).await
            }
        };
        let (answered, ()) =
            tokio::join!(walk, advance_while_asleep(&harness, Duration::from_millis(500)));
        assert_eq!((answered.is_ok(), asked.into_inner()), (expected == 2, expected));
    }
}

fn unreliable(status: &'static str) -> impl Fn(&ServedRequest) -> (&'static str, String) {
    let has_failed = AtomicBool::new(false);
    move |_| {
        let status = if has_failed.swap(true, Ordering::SeqCst) { "200 OK" } else { status };
        (status, String::new())
    }
}

async fn ask_twice_over(
    server: &LoopbackHttp,
    is_broadcast: bool,
) -> (Result<String, NetError>, Duration) {
    let pool =
        http_pool(ChainId::Ton, Transport::HttpJsonrpc, Arc::new(SystemClock), &[server.url()]);
    let ask = async |node: Arc<HttpEndpoint>| {
        node.send("", HttpRequest::get().with_timeout(Duration::from_secs(5))).await?.into_body()
    };
    let started_millis = SystemClock.elapsed_millis();
    let answered = if is_broadcast {
        pool.broadcast_once("broadcast", rotate, ask).await
    } else {
        pool.call("head", rotate, ask).await
    };
    (answered, Duration::from_millis(SystemClock.elapsed_millis() - started_millis))
}

#[tokio::test]
async fn bug_a_lone_endpoint_that_fails_once_is_asked_again() {
    for status in ["503 Service Unavailable", "502 Bad Gateway", "429 Too Many Requests"] {
        let server = LoopbackHttp::start(unreliable(status)).await.expect("a loopback server");
        let (answered, _) = ask_twice_over(&server, false).await;
        assert!(answered.is_ok(), "{status}: {answered:?}");
        assert_eq!(server.requests().len(), 2, "{status}");
    }
}

#[tokio::test]
async fn a_lone_endpoint_is_asked_once_when_a_second_answer_would_not_differ() {
    for (status, is_broadcast) in [
        ("503 Service Unavailable\r\nretry-after: 120", false),
        ("403 Forbidden", false),
        ("503 Service Unavailable", true),
        ("502 Bad Gateway", true),
    ] {
        let server = LoopbackHttp::start(unreliable(status)).await.expect("a loopback server");
        let (answered, took) = ask_twice_over(&server, is_broadcast).await;
        assert!(answered.is_err(), "{status}: {answered:?}");
        assert_eq!(server.requests().len(), 1, "{status}");
        assert!(took < Duration::from_secs(1), "{status} was waited for: {took:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn bug_being_offline_does_not_cost_a_pin_its_place() {
    let harness = harness_with(&[], PacerPolicy { burst: 9, max_concurrent: 4, ..ONE_AT_A_TIME });
    let pool = pinned_a_beside_b(&harness);
    let both = [ENDPOINT_A.to_owned(), ENDPOINT_B.to_owned()];
    *harness.connector.advance_on_connect.lock() = Duration::from_secs(5);
    harness.connector.refused_urls.lock().extend(both);
    for _ in 0..3u8 {
        pool.call("head", rotate, echo).await.expect_err("the machine is offline");
        harness.connector.clock.advance(Duration::from_secs(5));
    }

    harness.connector.refused_urls.lock().retain(|url| url == ENDPOINT_A);
    *harness.connector.advance_on_connect.lock() = Duration::ZERO;
    for _ in 0..5u8 {
        assert_eq!(pool.call("head", rotate, echo).await.expect("b is back"), ENDPOINT_B);
    }
    harness.connector.refused_urls.lock().clear();
    harness.connector.clock.advance(Duration::from_mins(1));
    assert_eq!(pool.call("head", rotate, echo).await.expect("both are back"), ENDPOINT_A);
}

#[tokio::test(start_paused = true)]
async fn bug_being_offline_does_not_cost_a_proven_endpoint_its_place() {
    for is_other_known_to_fail in [true, false] {
        let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
        let [other, proven] = harness.pool.endpoints() else { panic!("a pool of two") };
        for _ in 0..5u8 {
            harness.health().record_success(proven, Duration::from_millis(800));
            if is_other_known_to_fail {
                harness.health().record_failure(other, &refused());
            }
        }
        let entries = || {
            [ENDPOINT_A, ENDPOINT_B].map(|url| harness.health().entry(harness.pool.chain(), url))
        };
        let before = entries();

        let both = [ENDPOINT_A.to_owned(), ENDPOINT_B.to_owned()];
        harness.connector.refused_urls.lock().extend(both);
        for _ in 0..4u8 {
            harness.pool.call("head", rotate, echo).await.expect_err("the machine is offline");
            harness.connector.clock.advance(Duration::from_secs(30));
        }
        assert_eq!(entries(), before);

        harness.connector.refused_urls.lock().clear();
        harness.connector.connects.lock().clear();
        let answered = harness.pool.call("head", rotate, echo).await.expect("both are back");
        assert_eq!(answered, ENDPOINT_B);
        assert_eq!(*harness.connector.connects.lock(), vec![ENDPOINT_B.to_owned()]);
    }
}

const fn accept_an_answer(error: &NetError) -> Outcome {
    if error.kind().is_unreachable() { Outcome::Rotate } else { Outcome::Accept }
}

const fn fail_on_an_answer(error: &NetError) -> Outcome {
    if error.kind().is_unreachable() { Outcome::Rotate } else { Outcome::Fail }
}

#[tokio::test(start_paused = true)]
async fn an_endpoint_no_walk_reached_is_blamed_once_another_one_answers() {
    for classify in [accept_an_answer as fn(&NetError) -> Outcome, fail_on_an_answer, rotate] {
        let harness = harness(&[ENDPOINT_A, ENDPOINT_B]);
        harness.connector.refused_urls.lock().push(ENDPOINT_A.to_owned());
        let answered = harness.pool.call("head", classify, async |_| Err::<(), _>(refused())).await;
        answered.expect_err("the second endpoint answers with an error");
        let unreached = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
        assert_eq!(unreached.score_permille, ONE_FAILURE);
    }
}

#[tokio::test(start_paused = true)]
async fn bug_a_pin_goes_first_as_soon_as_the_computer_is_online_again() {
    let policy =
        PacerPolicy { burst: 9, backoff_ceiling: Duration::from_hours(1), ..ONE_AT_A_TIME };
    let harness = harness_with(&[], policy);
    let pool = pinned_a_beside_b(&harness);
    harness.connector.refused_urls.lock().extend([ENDPOINT_A.to_owned(), ENDPOINT_B.to_owned()]);
    for _ in 0..20u8 {
        harness.connector.clock.advance(Duration::from_hours(1));
        pool.call("head", rotate, echo).await.expect_err("the machine is offline");
    }
    harness.connector.refused_urls.lock().clear();
    harness.connector.clock.advance(policy.backoff_floor);
    assert_eq!(pool.call("head", rotate, echo).await.expect("both are back"), ENDPOINT_A);
}

#[tokio::test(start_paused = true)]
async fn a_rate_limited_endpoint_is_not_forgiven_with_one_that_is_down() {
    let policy =
        PacerPolicy { backoff_ceiling: Duration::from_hours(1), ..PacerPolicy::UNTHROTTLED };
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], policy);
    harness.connector.refused_urls.lock().push(ENDPOINT_A.to_owned());
    let limit =
        async |_| Err::<String, _>(NetError::rate_limited(&EndpointLabel::from_url(ENDPOINT_B)));
    for url in [ENDPOINT_B; 20].into_iter().chain([ENDPOINT_A, ENDPOINT_B]) {
        harness.connector.clock.advance(Duration::from_hours(1));
        harness.pool.call_at(url, "head", rotate, limit).await.expect_err("neither one answers");
    }
    harness.connector.clock.advance(policy.backoff_floor);
    harness.pool.call_at(ENDPOINT_B, "head", rotate, echo).await.expect_err("b still backs off");
}

#[tokio::test(start_paused = true)]
async fn bug_a_pin_goes_first_again_as_soon_as_its_pause_is_over() {
    let harness = harness_with(&[], backing_off_for(Duration::from_secs(5)));
    let pool = pinned_a_beside_b(&harness);
    let is_pin_down = AtomicBool::new(true);
    let ask = async |connection: Arc<FakeConnection>| {
        if connection.url == ENDPOINT_A && is_pin_down.load(Ordering::SeqCst) {
            Err(refused())
        } else {
            Ok(connection.url.clone())
        }
    };
    for _ in 0..2u8 {
        assert_eq!(pool.call("head", rotate, ask).await.expect("b answers"), ENDPOINT_B);
        harness.connector.clock.advance(Duration::from_secs(5));
    }
    assert_eq!(harness.health().entry(pool.chain(), ENDPOINT_A).score_permille, TWO_FAILURES);

    is_pin_down.store(false, Ordering::SeqCst);
    assert_eq!(pool.call("head", rotate, ask).await.expect("the pin is back"), ENDPOINT_A);
    is_pin_down.store(true, Ordering::SeqCst);
    let asked = AtomicU32::new(0);
    for _ in 0..3u8 {
        let answered = pool.call("head", rotate, async |connection: Arc<FakeConnection>| {
            if connection.url == ENDPOINT_A {
                asked.fetch_add(1, Ordering::SeqCst);
            }
            ask(connection).await
        });
        assert_eq!(answered.await.expect("b answers"), ENDPOINT_B);
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1, "a pin that is resting is passed over");
}

#[tokio::test(start_paused = true)]
async fn bug_requests_that_fail_together_count_as_one_failure() {
    let policy = PacerPolicy { max_concurrent: 4, burst: 9, ..PacerPolicy::UNTHROTTLED };
    let harness = harness_with(&[ENDPOINT_A], policy);
    for _ in 0..9u8 {
        harness.health().record_success(&harness.pool.endpoints()[0], Duration::from_millis(10));
    }
    let started = Barrier::new(3);
    let fail_together = || {
        harness.pool.call("head", rotate, async |_connection| {
            started.wait().await;
            harness.connector.clock.advance(Duration::from_millis(5));
            Err::<(), _>(refused())
        })
    };
    for failed in join_all([fail_together(), fail_together(), fail_together()]).await {
        failed.expect_err("the endpoint is down");
    }
    let entry = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
    assert_eq!(entry.score_permille, 692, "nine answers and one failure");
}

#[tokio::test(start_paused = true)]
async fn bug_a_rate_limit_pauses_an_endpoint_and_leaves_its_health_alone() {
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], backing_off_for(Duration::from_secs(5)));
    let before = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
    let asked = AtomicU32::new(0);
    for _ in 0..2u8 {
        let answered =
            harness.pool.call("head", rotate, async |connection: Arc<FakeConnection>| {
                if connection.url == ENDPOINT_A {
                    asked.fetch_add(1, Ordering::SeqCst);
                    return Err(NetError::rate_limited(&EndpointLabel::from_url(ENDPOINT_A)));
                }
                Ok(connection.url.clone())
            });
        assert_eq!(answered.await.expect("b answers"), ENDPOINT_B);
    }
    assert_eq!(asked.load(Ordering::SeqCst), 1, "it is left alone for its pause");
    assert_eq!(harness.health().entry(harness.pool.chain(), ENDPOINT_A), before);
}

#[tokio::test(start_paused = true)]
async fn bug_a_burst_stays_on_one_endpoint() {
    let harness = harness_with(&[ENDPOINT_A, ENDPOINT_B], ONE_AT_A_TIME);
    assert_eq!(harness.pool.call("head", rotate, echo).await.expect("a answers"), ENDPOINT_A);
    let (answered, ()) = tokio::join!(
        harness.pool.call("head", rotate, echo),
        advance_while_asleep(&harness, Duration::from_millis(200)),
    );
    assert_eq!(answered.expect("a has a token again"), ENDPOINT_A);
    assert_eq!(*harness.connector.connects.lock(), vec![ENDPOINT_A.to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn the_first_endpoint_goes_ahead_of_a_pin() {
    let harness = harness(&[]);
    let standing = |endpoint: &Endpoint| {
        if endpoint.url() == ENDPOINT_B { Standing::First } else { Standing::Preferred }
    };
    let pool = pinned_a_beside_b(&harness);
    let answered = pool.call_ranked("head", rotate, standing, echo).await.expect("b answers");
    assert_eq!(answered, ENDPOINT_B);
}

const NEXT_DIAL_DELAY: Duration = Duration::from_secs(2);

/// Shorter than the ten seconds the pool gives a dial.
const WHILE_THE_FIRST_IS_SILENT: Duration = Duration::from_secs(9);

fn overlapping_with(urls: &[&str], pacing: PacerPolicy) -> Harness {
    let mut harness = harness_with(urls, pacing);
    overlap_dials(&mut harness.pool, NEXT_DIAL_DELAY);
    harness
}

fn overlapping(urls: &[&str]) -> Harness {
    overlapping_with(urls, PacerPolicy::UNTHROTTLED)
}

#[tokio::test(start_paused = true)]
async fn a_silent_shipped_server_holds_a_read_up_only_until_the_next_dial() {
    for is_dial_silent in [true, false] {
        let harness = overlapping(&[ENDPOINT_A, ENDPOINT_B]);
        let connector = &harness.connector;
        let silent = if is_dial_silent {
            &connector.silent_connect_urls
        } else {
            &connector.silent_identity_urls
        };
        silent.lock().push(ENDPOINT_A.to_owned());

        let asked = harness.pool.call("head", rotate, echo);
        let answered = timeout(NEXT_DIAL_DELAY + Duration::from_millis(10), asked).await;
        assert_eq!(answered.expect("b is dialed too").expect("b answers"), ENDPOINT_B);
        let first = harness.health().entry(harness.pool.chain(), ENDPOINT_A);
        assert_eq!((first.class, first.score_permille), (HealthClass::Degraded, ONE_FAILURE));

        connector.connects.lock().clear();
        assert_eq!(harness.pool.call("head", rotate, echo).await.expect("b answers"), ENDPOINT_B);
        assert_eq!(*connector.connects.lock(), Vec::<String>::new(), "b goes first now");
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_server_is_blamed_only_after_its_whole_delay() {
    for (last_connects_in, score) in
        [(Duration::ZERO, UNTRIED), (NEXT_DIAL_DELAY + Duration::from_millis(100), ONE_FAILURE)]
    {
        let harness = overlapping(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C]);
        let connector = &harness.connector;
        let first_fails_in = NEXT_DIAL_DELAY + Duration::from_millis(500);
        connector.connect_delays.lock().extend([
            (ENDPOINT_A.to_owned(), first_fails_in),
            (ENDPOINT_C.to_owned(), last_connects_in),
        ]);
        connector.refused_urls.lock().push(ENDPOINT_A.to_owned());
        connector.silent_connect_urls.lock().push(ENDPOINT_B.to_owned());

        let answered = harness.pool.call("head", rotate, echo).await;
        assert_eq!(answered.expect("c answers"), ENDPOINT_C);
        let silent = harness.health().entry(harness.pool.chain(), ENDPOINT_B);
        assert_eq!(silent.score_permille, score, "{last_connects_in:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_dial_leaves_alone_a_server_that_another_read_has_connected_to() {
    let harness = overlapping(&[ENDPOINT_A, ENDPOINT_B]);
    let connector = &harness.connector;
    connector.connect_delays.lock().insert(ENDPOINT_A.to_owned(), Duration::from_secs(1));
    let second_read = async {
        sleep(Duration::from_millis(500)).await;
        connector.silent_connect_urls.lock().push(ENDPOINT_A.to_owned());
        harness.pool.call("head", rotate, echo).await
    };

    let (first, second) = tokio::join!(harness.pool.call("head", rotate, echo), second_read);

    assert_eq!(first.expect("a answers"), ENDPOINT_A);
    assert_eq!(second.expect("b answers"), ENDPOINT_B);
    assert_eq!(harness.health().entry(harness.pool.chain(), ENDPOINT_A).score_permille, ONE_ANSWER);
    let again = harness.pool.call_at(ENDPOINT_A, "head", rotate, echo).await;
    assert_eq!(again.expect("a is still connected"), ENDPOINT_A);
    assert_eq!(*connector.connects.lock(), [ENDPOINT_A, ENDPOINT_A, ENDPOINT_B]);
}

#[tokio::test(start_paused = true)]
async fn a_server_that_connects_within_the_delay_is_the_only_one_dialed() {
    let harness = overlapping(&[ENDPOINT_A, ENDPOINT_B]);
    let delay = Duration::from_millis(1_900);
    harness.connector.connect_delays.lock().insert(ENDPOINT_A.to_owned(), delay);

    let answered = harness
        .pool
        .call("head", rotate, async |connection| {
            sleep(NEXT_DIAL_DELAY * 2).await;
            Ok(connection.url.clone())
        })
        .await;

    assert_eq!(answered.expect("a answers"), ENDPOINT_A);
    assert_eq!(*harness.connector.connects.lock(), [ENDPOINT_A]);
}

#[tokio::test(start_paused = true)]
async fn an_endpoint_the_user_set_up_is_waited_for_and_no_other_is_dialed() {
    for origin in [EndpointOrigin::Pinned, EndpointOrigin::User] {
        let harness = harness(&[]);
        let own = endpoint(ENDPOINT_A).expect("a canonical url").with_origin(origin);
        let shipped = endpoint(ENDPOINT_B).expect("a canonical url");
        let mut pool = harness.pool_over(vec![own, shipped]);
        overlap_dials(&mut pool, NEXT_DIAL_DELAY);
        let delay = Duration::from_secs(3);
        harness.connector.connect_delays.lock().insert(ENDPOINT_A.to_owned(), delay);

        let answered = pool.call("head", rotate, echo).await;
        assert_eq!(answered.expect("a answers"), ENDPOINT_A, "{origin:?}");
        assert_eq!(*harness.connector.connects.lock(), [ENDPOINT_A], "{origin:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_dial_that_fails_beside_an_open_one_brings_in_no_fallback_or_endpoint_of_the_user() {
    for origin in [EndpointOrigin::Default, EndpointOrigin::User] {
        let harness = harness(&[]);
        let last = endpoint(ENDPOINT_C).expect("a canonical url").with_origin(origin);
        harness.health().record_failure(&last, &refused());
        let shipped = [ENDPOINT_A, ENDPOINT_B].map(|url| endpoint(url).expect("a canonical url"));
        let mut pool = harness.pool_over(shipped.into_iter().chain([last]).collect());
        overlap_dials(&mut pool, NEXT_DIAL_DELAY);
        harness.connector.silent_connect_urls.lock().push(ENDPOINT_A.to_owned());
        harness.connector.refused_urls.lock().push(ENDPOINT_B.to_owned());
        let standing = |endpoint: &Endpoint| {
            if endpoint.url() == ENDPOINT_C && origin == EndpointOrigin::Default {
                Standing::Fallback
            } else {
                Standing::Preferred
            }
        };

        let mut asked = pin!(pool.call_ranked("head", rotate, standing, echo));
        let early = timeout(WHILE_THE_FIRST_IS_SILENT, &mut asked).await;
        early.expect_err("a may still connect");
        assert_eq!(*harness.connector.connects.lock(), [ENDPOINT_A, ENDPOINT_B], "{origin:?}");
        assert_eq!(asked.await.expect("c answers"), ENDPOINT_C, "{origin:?}");
    }
}

/// Moves the fake clock along with tokio's for 40 seconds.
async fn keep_time(harness: &Harness) {
    const TICK: Duration = Duration::from_millis(100);
    for _ in 0..400u16 {
        sleep(TICK).await;
        harness.connector.clock.advance(TICK);
    }
}

#[tokio::test(start_paused = true)]
async fn a_dial_dropped_for_a_request_that_fails_starts_over_with_a_full_turn() {
    let policy = PacerPolicy { max_concurrent: 1, ..PacerPolicy::UNTHROTTLED };
    let harness = overlapping_with(&[ENDPOINT_A, ENDPOINT_B], policy);
    let slow = [ENDPOINT_A, ENDPOINT_B].map(|url| (url.to_owned(), Duration::from_secs(3)));
    harness.connector.connect_delays.lock().extend(slow);

    let asked = harness.pool.call("head", rotate, async |connection| {
        if connection.url == ENDPOINT_A {
            pending::<()>().await;
        }
        // With the three seconds of its dial, about all of a turn.
        sleep(Duration::from_secs(11)).await;
        Ok(connection.url.clone())
    });
    let (answered, ()) = tokio::join!(asked, keep_time(&harness));

    assert_eq!(answered.expect("b answers"), ENDPOINT_B);
    assert_eq!(*harness.connector.connects.lock(), [ENDPOINT_A, ENDPOINT_B, ENDPOINT_B]);
    let score = |url| harness.health().entry(harness.pool.chain(), url).score_permille;
    assert_eq!([score(ENDPOINT_A), score(ENDPOINT_B)], [ONE_FAILURE, ONE_ANSWER]);
}

#[tokio::test(start_paused = true)]
async fn a_broadcast_never_has_two_dials_open() {
    let harness = overlapping(&[ENDPOINT_A, ENDPOINT_B]);
    harness.connector.silent_connect_urls.lock().push(ENDPOINT_A.to_owned());

    let mut sent = pin!(harness.pool.broadcast_once("broadcast", rotate, echo));
    let early = timeout(WHILE_THE_FIRST_IS_SILENT, &mut sent).await;
    early.expect_err("a may still connect");
    assert_eq!(*harness.connector.connects.lock(), [ENDPOINT_A]);
    assert_eq!(sent.await.expect("b takes it"), ENDPOINT_B);
}

#[tokio::test(start_paused = true)]
async fn at_most_four_dials_are_open_and_servers_that_all_stay_silent_are_not_blamed() {
    let urls = [ENDPOINT_A, ENDPOINT_B, ENDPOINT_C, "https://d.example", "https://e.example"];
    let harness = overlapping(&urls);
    harness.connector.silent_connect_urls.lock().extend(urls.map(ToOwned::to_owned));

    let mut asked = pin!(harness.pool.call("head", rotate, echo));
    let early = timeout(WHILE_THE_FIRST_IS_SILENT, &mut asked).await;
    early.expect_err("a may still connect");
    assert_eq!(*harness.connector.connects.lock(), urls[..4]);

    asked.await.expect_err("the machine is offline");
    assert_eq!(*harness.connector.connects.lock(), urls);
    for url in urls {
        let entry = harness.health().entry(harness.pool.chain(), url);
        assert_eq!(entry.score_permille, UNTRIED, "{url}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_server_out_of_tokens_is_not_passed_over_while_another_is_dialed() {
    let harness = overlapping_with(&[ENDPOINT_A, ENDPOINT_B, ENDPOINT_C], ONE_AT_A_TIME);
    harness.health().record_success(&harness.pool.endpoints()[0], Duration::ZERO);
    harness.pool.call_at(ENDPOINT_B, "head", rotate, echo).await.expect("b spends its token");
    harness.connector.silent_connect_urls.lock().push(ENDPOINT_A.to_owned());

    let asked = harness.pool.call("head", rotate, echo);
    let early = timeout(WHILE_THE_FIRST_IS_SILENT, asked).await;
    early.expect_err("a may still connect");
    assert_eq!(*harness.connector.connects.lock(), [ENDPOINT_B, ENDPOINT_A]);
}
