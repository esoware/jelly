use std::io;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{ChainError, ChainId, Clock, FailureKind, Transport, test_util::FakeClock};
use jelly_net::{
    Endpoint, EndpointOrigin, HealthClass, HealthTracker, HttpRequest, NetError, ProbeReport,
};

use crate::common::{harness, refused_handshake, rotate};

const SECRET: &str = "SECRET";
const KEYED: &str = "https://rpc.example/v1?api_key=SECRET";
const AUTHED: &str = "https://user:SECRET@rpc.example/v1";

fn keyed(url: &str) -> Endpoint {
    Endpoint::parse(ChainId::Ethereum, Transport::HttpJsonrpc, url)
        .expect("a canonical url")
        .with_origin(EndpointOrigin::User)
}

#[test]
fn a_label_keeps_the_host_and_drops_everything_else() {
    for url in [KEYED, AUTHED] {
        let endpoint = keyed(url);
        assert!(endpoint.url().contains(SECRET), "the canonical url is the identity");
        assert_eq!(endpoint.label().to_string(), "https://rpc.example");
        assert!(!endpoint.label().to_string().contains(SECRET));
        assert!(!endpoint.to_string().contains(SECRET));
        assert!(!format!("{:?}", endpoint.label()).contains(SECRET));
        assert!(!format!("{endpoint:?}").contains(SECRET), "{endpoint:?}");
    }
}

#[test]
fn a_request_names_its_headers_and_never_their_values() {
    let headers = [("TRON-PRO-API-KEY", SECRET)];
    let body = format!(r#"{{"api_key":"{SECRET}"}}"#);
    let request = HttpRequest::post_json(&body, Duration::from_secs(5)).with_headers(&headers);

    let rendered = format!("{request:?}");
    assert!(rendered.contains("TRON-PRO-API-KEY"), "{rendered}");
    assert!(!rendered.contains(SECRET), "{rendered}");
}

#[test]
fn a_recorded_failure_carries_no_key() {
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
    let tracker = HealthTracker::new(clock);
    let endpoint = keyed(KEYED);

    for _ in 0..3u8 {
        tracker.record_failure(
            &endpoint,
            &NetError::endpoint(
                endpoint.label(),
                FailureKind::Connect,
                io::Error::other("refused"),
            ),
        );
    }

    let health = tracker.entry(ChainId::Ethereum, endpoint.url()).health;
    assert!(!health.last_error.unwrap_or_default().contains(SECRET));
    assert_eq!(tracker.entry(ChainId::Ethereum, endpoint.url()).class, HealthClass::Quarantined);
}

#[test]
fn every_failure_shape_renders_without_the_key() {
    let endpoint = keyed(KEYED);
    let label = endpoint.label().clone();
    let failures = [
        NetError::endpoint(&label, FailureKind::Tls, io::Error::other("handshake failed")),
        NetError::timed_out(&label, Duration::from_secs(15)),
        NetError::protocol(&label, "malformed"),
        NetError::Status { endpoint: label.clone(), status: 502 },
        NetError::RateLimited { endpoint: label.clone(), retry_after: None },
        NetError::Rpc { endpoint: label.clone(), code: -32000, message: "busy".to_owned() },
        NetError::WrongNetwork {
            endpoint: label.clone(),
            expected: "1".to_owned(),
            found: "56".to_owned(),
        },
        NetError::NoEndpoints { chain: ChainId::Ethereum },
        NetError::NoneReady { chain: ChainId::Ethereum, operation: "head" },
        NetError::AllFailed {
            chain: ChainId::Ethereum,
            operation: "head",
            attempts: Vec::new(),
            has_sent: false,
        },
    ];
    for failure in failures {
        let rendered = format!("{failure}{failure:?}");
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert!(!rendered.contains("api_key"), "{rendered}");
        let report = format!("{:?}", ProbeReport::from_failure(&label, &failure));
        assert!(!report.contains(SECRET), "{report}");
        assert!(!ChainError::from(failure).to_string().contains(SECRET));
    }
}

#[tokio::test(start_paused = true)]
async fn the_all_endpoints_failed_path_carries_no_key() {
    let harness = harness(&[]);
    let with_key = keyed(KEYED);
    let with_auth = keyed(AUTHED);
    harness
        .connector
        .refused_urls
        .lock()
        .extend([with_key.url().to_owned(), with_auth.url().to_owned()]);
    let pool = harness.pool_over(vec![with_key, with_auth]);

    let error = pool
        .call("head", rotate, async |connection| Ok(connection.url.clone()))
        .await
        .expect_err("both endpoints refuse");

    assert!(!error.to_string().contains(SECRET));
    for row in harness.health().snapshot(ChainId::Ethereum) {
        assert!(row.url.contains(SECRET), "the canonical url is the health key");
        assert!(!row.health.last_error.unwrap_or_default().contains(SECRET));
    }

    let chain_error = ChainError::from(error);
    let rendered = format!("{chain_error}{chain_error:?}");
    assert!(!rendered.contains(SECRET), "{rendered}");
    let ChainError::EndpointsDown { attempts, .. } = &chain_error else {
        panic!("expected endpoints down, got {chain_error}");
    };
    assert_eq!(attempts.len(), 2);
    for attempt in attempts {
        assert_eq!(attempt.endpoint.host(), "rpc.example");
        assert!(!attempt.message.contains(SECRET));
    }
}

#[tokio::test]
async fn bug_a_websocket_handshake_redirected_to_its_own_url_carries_no_key() {
    let moved = format!(
        "HTTP/1.1 301 Moved Permanently\r\nlocation: https://rpc.example/v3/{SECRET}/\r\n\
         content-length: 0\r\n\r\n"
    );
    let (_, refused) = refused_handshake(|address| format!("ws://{address}/v3/{SECRET}"), &moved)
        .await
        .expect("the handshake was read");

    let rendered = format!("{refused}{refused:?}");
    assert!(!rendered.contains(SECRET), "the error should leave the location out: {rendered}");
}
