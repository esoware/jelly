use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use jelly_core::{
    ChainId, EndpointLabel, FailureKind, PinStore, ProxySetting, Transport,
    test_util::{FakeClock, MemoryPinStore},
};
use jelly_net::{
    Dialer, Endpoint, HttpClient, HttpRequest, NetError, Network, test_util::read_head,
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
    Dialer::pinned(pins, ChainId::Bitcoin, Some(proxy), Duration::from_secs(5))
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
    let proxy = ProxySetting::Socks5h { url: format!("socks5h://{address}") };
    let dialer = Dialer::pinned(pins, ChainId::Bitcoin, Some(proxy), Duration::from_millis(150))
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
    let endpoint = endpoint("https://node.example:8545").expect("an endpoint");
    let sent = timeout(
        Duration::from_secs(10),
        http.send(&endpoint, "", HttpRequest::get().with_timeout(Duration::from_secs(5))),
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
        (0x03, b"node.example".as_slice()),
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
async fn the_raw_socket_dialer_never_sends_an_https_proxy_its_credentials_in_plaintext() {
    let (address, listening) = listener().await.expect("a loopback port");
    let proxy_task = tokio::spawn(async move {
        let (mut stream, _) = listening.accept().await?;
        stream.read_u8().await
    });

    let proxy = ProxySetting::Http { url: format!("https://user:secret@{address}") };
    HttpClient::new(Some(&proxy)).expect("the shared http client takes an https proxy");
    let _ = dialer(proxy).connect(&target()).await.expect_err("the fake proxy closes the socket");

    let first_byte = timeout(Duration::from_secs(5), proxy_task)
        .await
        .expect("the dialer reached the proxy")
        .expect("the proxy task ran")
        .expect("the proxy read a byte");
    // RFC 8446, section 5.1: 0x16 is a handshake record.
    assert_eq!(first_byte, 0x16, "an https proxy should only ever see a tls handshake");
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

#[tokio::test]
async fn bug_an_endpoint_on_this_machine_is_never_asked_through_the_proxy() {
    let (address, listening) = listener().await.expect("a loopback port");
    let has_been_asked = Arc::new(AtomicBool::new(false));
    let proxy_task = tokio::spawn({
        let has_been_asked = Arc::clone(&has_been_asked);
        async move {
            while listening.accept().await.is_ok() {
                has_been_asked.store(true, Ordering::SeqCst);
            }
        }
    });
    let proxy = ProxySetting::Socks5h { url: format!("socks5h://{address}") };
    let dialer = dialer(proxy.clone());
    let http = HttpClient::new(Some(&proxy)).expect("the client builds");
    let budget = Duration::from_millis(300);

    for (host, is_through_the_proxy) in [
        ("127.0.0.1", false),
        ("127.5.6.7", false),
        ("[::1]", false),
        ("localhost", false),
        ("localhost.", false),
        ("8.8.8.8", true),
        ("example.com", true),
    ] {
        // Nothing listens on port 9 here, and only the proxy is asked for the other hosts.
        let socket =
            Endpoint::parse(ChainId::Bitcoin, Transport::ElectrumSsl, &format!("ssl://{host}:9"))
                .expect(host);
        let _ = timeout(budget, dialer.connect(&socket)).await;
        assert_eq!(has_been_asked.swap(false, Ordering::SeqCst), is_through_the_proxy, "{host}");

        let web = endpoint(&format!("https://{host}:9")).expect(host);
        let _ = timeout(budget, http.send(&web, "", HttpRequest::get().with_timeout(budget))).await;
        assert_eq!(has_been_asked.swap(false, Ordering::SeqCst), is_through_the_proxy, "{host}");
    }
    proxy_task.abort();
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SocksStream {
    username: String,
    password: String,
    target: String,
    /// Read only for a plaintext request.
    head: String,
}

async fn password_socks(
    mut stream: TcpStream,
    streams: Arc<Mutex<Vec<SocksStream>>>,
) -> io::Result<()> {
    async fn text(stream: &mut TcpStream) -> io::Result<String> {
        let length = stream.read_u8().await?;
        let mut bytes = vec![0u8; usize::from(length)];
        stream.read_exact(&mut bytes).await?;
        Ok(String::from_utf8(bytes).expect("a name in ascii"))
    }
    let mut greeting = [0u8; 3];
    stream.read_exact(&mut greeting).await?;
    assert_eq!(greeting, [0x05, 0x01, 0x02], "a password greeting");
    stream.write_all(&[0x05, 0x02]).await?;
    stream.read_u8().await?;
    let (username, password) = (text(&mut stream).await?, text(&mut stream).await?);
    stream.write_all(&[0x01, 0x00]).await?;
    stream.read_exact(&mut [0u8; 4]).await?;
    let target = text(&mut stream).await?;
    let port = stream.read_u16().await?;
    stream.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await?;
    let head = if port == 80 { read_head(&mut stream).await? } else { String::new() };
    streams.lock().push(SocksStream { username, password, target, head });
    Ok(())
}

#[tokio::test]
async fn behind_tor_every_purpose_has_credentials_of_its_own_and_no_client_name() {
    let streams = Arc::new(Mutex::new(Vec::new()));
    let (address, server) = loopback_server({
        let streams = Arc::clone(&streams);
        move |stream| password_socks(stream, Arc::clone(&streams))
    })
    .await
    .expect("a loopback proxy");
    let network = Network::start(
        Arc::new(FakeClock::default()),
        Arc::new(MemoryPinStore::new()),
        Some(ProxySetting::Tor { url: address.to_string() }),
        &[],
    )
    .expect("a network behind tor");

    let label = EndpointLabel::new("http", "plain.example", None);
    let ask = async |http: HttpClient| {
        let budget = HttpRequest::get().with_timeout(Duration::from_secs(5));
        let _ = http.send_to(&label, "http://plain.example/", budget).await;
    };
    for chain in [ChainId::Bitcoin, ChainId::Litecoin] {
        let network = network.for_chain(chain).expect("a circuit of its own");
        let electrum = network.electrum_dialer(chain).expect("a dialer");
        let _ = electrum.connect(&target()).await;
        let socket =
            Endpoint::parse(ChainId::Ethereum, Transport::WsJsonrpc, "wss://ws.example").unwrap();
        let _ = network.ws_dialer().expect("a dialer").connect(&socket).await;
        ask(network.http()).await;
    }
    ask(network.prices_http()).await;
    ask(network.token_search_http()).await;
    server.abort();

    let streams = streams.lock().clone();
    let usernames: Vec<&str> = streams.iter().map(|stream| stream.username.as_str()).collect();
    let expected = [&["bitcoin"; 3][..], &["litecoin"; 3], &["prices", "token_search"]].concat();
    assert_eq!(usernames, expected);
    assert_eq!(streams[0].password.len(), 32);
    assert!(streams.iter().all(|stream| stream.password == streams[0].password));
    assert_eq!(streams[0].target, TARGET_HOST, "tor resolves the name");
    for SocksStream { username, head, .. } in &streams {
        let names_a_client = head.to_ascii_lowercase().contains("user-agent:");
        assert_eq!(names_a_client, username == "token_search", "{username}: {head}");
    }
}

#[tokio::test]
async fn an_onion_host_is_never_looked_up_without_a_proxy() {
    let onion = Endpoint::parse(
        ChainId::Bitcoin,
        Transport::ElectrumSsl,
        "ssl://jellyjellyjellyjelly.onion:50002",
    )
    .expect("an electrum endpoint");
    let pins: Arc<dyn PinStore> = Arc::new(MemoryPinStore::new());
    let direct = Dialer::pinned(pins, ChainId::Bitcoin, None, Duration::from_secs(5)).unwrap();
    let refused = direct.connect(&onion).await.expect_err("no route");
    assert_eq!(refused.kind(), FailureKind::Connect);
    assert!(format!("{refused:?}").contains("only through a proxy"), "{refused:?}");

    let web = endpoint("https://jellyjellyjellyjelly.onion").expect("an endpoint");
    let http = HttpClient::new(None).expect("the client builds");
    let refused =
        http.send(&web, "", HttpRequest::get().with_timeout(Duration::from_secs(5))).await;
    let refused = refused.expect_err("no route");
    assert_eq!(refused.kind(), FailureKind::Connect);
    assert!(format!("{refused:?}").contains("only through a proxy"), "{refused:?}");
}
