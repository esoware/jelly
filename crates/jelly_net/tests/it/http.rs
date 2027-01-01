use std::future::pending;
use std::io;
use std::slice::from_ref;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use jelly_core::{ChainId, FailureKind, ProxySetting, Transport, test_util::FakeClock};
use jelly_net::{
    HttpClient, HttpEndpoint, HttpRequest, JsonRpcBatch, JsonRpcRequest, NetError, Outcome,
    RetryAfter, UrlRejection,
    test_util::{LoopbackHttp, direct_network, http_pool, read_head},
};
use parking_lot::Mutex;
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::common::{endpoint, loopback_server};

const REMOTE: &str = "plaintext-node.example";

type Lines = Arc<Mutex<Vec<String>>>;

async fn serve(mut stream: TcpStream, lines: Lines) {
    loop {
        let Ok(head) = read_head(&mut stream).await else { return };
        let line = head.lines().next().expect("a request line").to_owned();
        let reply = if line.contains(REMOTE) {
            "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok".to_owned()
        } else {
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{REMOTE}/rpc\r\n\
                 content-length: 0\r\n\r\n"
            )
        };
        lines.lock().push(line);
        if stream.write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
}

#[tokio::test]
async fn a_redirect_to_a_plaintext_remote_host_is_not_followed() {
    let refused = endpoint(&format!("http://{REMOTE}"))
        .expect_err("plaintext to a remote host needs permission");
    assert!(
        matches!(refused, NetError::InvalidUrl { reason: UrlRejection::PlaintextNotAllowed }),
        "{refused:?}"
    );

    let lines: Lines = Arc::new(Mutex::new(Vec::new()));
    let (address, server) = loopback_server({
        let lines = Arc::clone(&lines);
        move |stream| serve(stream, Arc::clone(&lines))
    })
    .await
    .expect("a loopback proxy");
    let proxy = ProxySetting::Http { url: format!("http://{address}") };
    let http = HttpClient::new(Some(&proxy)).expect("the client builds");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");

    let sent = timeout(
        Duration::from_secs(10),
        http.send(&endpoint, "", HttpRequest::get().with_timeout(Duration::from_secs(5))),
    )
    .await;
    server.abort();
    let response = sent.expect("inside its budget").expect("the 307 comes back");
    assert_eq!(response.status(), 307);

    let seen = lines.lock().clone();
    assert!(
        seen.iter().all(|line| !line.contains(REMOTE)),
        "the client sent a plaintext request to a host the policy refuses: {seen:?}"
    );
}

#[tokio::test]
async fn a_503_keeps_the_wait_it_names_without_being_a_rate_limit() {
    let (address, server) = loopback_server(async |mut stream| {
        read_head(&mut stream).await?;
        stream
            .write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nretry-after: 120\r\ncontent-length: 0\r\n\r\n",
            )
            .await
    })
    .await
    .expect("a loopback server");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");
    let http = HttpClient::new(None).expect("the client builds");

    let sent = http.send(&endpoint, "", HttpRequest::get()).await;
    server.abort();
    let refused = sent.expect("an answer").into_body().expect_err("a 503 is no success");

    assert_eq!(refused.kind(), FailureKind::Unavailable);
    assert_eq!(refused.retry_after(), Some(RetryAfter::After(Duration::from_secs(120))));
}

#[tokio::test]
async fn a_connection_the_server_gave_up_on_is_replaced() {
    let connections = Arc::new(AtomicU32::new(0));
    let (address, server) = loopback_server({
        let connections = Arc::clone(&connections);
        move |mut stream| {
            connections.fetch_add(1, Ordering::SeqCst);
            async move {
                read_head(&mut stream).await?;
                stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await?;
                read_head(&mut stream).await?;
                pending::<io::Result<()>>().await
            }
        }
    })
    .await
    .expect("a loopback server");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");
    let http = HttpClient::new(None).expect("the client builds");
    let ask = async |budget: Duration| {
        http.send(&endpoint, "", HttpRequest::get().with_timeout(budget)).await
    };

    ask(Duration::from_secs(5)).await.expect("the first answer");
    let ignored = ask(Duration::from_millis(200)).await.expect_err("the server went silent");
    assert_eq!(ignored.kind(), FailureKind::Timeout);
    assert_eq!(connections.load(Ordering::SeqCst), 1, "the connection was reused");
    ask(Duration::from_secs(5)).await.expect("a new connection answers");
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn a_rebuild_starts_on_new_connections() {
    let connections = Arc::new(AtomicU32::new(0));
    let (address, server) = loopback_server({
        let connections = Arc::clone(&connections);
        move |mut stream| {
            connections.fetch_add(1, Ordering::SeqCst);
            async move {
                while read_head(&mut stream).await.is_ok() {
                    let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    if stream.write_all(answer).await.is_err() {
                        break;
                    }
                }
            }
        }
    })
    .await
    .expect("a loopback server");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");
    let network = direct_network(&[]);
    let ask = async || {
        let http = network.http();
        http.send(&endpoint, "", HttpRequest::get()).await.expect("the server answers");
        connections.load(Ordering::SeqCst)
    };

    assert_eq!(ask().await, 1);
    assert_eq!(ask().await, 1, "the connection was reused");
    network.with_proxy(None).await.expect("a route");
    assert_eq!(ask().await, 2, "a connection from before a sleep can be dead");
    server.abort();
}

#[tokio::test]
async fn bug_a_connection_cut_in_the_middle_of_an_answer_is_dropped_and_not_unreadable() {
    let (address, server) = loopback_server(async |mut stream| {
        read_head(&mut stream).await?;
        stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nten bytes.").await
    })
    .await
    .expect("a loopback server");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");
    let http = HttpClient::new(None).expect("the client builds");

    let cut = http.send(&endpoint, "", HttpRequest::get()).await;
    server.abort();
    assert_eq!(cut.expect_err("half an answer").kind(), FailureKind::Transport);
}

/// The statuses are the ones Pocket Network's API documents for each code.
#[tokio::test]
async fn a_json_rpc_error_keeps_its_code_and_message_under_any_http_status() {
    let error = |code: i64, message: &str| {
        format!(r#"{{"jsonrpc":"2.0","id":1,"error":{{"code":{code},"message":"{message}"}}}}"#)
    };
    for (status, code, message) in [
        ("500 Internal Server Error", -32000, "nonce too low"),
        ("500 Internal Server Error", -32000, "already known"),
        ("400 Bad Request", 3, "execution reverted"),
        ("404 Not Found", -32601, "the method does not exist"),
    ] {
        for (single, batched) in answers(status, &error(code, message)).await {
            let is_kept = matches!(single, NetError::Rpc { code: found, message: ref text, .. }
                if found == code && text == message);
            assert!(is_kept, "{status}, batched {batched}: {single}");
        }
    }
    for (refused, batched) in
        answers("429 Too Many Requests", &error(-32097, "too many requests")).await
    {
        assert!(matches!(refused, NetError::RateLimited { .. }), "batched {batched}: {refused}");
    }
    for body in ["<html>bad gateway</html>", r#"{"error":"bad gateway"}"#, ""] {
        for (refused, batched) in answers("502 Bad Gateway", body).await {
            assert!(
                matches!(refused, NetError::Status { status: 502, .. }),
                "{body}, batched {batched}: {refused}"
            );
        }
    }
}

/// Sentio's answer to a log query that is too wide, and JSON-RPC's to a caller that asks too often.
#[tokio::test]
async fn a_429_keeps_the_reason_its_body_gives() {
    for (body, reason) in [
        (r#"{"code":8,"message":"up to 100 blocks","details":[]}"#, Some("up to 100 blocks")),
        (r#"{"id":1,"error":{"code":-32097,"message":"slow down"}}"#, Some("slow down")),
        ("<html>slow down</html>", None),
        ("", None),
    ] {
        for (refused, batched) in answers("429 Too Many Requests", body).await {
            assert_eq!(refused.kind(), FailureKind::RateLimited, "{body}, batched {batched}");
            assert!(refused.to_string().ends_with("rate limited"), "{refused}");
            let NetError::RateLimited { message, .. } = refused else { panic!("{refused}") };
            assert_eq!(message.as_deref(), reason, "{body}, batched {batched}");
        }
    }
}

/// Both to a single request and to a batch.
async fn answers(status: &'static str, body: &str) -> [(NetError, bool); 2] {
    let body = body.to_owned();
    let service = LoopbackHttp::start(move |_| (status, body.clone())).await.expect("a loopback");
    let pool = http_pool(
        ChainId::Ethereum,
        Transport::HttpJsonrpc,
        Arc::new(FakeClock::default()),
        &[service.url()],
    );
    let budget = Duration::from_secs(5);
    let request = JsonRpcRequest::new(1, "eth_chainId", &[(); 0]).expect("a request");
    let batch = JsonRpcBatch::new(from_ref(&request));
    let connection = pool
        .call("connect", |_| Outcome::Rotate, async |connection: Arc<HttpEndpoint>| Ok(connection))
        .await
        .expect("a connection sends nothing yet");
    let single = connection.rpc::<u64>(&request, budget).await.expect_err("a refusal");
    let batched = connection.rpc_batch(&batch, budget).await.expect_err("a refusal");
    [(single, false), (batched, true)]
}

const ENDLESS_CHUNK_BYTES: usize = 65_536;

async fn endless_body(mut stream: TcpStream) -> io::Result<()> {
    read_head(&mut stream).await?;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n")
        .await?;
    let chunk = format!("{ENDLESS_CHUNK_BYTES:x}\r\n{}\r\n", "a".repeat(ENDLESS_CHUNK_BYTES));
    loop {
        stream.write_all(chunk.as_bytes()).await?;
    }
}

#[tokio::test]
async fn a_request_without_its_own_cap_still_refuses_an_endless_body() {
    let (address, server) = loopback_server(endless_body).await.expect("a loopback server");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");
    let http = HttpClient::new(None).expect("the client builds");

    let sent = http.send(&endpoint, "", HttpRequest::get()).await;
    server.abort();

    assert!(
        matches!(sent, Err(NetError::TooLarge { .. })),
        "{:?}",
        sent.map(|response| response.status())
    );
}

#[tokio::test]
async fn a_body_that_says_it_is_over_the_cap_is_refused_before_it_arrives() {
    let (address, server) = loopback_server(async |mut stream| {
        read_head(&mut stream).await?;
        stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 11\r\n\r\n").await?;
        pending::<io::Result<()>>().await
    })
    .await
    .expect("a loopback server");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");
    let http = HttpClient::new(None).expect("the client builds");

    let sent = http.send(&endpoint, "", HttpRequest::get().with_max_bytes(10)).await;
    server.abort();

    assert!(matches!(sent, Err(NetError::TooLarge { max_bytes: 10, .. })), "{sent:?}");
}

const DECODED_BYTES: usize = 16_384;

/// Decodes to `DECODED_BYTES` bytes of `a`.
const GZIPPED: &[u8] = include_bytes!("../fixtures/sixteen_kib_of_a.gz");

async fn gzip_body(mut stream: TcpStream) -> io::Result<()> {
    read_head(&mut stream).await?;
    let reply = format!(
        "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        GZIPPED.len()
    );
    stream.write_all(reply.as_bytes()).await?;
    stream.write_all(GZIPPED).await
}

#[tokio::test]
async fn a_gzip_body_is_decoded_and_capped_at_its_decoded_size() {
    let (address, server) = loopback_server(gzip_body).await.expect("a loopback server");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");
    let http = HttpClient::new(None).expect("the client builds");

    let refused =
        http.send(&endpoint, "", HttpRequest::get().with_max_bytes(DECODED_BYTES - 1)).await;
    let fitting = http.send(&endpoint, "", HttpRequest::get().with_max_bytes(DECODED_BYTES)).await;
    server.abort();

    assert!(matches!(refused, Err(NetError::TooLarge { .. })), "{refused:?}");
    let body =
        fitting.expect("a body exactly at the cap is read").into_bytes().expect("a success status");
    assert_eq!(body, vec![b'a'; DECODED_BYTES]);
}
