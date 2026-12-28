use std::time::Duration;

use jelly_core::{ChainError, ChainId, Transport};
use jelly_net::{Endpoint, EndpointOrigin, HttpRequest};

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
        assert!(!format!("{:?}", endpoint.label()).contains(SECRET));
        assert!(!format!("{endpoint:?}").contains(SECRET), "{endpoint:?}");
    }
}

#[test]
fn a_request_names_its_headers_and_never_their_values() {
    let headers = [("TRON-PRO-API-KEY", SECRET)];
    let body = format!(r#"{{"api_key":"{SECRET}"}}"#);
    let request =
        HttpRequest::post_json(&body).with_timeout(Duration::from_secs(5)).with_headers(&headers);

    let rendered = format!("{request:?}");
    assert!(rendered.contains("TRON-PRO-API-KEY"), "{rendered}");
    assert!(!rendered.contains(SECRET), "{rendered}");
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
