use std::io;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{FailureKind, ProxySetting};
use jelly_net::{
    HttpClient, HttpRequest, NetError, RetryAfter, UrlRejection, test_util::read_head,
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
        http.send(&endpoint, "", HttpRequest::get(Duration::from_secs(5))),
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

    let sent = http.send(&endpoint, "", HttpRequest::get(Duration::from_secs(5))).await;
    server.abort();
    let refused = sent.expect("an answer").into_body().expect_err("a 503 is no success");

    assert_eq!(refused.kind(), FailureKind::Unavailable);
    assert_eq!(refused.retry_after(), Some(RetryAfter::After(Duration::from_secs(120))));
}

const CHUNK_BYTES: usize = 1024;

const CHUNKS: usize = 16;

async fn stream_body(mut stream: TcpStream) -> io::Result<()> {
    read_head(&mut stream).await?;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n")
        .await?;
    let chunk = format!("{CHUNK_BYTES:x}\r\n{}\r\n", "a".repeat(CHUNK_BYTES));
    for _ in 0..CHUNKS {
        stream.write_all(chunk.as_bytes()).await?;
        stream.flush().await?;
    }
    stream.write_all(b"0\r\n\r\n").await
}

#[tokio::test]
async fn a_response_body_that_streams_past_the_cap_is_refused() {
    let (address, server) = loopback_server(stream_body).await.expect("a loopback server");
    let endpoint = endpoint(&format!("http://{address}")).expect("a loopback endpoint");
    let http = HttpClient::new(None).expect("the client builds");
    let whole = CHUNK_BYTES * CHUNKS;
    let budget = Duration::from_secs(5);

    let refused =
        http.send(&endpoint, "", HttpRequest::get(budget).with_max_bytes(whole - 1)).await;
    let fitting = http.send(&endpoint, "", HttpRequest::get(budget).with_max_bytes(whole)).await;
    server.abort();

    assert!(matches!(refused, Err(NetError::TooLarge { .. })), "{refused:?}");
    let body =
        fitting.expect("a body exactly at the cap is read").into_bytes().expect("a success status");
    assert_eq!(body.len(), whole);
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

    let sent = http.send(&endpoint, "", HttpRequest::get(Duration::from_secs(30))).await;
    server.abort();

    assert!(
        matches!(sent, Err(NetError::TooLarge { .. })),
        "{:?}",
        sent.map(|response| response.status())
    );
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
    let budget = Duration::from_secs(5);

    let refused =
        http.send(&endpoint, "", HttpRequest::get(budget).with_max_bytes(DECODED_BYTES - 1)).await;
    let fitting =
        http.send(&endpoint, "", HttpRequest::get(budget).with_max_bytes(DECODED_BYTES)).await;
    server.abort();

    assert!(matches!(refused, Err(NetError::TooLarge { .. })), "{refused:?}");
    let body =
        fitting.expect("a body exactly at the cap is read").into_bytes().expect("a success status");
    assert_eq!(body, vec![b'a'; DECODED_BYTES]);
}
