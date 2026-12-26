use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jelly_core::{
    ChainId, Clock, FailureKind, PinStore, ProxySetting, Transport,
    test_util::{FakeClock, MemoryPinStore},
};
use jelly_net::{
    Dialer, Endpoint, HttpClient, HttpRequest, NetError,
    test_util::{LoopbackHttp, read_head},
};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::common::{endpoint, loopback_server};

const TARGET_HOST: &str = "node.example";
const TARGET_PORT: u16 = 50002;

fn target() -> Endpoint {
    Endpoint::parse(
        ChainId::Bitcoin,
        Transport::ElectrumSsl,
        &format!("ssl://{TARGET_HOST}:{TARGET_PORT}"),
    )
    .expect("an electrum endpoint")
}

fn dialer(proxy: ProxySetting) -> Dialer {
    let pins: Arc<dyn PinStore> = Arc::new(MemoryPinStore::new());
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
    Dialer::pinned(pins, clock, ChainId::Bitcoin, Some(proxy), Duration::from_secs(5))
        .expect("a pinned dialer")
}

type Seen = Arc<Mutex<Vec<u8>>>;

async fn listener() -> io::Result<(SocketAddr, TcpListener)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    Ok((address, listener))
}

async fn take(stream: &mut TcpStream, seen: &Seen, count: usize) -> io::Result<Vec<u8>> {
    let mut buffer = vec![0u8; count];
    stream.read_exact(&mut buffer).await?;
    seen.lock().extend_from_slice(&buffer);
    Ok(buffer)
}

fn socks_proxy(listener: TcpListener, seen: Seen, reply: u8) -> JoinHandle<io::Result<()>> {
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        take(&mut stream, &seen, 3).await?;
        stream.write_all(&[0x05, 0x00]).await?;

        let head = take(&mut stream, &seen, 5).await?;
        take(&mut stream, &seen, usize::from(head[4]) + 2).await?;
        stream.write_all(&[0x05, reply, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await
    })
}

fn http_proxy(
    listener: TcpListener,
    seen: Seen,
    status: &'static str,
) -> JoinHandle<io::Result<()>> {
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let head = read_head(&mut stream).await?;
        seen.lock().extend_from_slice(head.as_bytes());
        stream.write_all(status.as_bytes()).await
    })
}

#[tokio::test]
async fn a_socks_proxy_is_handed_the_target_as_a_name() {
    let (address, listening) = listener().await.expect("a loopback port");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let proxy_task = socks_proxy(listening, Arc::clone(&seen), 0x00);

    let proxy = ProxySetting::Socks5h { url: format!("socks5h://{address}") };
    let error = dialer(proxy)
        .connect(&target())
        .await
        .expect_err("the fake proxy drops the socket before any tls");

    let bytes = seen.lock().clone();
    assert_eq!(bytes.get(..3), Some([0x05, 0x01, 0x00].as_slice()), "an unauthenticated greeting");
    // Version, CONNECT, reserved, domain name, name length.
    assert_eq!(bytes.get(3..8), Some([0x05, 0x01, 0x00, 0x03, 12].as_slice()));
    assert_eq!(bytes.get(8..20), Some(TARGET_HOST.as_bytes()));
    assert_eq!(bytes.get(20..22), Some(TARGET_PORT.to_be_bytes().as_slice()));
    assert!(matches!(error, NetError::Endpoint { .. }), "{error}");
    proxy_task.await.expect("the proxy task ran").expect("the proxy read the whole request");
}

#[tokio::test]
async fn a_socks_proxy_address_with_credentials_authenticates_with_them() {
    let (address, listening) = listener().await.expect("a loopback port");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    let proxy_task = tokio::spawn(async move {
        let (mut stream, _) = listening.accept().await?;
        take(&mut stream, &recorder, 3).await?;
        stream.write_all(&[0x05, 0x02]).await?;
        take(&mut stream, &recorder, 13).await?;
        stream.write_all(&[0x01, 0x00]).await
    });

    let proxy = ProxySetting::Socks5h { url: format!("socks5h://tor:circuit@{address}") };
    let _ = dialer(proxy)
        .connect(&target())
        .await
        .expect_err("the fake proxy drops the socket after authenticating");

    let bytes = seen.lock().clone();
    assert_eq!(bytes.get(..3), Some([0x05, 0x01, 0x02].as_slice()), "a password greeting");
    assert_eq!(bytes.get(3..5), Some([0x01, 3].as_slice()));
    assert_eq!(bytes.get(5..8), Some(b"tor".as_slice()));
    assert_eq!(bytes.get(8..9), Some([7].as_slice()));
    assert_eq!(bytes.get(9..16), Some(b"circuit".as_slice()));
    proxy_task.await.expect("the proxy task ran").expect("the proxy read the whole request");
}

#[tokio::test]
async fn an_http_proxy_is_asked_to_tunnel_to_the_target_by_name() {
    let (address, listening) = listener().await.expect("a loopback port");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let proxy_task =
        http_proxy(listening, Arc::clone(&seen), "HTTP/1.1 200 Connection established\r\n\r\n");

    let proxy = ProxySetting::Http { url: format!("http://{address}") };
    let _ = dialer(proxy)
        .connect(&target())
        .await
        .expect_err("the fake proxy drops the socket before any tls");

    let head = String::from_utf8(seen.lock().clone()).expect("an ascii request head");
    assert!(head.starts_with("CONNECT node.example:50002 HTTP/1.1\r\n"), "{head}");
    assert!(head.contains("Host: node.example:50002\r\n"), "{head}");
    assert!(head.ends_with("\r\n\r\n"), "{head}");
    proxy_task.await.expect("the proxy task ran").expect("the proxy read the whole request");
}

#[tokio::test]
async fn a_silent_proxy_runs_out_of_the_connect_budget() {
    let (address, listening) = listener().await.expect("a loopback port");
    let proxy_task = tokio::spawn(async move {
        let held = listening.accept().await;
        sleep(Duration::from_secs(30)).await;
        drop(held);
    });

    let pins: Arc<dyn PinStore> = Arc::new(MemoryPinStore::new());
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
    let proxy = ProxySetting::Socks5h { url: format!("socks5h://{address}") };
    let dialer =
        Dialer::pinned(pins, clock, ChainId::Bitcoin, Some(proxy), Duration::from_millis(150))
            .expect("a pinned dialer");

    let error = dialer.connect(&target()).await.expect_err("the proxy never answered the greeting");

    assert!(matches!(error, NetError::Timeout { .. }), "{error}");
    proxy_task.abort();
}

#[tokio::test]
async fn a_refused_tunnel_fails_rather_than_reaching_the_target_directly() {
    let (address, listening) = listener().await.expect("a loopback port");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let proxy_task = http_proxy(listening, Arc::clone(&seen), "HTTP/1.1 403 Forbidden\r\n\r\n");

    let proxy = ProxySetting::Http { url: format!("http://{address}") };
    let error = dialer(proxy).connect(&target()).await.expect_err("the proxy refused the tunnel");

    assert!(matches!(error, NetError::Protocol { .. }), "{error}");
    proxy_task.await.expect("the proxy task ran").expect("the proxy read the whole request");
}

fn socks_target_recorder(listener: TcpListener) -> JoinHandle<io::Result<(u8, Vec<u8>)>> {
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut greeting = [0u8; 2];
        stream.read_exact(&mut greeting).await?;
        let [_, method_count] = greeting;
        let mut methods = vec![0u8; usize::from(method_count)];
        stream.read_exact(&mut methods).await?;
        stream.write_all(&[0x05, 0x00]).await?;

        let mut head = [0u8; 4];
        stream.read_exact(&mut head).await?;
        let [_, _, _, address_type] = head;
        let width = match address_type {
            0x01 => 4,
            0x04 => 16,
            _ => {
                let mut length = [0u8; 1];
                stream.read_exact(&mut length).await?;
                let [name_length] = length;
                usize::from(name_length)
            }
        };
        let mut address = vec![0u8; width];
        stream.read_exact(&mut address).await?;
        Ok((address_type, address))
    })
}

#[tokio::test]
async fn a_socks5h_route_spelled_socks5_leaves_name_resolution_to_the_proxy() {
    let (address, listening) = listener().await.expect("a loopback port");
    let recorder = socks_target_recorder(listening);

    let proxy = ProxySetting::Socks5h { url: format!("socks5://{address}") };
    let http = HttpClient::new(Some(&proxy)).expect("the client builds");
    let endpoint = endpoint("https://localhost:8545").expect("a loopback endpoint");
    let sent = timeout(
        Duration::from_secs(10),
        http.send(&endpoint, "", HttpRequest::get(Duration::from_secs(5))),
    )
    .await;
    let refused = sent
        .expect("the request finished inside its budget")
        .expect_err("the proxy drops the tunnel unanswered");
    assert!(
        matches!(refused, NetError::Endpoint { kind: FailureKind::Connect, .. }),
        "{refused:?}"
    );

    let (address_type, target) = timeout(Duration::from_secs(5), recorder)
        .await
        .expect("the proxy saw a connect request")
        .expect("the proxy task ran")
        .expect("the proxy read the whole request");
    assert_eq!(
        (address_type, target.as_slice()),
        (0x03, b"localhost".as_slice()),
        "the target reached the proxy as an address resolved on this machine"
    );
}

#[tokio::test]
async fn an_http_proxy_is_asked_for_an_ipv6_target_in_brackets() {
    let (address, listening) = listener().await.expect("a loopback port");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let proxy_task =
        http_proxy(listening, Arc::clone(&seen), "HTTP/1.1 200 Connection established\r\n\r\n");

    let target =
        Endpoint::parse(ChainId::Bitcoin, Transport::ElectrumSsl, "ssl://[2001:db8::1]:50002")
            .expect("an ipv6 electrum endpoint");
    let proxy = ProxySetting::Http { url: format!("http://{address}") };
    let _ = dialer(proxy)
        .connect(&target)
        .await
        .expect_err("the fake proxy drops the socket before any tls");

    let head = String::from_utf8(seen.lock().clone()).expect("an ascii request head");
    assert!(head.starts_with("CONNECT [2001:db8::1]:50002 HTTP/1.1\r\n"), "{head}");
    assert!(head.contains("Host: [2001:db8::1]:50002\r\n"), "{head}");
    proxy_task.await.expect("the proxy task ran").expect("the proxy read the whole request");
}

#[tokio::test]
async fn a_socks_proxy_address_without_a_scheme_reaches_the_proxy_from_a_raw_socket() {
    let (address, listening) = listener().await.expect("a loopback port");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let proxy_task = socks_proxy(listening, Arc::clone(&seen), 0x00);

    let proxy = ProxySetting::Socks5h { url: address.to_string() };
    HttpClient::new(Some(&proxy)).expect("the shared http client takes the address");
    let error = dialer(proxy)
        .connect(&target())
        .await
        .expect_err("the fake proxy drops the socket before any tls");
    proxy_task.abort();

    let bytes = seen.lock().clone();
    assert_eq!(
        bytes.get(..3),
        Some([0x05, 0x01, 0x00].as_slice()),
        "the raw socket should greet the socks proxy the http client uses, but it never \
         reached it and failed with: {error}"
    );
}

#[tokio::test]
async fn the_raw_socket_dialer_never_sends_an_https_proxy_its_credentials_in_plaintext() {
    let (address, listening) = listener().await.expect("a loopback port");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    let proxy_task = tokio::spawn(async move {
        let (mut stream, _) = listening.accept().await?;
        let mut chunk = [0u8; 1024];
        loop {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Ok::<(), io::Error>(());
            }
            let is_done = {
                let mut recorded = recorder.lock();
                recorded.extend_from_slice(&chunk[..read]);
                recorded.first() != Some(&b'C') || recorded.ends_with(b"\r\n\r\n")
            };
            if is_done {
                return Ok(());
            }
        }
    });

    let proxy = ProxySetting::Http { url: format!("https://user:secret@{address}") };
    HttpClient::new(Some(&proxy)).expect("the shared http client takes an https proxy");
    let _ = dialer(proxy).connect(&target()).await.expect_err("the fake proxy closes the socket");
    proxy_task.abort();

    let sent = String::from_utf8_lossy(&seen.lock()).into_owned();
    assert!(
        !sent.contains("dXNlcjpzZWNyZXQ=") && !sent.starts_with("CONNECT "),
        "an https proxy should only ever see a tls handshake, but the tunnel request and \
         the proxy credentials crossed the wire in plaintext: {sent:?}"
    );
}

#[tokio::test]
async fn an_http_proxy_with_an_unusable_scheme_is_never_bypassed_by_the_http_client() {
    let (target_address, target) = listener().await.expect("a loopback port");
    let (proxy_address, proxy_task) =
        loopback_server(async |stream| drop(stream)).await.expect("a loopback proxy");
    let is_target_reached = Arc::new(AtomicBool::new(false));
    let target_task = tokio::spawn({
        let is_target_reached = Arc::clone(&is_target_reached);
        async move {
            let (mut stream, _) = target.accept().await?;
            is_target_reached.store(true, Ordering::SeqCst);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                .await
        }
    });

    let proxy = ProxySetting::Http { url: format!("htpp://{proxy_address}") };
    let endpoint = endpoint(&format!("http://{target_address}")).expect("a loopback endpoint");
    if let Ok(http) = HttpClient::new(Some(&proxy)) {
        let request = http.send(&endpoint, "", HttpRequest::get(Duration::from_secs(5)));
        let _ = timeout(Duration::from_secs(10), request).await;
    }
    target_task.abort();
    proxy_task.abort();

    assert!(
        !is_target_reached.load(Ordering::SeqCst),
        "with a proxy configured, the request should go through it or fail, but it went \
         straight to the endpoint"
    );
}

#[tokio::test]
async fn an_http_proxy_address_with_credentials_authenticates_with_them() {
    let (address, listening) = listener().await.expect("a loopback port");
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let proxy_task = http_proxy(
        listening,
        Arc::clone(&seen),
        "HTTP/1.1 407 Proxy Authentication Required\r\n\r\n",
    );

    let proxy = ProxySetting::Http { url: format!("http://user:secret@{address}") };
    let _ = dialer(proxy).connect(&target()).await.expect_err("the fake proxy refuses the tunnel");

    let head = String::from_utf8(seen.lock().clone()).expect("an ascii request head");
    let has_credentials =
        head.lines().filter_map(|line| line.split_once(':')).any(|(name, value)| {
            name.eq_ignore_ascii_case("proxy-authorization")
                && value.trim() == "Basic dXNlcjpzZWNyZXQ="
        });
    assert!(has_credentials, "{head}");
    proxy_task.await.expect("the proxy task ran").expect("the proxy read the whole request");
}

#[tokio::test]
async fn bug_a_socks_proxy_whose_host_is_not_ascii_is_never_bypassed_by_the_http_client() {
    let target =
        LoopbackHttp::start(|_| ("200 OK", String::new())).await.expect("a loopback server");
    let endpoint = endpoint(target.url()).expect("a loopback endpoint");

    // The zero width space a web page can leave in copied text.
    let proxy = ProxySetting::Socks5h { url: "socks5h://127.0.0.1\u{200b}:9050".to_owned() };
    if let Ok(http) = HttpClient::new(Some(&proxy)) {
        let _ = http.send(&endpoint, "", HttpRequest::get(Duration::from_secs(5))).await;
    }

    assert!(
        target.requests().is_empty(),
        "with a proxy configured, the request should go through it or fail, but it went \
         straight to the endpoint"
    );
}

#[tokio::test]
async fn bug_a_target_the_socks_proxy_cannot_reach_is_a_connect_failure() {
    let (address, listening) = listener().await.expect("a loopback port");
    // RFC 1928, section 6: 0x04 is host unreachable.
    let proxy_task = socks_proxy(listening, Seen::default(), 0x04);

    let proxy = ProxySetting::Socks5h { url: format!("socks5h://{address}") };
    let error = dialer(proxy).connect(&target()).await.expect_err("the target is unreachable");
    proxy_task.await.expect("the proxy task ran").expect("the proxy read the whole request");

    assert_eq!(
        error.kind(),
        FailureKind::Connect,
        "no connection was made, so nothing can have been sent: {error}"
    );
}
