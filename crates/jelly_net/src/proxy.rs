use std::net::Ipv6Addr;
use std::sync::Arc;
use std::time::Duration;
use std::{env, io};

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use hyper_util::client::proxy::matcher::Matcher;
use jelly_core::{EndpointLabel, FailureKind, ProxySetting, wire_enum};
use reqwest::ClientBuilder;
use serde::Serialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, lookup_host};
use tokio::task::spawn_blocking;
use tokio::time::sleep;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::credentials::Credentials;
use crate::dialer::Socket;
use crate::endpoint::{Endpoint, dns_host, is_loopback};
use crate::error::NetError;
use crate::tls;

const UNUSABLE: &str = "the proxy address is not usable";

const UNMATCHABLE: &str = "the endpoint can't be checked against the system proxy";

/// Stands for a proxy that can't be read, since with no address reqwest would connect directly past
/// it. RFC 6761 keeps the name from ever resolving.
const NO_SUCH_PROXY: &str = "http://proxy.invalid";

/// A new Tor circuit can take longer than a direct connection.
pub(crate) const PROXIED_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(windows)]
const WINDOWS_SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

const MAX_CONNECT_HEAD_BYTES: usize = 8 * 1024;

/// The Connection Attempt Delay of RFC 8305, section 5.
const NEXT_ADDRESS_DELAY: Duration = Duration::from_millis(250);

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    pub enum RouteKind {
        Direct => "direct",
        Proxy => "proxy",
        /// Names a proxy Jelly can't follow, so every connection fails.
        Unreadable => "unreadable",
    }
}

/// The system can name one proxy for TLS and another, or none, for plaintext.
#[cfg_attr(feature = "ipc", derive(specta::Type))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SystemRoute {
    pub tls: RouteKind,
    pub plaintext: RouteKind,
}

impl SystemRoute {
    pub fn read() -> Self {
        Self::of(&SystemProxy::read())
    }

    fn of(system: &SystemProxy) -> Self {
        let no_such_proxy = Url::parse(NO_SUCH_PROXY).expect("a url");
        let kind = |target: &str| match intercepted(system, &Url::parse(target).expect("a url")) {
            None => RouteKind::Direct,
            Some(proxy) if proxy == no_such_proxy => RouteKind::Unreadable,
            Some(_) => RouteKind::Proxy,
        };
        Self { tls: kind("https://target.invalid"), plaintext: kind("http://target.invalid") }
    }
}

pub(crate) struct SystemProxy {
    matcher: Matcher,
    windows_proxy: String,
}

impl From<Matcher> for SystemProxy {
    fn from(matcher: Matcher) -> Self {
        Self { matcher, windows_proxy: String::new() }
    }
}

impl SystemProxy {
    /// `from_system` takes a proxy it can't read for no proxy at all. Here it leads nowhere instead.
    fn read() -> Self {
        let system = Self { matcher: Matcher::from_system(), windows_proxy: windows_proxy() };
        let SystemRoute { tls, plaintext } = SystemRoute::of(&system);
        let has_direct = tls == RouteKind::Direct || plaintext == RouteKind::Direct;
        if !has_direct {
            return system;
        }
        let has_unread_variable =
            ["ALL_PROXY", "all_proxy", "HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"]
                .into_iter()
                .any(|name| env::var(name).is_ok_and(|address| is_unread(&address)));
        // Windows can name a proxy per protocol.
        if has_unread_variable || is_unread(&system.windows_proxy) || has_unread_setting() {
            return Matcher::builder().all(NO_SUCH_PROXY).build().into();
        }
        system
    }

    /// Windows lists a plain HTTP proxy for TLS targets as `https=host:port`, and hyper-util reads
    /// that as a proxy reached over TLS.
    fn intercept(&self, target: &str) -> Result<Option<(String, Option<Credentials>)>, NetError> {
        let target = target.parse().map_err(|source| NetError::config(UNMATCHABLE, source))?;
        let Some(intercept) = self.matcher.intercept(&target) else {
            return Ok(None);
        };
        let mut address = intercept.uri().to_string();
        if let Some(host) = address.strip_prefix("https://") {
            let listed = format!("https={}", host.trim_end_matches('/'));
            if self.windows_proxy.split(';').any(|entry| entry.trim() == listed) {
                address = format!("http://{host}");
            }
        }
        Ok(Some((address, Credentials::intercepted(&intercept))))
    }
}

fn is_unread(address: &str) -> bool {
    if address.is_empty() {
        return false;
    }
    let read = Matcher::builder().all(address).build();
    SystemRoute::of(&read.into()).tls != RouteKind::Proxy
}

/// `from_system` leaves out the script of Windows.
#[cfg(windows)]
fn has_unread_setting() -> bool {
    windows_registry::CURRENT_USER
        .open(WINDOWS_SETTINGS)
        .is_ok_and(|key| key.get_string("AutoConfigURL").is_ok_and(|url| !url.is_empty()))
}

#[cfg(windows)]
fn windows_proxy() -> String {
    windows_registry::CURRENT_USER
        .open(WINDOWS_SETTINGS)
        .ok()
        .filter(|key| key.get_u32("ProxyEnable").is_ok_and(|flag| flag != 0))
        .and_then(|key| key.get_string("ProxyServer").ok())
        .unwrap_or_default()
}

#[cfg(not(windows))]
const fn windows_proxy() -> String {
    String::new()
}

/// `from_system` leaves out the SOCKS proxy and the script of macOS.
#[cfg(target_os = "macos")]
fn has_unread_setting() -> bool {
    let shown = std::process::Command::new("/usr/sbin/scutil").arg("--proxy").output();
    shown.is_ok_and(|shown| {
        let settings = String::from_utf8_lossy(&shown.stdout);
        ["SOCKSEnable : 1", "ProxyAutoConfigEnable : 1"].iter().any(|set| settings.contains(set))
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
const fn has_unread_setting() -> bool {
    false
}

/// Fixed when the HTTP client is built, since the system proxy can change under it.
#[derive(Clone)]
pub(crate) enum HttpRoute {
    Direct,
    Named(Url),
    System(Arc<SystemProxy>),
}

impl HttpRoute {
    pub(crate) fn of(proxy: Option<&ProxySetting>) -> Result<Self, NetError> {
        let Some(proxy) = proxy else {
            return Ok(Self::Direct);
        };
        Ok(match named_url(proxy)? {
            Some(url) => Self::Named(url),
            None => Self::System(Arc::new(SystemProxy::read())),
        })
    }

    /// `no_proxy` stops reqwest from using a proxy the environment names after the user chose
    /// direct.
    pub(crate) fn apply(&self, builder: ClientBuilder) -> ClientBuilder {
        if matches!(self, Self::Direct) {
            return builder.no_proxy();
        }
        let route = self.clone();
        builder
            .connect_timeout(PROXIED_CONNECT_TIMEOUT)
            .proxy(reqwest::Proxy::custom(move |url| route.proxy_for(url)))
    }

    /// A proxy would look for a loopback host on its own machine.
    fn proxy_for(&self, url: &Url) -> Option<Url> {
        let host = url.host_str().unwrap_or_default();
        if is_loopback(host.trim_start_matches('[').trim_end_matches(']')) {
            return None;
        }
        match self {
            Self::Direct => None,
            Self::Named(proxy) => Some(proxy.clone()),
            Self::System(system) => intercepted(system, url),
        }
    }

    /// Whether this machine connects to `url` itself, and so looks its host up.
    pub(crate) fn is_direct(&self, url: &Url) -> bool {
        self.proxy_for(url).is_none()
    }
}

/// The proxy `url` goes through, with its credentials in the address, where reqwest reads them.
fn intercepted(system: &SystemProxy, url: &Url) -> Option<Url> {
    let (address, credentials) = system.intercept(url.as_str()).ok()??;
    let mut proxy =
        Url::parse(&address).or_else(|_| Url::parse(NO_SUCH_PROXY)).expect("the fallback is a url");
    // reqwest looks the target up on this machine for `socks4` and `socks5`.
    let by_name = match proxy.scheme() {
        "socks4" => Some("socks4a"),
        "socks5" => Some("socks5h"),
        _ => None,
    };
    if let Some(scheme) = by_name {
        proxy.set_scheme(scheme).expect("one socks scheme can replace another");
    }
    if let Some(credentials) = credentials {
        credentials.write_to(&mut proxy);
    }
    Some(proxy)
}

/// reqwest resolves names locally for `socks5`, so every SOCKS address becomes `socks5h`.
///
/// reqwest skips a proxy whose scheme it can't speak and connects directly, so an HTTP
/// address must be `http` or `https`.
fn named_url(proxy: &ProxySetting) -> Result<Option<Url>, NetError> {
    let unusable = |source| NetError::config(UNUSABLE, source);
    let unsupported = || NetError::config(UNUSABLE, io::Error::from(io::ErrorKind::Unsupported));
    let parsed = match proxy {
        ProxySetting::System => return Ok(None),
        ProxySetting::Socks5h { url } => {
            let trimmed = url.trim();
            let unschemed = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
            let mut parsed = Url::parse(&format!("socks5h://{unschemed}")).map_err(unusable)?;
            let host =
                dns_host(parsed.host_str().unwrap_or_default()).map_err(unusable)?.into_owned();
            parsed.set_host(Some(&host)).map_err(unusable)?;
            parsed
        }
        ProxySetting::Http { url } => {
            let parsed = http_address(url).map_err(unusable)?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(unsupported());
            }
            parsed
        }
    };
    if !is_read_by_reqwest(&parsed) {
        return Err(unsupported());
    }
    Ok(Some(parsed))
}

/// reqwest connects directly when its matcher, stricter than [`Url`], can't read the address.
fn is_read_by_reqwest(proxy: &Url) -> bool {
    let matcher = Matcher::builder().all(proxy.as_str()).build();
    ["http://target.invalid", "https://target.invalid"].into_iter().all(|target| {
        matcher.intercept(&target.parse().expect("a uri")).is_some_and(|read| {
            let read = read.uri();
            read.scheme_str() == Some(proxy.scheme())
                && read.host() == proxy.host_str()
                && read.port_u16() == proxy.port()
        })
    })
}

/// The system proxy is read again for each connection, since it can change between two.
#[derive(Clone)]
pub(crate) enum SocketRoute {
    Direct,
    Named(ProxyRoute),
    System,
}

impl SocketRoute {
    pub(crate) fn of(proxy: Option<&ProxySetting>) -> Result<Self, NetError> {
        let Some(proxy) = proxy else {
            return Ok(Self::Direct);
        };
        Ok(match named_url(proxy)? {
            Some(url) => Self::Named(
                route_of(&url).expect("named_url passes only a host and a scheme route_of speaks"),
            ),
            None => Self::System,
        })
    }
}

pub(crate) async fn route_socket(
    route: &SocketRoute,
    endpoint: &Endpoint,
) -> Result<Box<dyn Socket>, NetError> {
    let label = endpoint.label();
    let (host, port) = endpoint.host_port();
    let system;
    let route = match route {
        SocketRoute::Direct => None,
        SocketRoute::Named(_) | SocketRoute::System if is_loopback(host) => None,
        SocketRoute::Named(route) => Some(route),
        SocketRoute::System => {
            // On macOS the read runs a program.
            let read = spawn_blocking(SystemProxy::read).await;
            let read = read.map_err(|source| NetError::config(UNUSABLE, source))?;
            system = system_route(&read, endpoint)?;
            system.as_ref()
        }
    };
    let Some(route) = route else {
        return Ok(Box::new(dial(label, host, port).await?));
    };
    let hop = dial(label, &route.host, route.port).await?;
    let mut stream: Box<dyn Socket> = match route.protocol {
        ProxyProtocol::Socks5 | ProxyProtocol::HttpConnect => Box::new(hop),
        ProxyProtocol::HttpsConnect => {
            let connector = TlsConnector::from(tls::ca_validated_client_config()?);
            Box::new(tls::handshake(&connector, label, &route.host, hop).await?)
        }
    };
    let credentials = route.credentials.as_ref();
    match route.protocol {
        ProxyProtocol::Socks5 => {
            socks5_connect(label, stream.as_mut(), host, port, credentials).await?;
        }
        ProxyProtocol::HttpConnect | ProxyProtocol::HttpsConnect => {
            http_connect(label, stream.as_mut(), host, port, credentials).await?;
        }
    }
    Ok(stream)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyProtocol {
    Socks5,
    HttpConnect,
    HttpsConnect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxyRoute {
    host: String,
    port: u16,
    protocol: ProxyProtocol,
    credentials: Option<Credentials>,
}

/// Asks the matcher reqwest's system proxy uses, as `https` for TLS and `http` for plaintext.
///
/// A route this dialer can't speak is refused, because connecting directly would bypass the
/// proxy.
fn system_route(system: &SystemProxy, endpoint: &Endpoint) -> Result<Option<ProxyRoute>, NetError> {
    let (host, port) = endpoint.host_port();
    let scheme = if endpoint.is_plaintext() { "http" } else { "https" };
    let destination = format!("{scheme}://{}/", authority(host, port));
    let Some((address, credentials)) = system.intercept(&destination)? else {
        return Ok(None);
    };
    let url = Url::parse(&address).map_err(|source| NetError::config(UNUSABLE, source))?;
    let route = route_of(&url)
        .ok_or_else(|| NetError::config(UNUSABLE, io::Error::from(io::ErrorKind::Unsupported)))?;
    Ok(Some(ProxyRoute { credentials, ..route }))
}

fn authority(host: &str, port: u16) -> String {
    if host.parse::<Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// reqwest reads a proxy address with no scheme as `http`.
fn http_address(value: &str) -> Result<Url, url::ParseError> {
    let trimmed = value.trim();
    if trimmed.contains("://") {
        Url::parse(trimmed)
    } else {
        Url::parse(&format!("http://{trimmed}"))
    }
}

fn route_of(parsed: &Url) -> Option<ProxyRoute> {
    let protocol = match parsed.scheme() {
        // The target always goes as a name, so the proxy resolves it for both.
        "socks5" | "socks5h" => ProxyProtocol::Socks5,
        "http" => ProxyProtocol::HttpConnect,
        "https" => ProxyProtocol::HttpsConnect,
        _ => return None,
    };
    let host = parsed.host_str()?;
    Some(ProxyRoute {
        host: host.trim_start_matches('[').trim_end_matches(']').to_owned(),
        port: parsed.port_or_known_default().unwrap_or(1080),
        protocol,
        credentials: Credentials::of(parsed),
    })
}

/// No timeout, because callers bound the whole connection.
async fn dial(label: &EndpointLabel, host: &str, port: u16) -> Result<TcpStream, NetError> {
    let stream = connect_to_any(host, port)
        .await
        .map_err(|source| NetError::endpoint(label, FailureKind::Connect, source))?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// `TcpStream::connect` tries the next address only once one fails, however long it stays silent.
async fn connect_to_any(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut addresses = lookup_host((host, port)).await?.peekable();
    let mut attempts = FuturesUnordered::new();
    let mut failure = io::Error::from(io::ErrorKind::AddrNotAvailable);
    loop {
        if let Some(address) = addresses.next() {
            attempts.push(TcpStream::connect(address));
        } else if attempts.is_empty() {
            return Err(failure);
        }
        let has_next = addresses.peek().is_some();
        tokio::select! {
            Some(attempt) = attempts.next() => match attempt {
                Ok(stream) => return Ok(stream),
                Err(source) => failure = source,
            },
            () = sleep(NEXT_ADDRESS_DELAY), if has_next => {}
        }
    }
}

/// SOCKS5 CONNECT per RFC 1928, with RFC 1929 password authentication.
///
/// ```text
/// greeting | 0x05 | nmethods=1 | 0x00 none or 0x02 password |
/// reply    | 0x05 | method                                  |
/// auth     | 0x01 | ulen | username | plen | password       |
/// reply    | 0x01 | status                                  |
/// request  | 0x05 | 0x01 CONNECT | 0x00 | 0x03 name | len | name | port be |
/// reply    | 0x05 | status | 0x00 | atyp | addr | port      |
/// ```
async fn socks5_connect(
    label: &EndpointLabel,
    stream: &mut dyn Socket,
    host: &str,
    port: u16,
    credentials: Option<&Credentials>,
) -> Result<(), NetError> {
    let name = host.as_bytes();
    let name_length = u8::try_from(name.len())
        .map_err(|_| NetError::protocol(label, "the proxy target host is too long"))?;

    let method = if credentials.is_some() { 0x02 } else { 0x00 };
    write_all(label, stream, &[0x05, 0x01, method]).await?;
    let mut greeting = [0u8; 2];
    read_exact(label, stream, &mut greeting).await?;
    if greeting != [0x05, method] {
        let detail = if credentials.is_some() {
            "the proxy refused password authentication"
        } else {
            "the proxy refused an unauthenticated connection"
        };
        return Err(NetError::protocol(label, detail));
    }

    if let Some(credentials) = credentials {
        let username = credentials.username.as_bytes();
        let password = credentials.password.as_bytes();
        let too_long = |_| NetError::protocol(label, "the proxy credentials are too long");
        let username_length = u8::try_from(username.len()).map_err(too_long)?;
        let password_length = u8::try_from(password.len()).map_err(too_long)?;
        let mut auth = Vec::with_capacity(username.len() + password.len() + 3);
        auth.extend_from_slice(&[0x01, username_length]);
        auth.extend_from_slice(username);
        auth.push(password_length);
        auth.extend_from_slice(password);
        write_all(label, stream, &auth).await?;
        let mut verdict = [0u8; 2];
        read_exact(label, stream, &mut verdict).await?;
        if verdict != [0x01, 0x00] {
            return Err(NetError::protocol(label, "the proxy refused the credentials"));
        }
    }

    let mut request = Vec::with_capacity(name.len() + 7);
    request.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, name_length]);
    request.extend_from_slice(name);
    request.extend_from_slice(&port.to_be_bytes());
    write_all(label, stream, &request).await?;

    let mut head = [0u8; 4];
    read_exact(label, stream, &mut head).await?;
    let [version, reply, _, address_type] = head;
    if version != 0x05 {
        return Err(NetError::protocol(label, "the proxy answered with another socks version"));
    }
    if reply != 0x00 {
        return Err(untunneled(label, format!("the proxy answered with socks reply {reply:#04x}")));
    }
    let trailing_bytes = match address_type {
        0x01 => 6,
        0x04 => 18,
        0x03 => {
            let mut length_byte = [0u8; 1];
            read_exact(label, stream, &mut length_byte).await?;
            let [bound_name_length] = length_byte;
            usize::from(bound_name_length) + 2
        }
        _ => {
            return Err(NetError::protocol(
                label,
                "the proxy replied with an unknown address type",
            ));
        }
    };
    let mut sink = vec![0u8; trailing_bytes];
    read_exact(label, stream, &mut sink).await
}

async fn http_connect(
    label: &EndpointLabel,
    stream: &mut dyn Socket,
    host: &str,
    port: u16,
    credentials: Option<&Credentials>,
) -> Result<(), NetError> {
    let authority = authority(host, port);
    let authorization = credentials.map_or_else(String::new, |credentials| {
        format!("Proxy-Authorization: {}\r\n", credentials.basic())
    });
    let request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{authorization}Proxy-Connection: keep-alive\r\n\r\n"
    );
    write_all(label, stream, request.as_bytes()).await?;

    // One byte at a time, so a buffered read can't swallow the TLS handshake that follows.
    let mut head: Vec<u8> = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_CONNECT_HEAD_BYTES {
            return Err(NetError::protocol(label, "the proxy sent an oversized reply"));
        }
        read_exact(label, stream, &mut byte).await?;
        head.extend_from_slice(&byte);
    }

    let text = String::from_utf8_lossy(&head);
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| NetError::protocol(label, "the proxy reply has no status"))?;
    match status {
        200..300 => Ok(()),
        // How a proxy says that it couldn't reach the target.
        500..600 => Err(untunneled(label, format!("the proxy answered with http {status}"))),
        _ => Err(NetError::protocol(label, "the proxy refused the connect request")),
    }
}

fn untunneled(label: &EndpointLabel, detail: String) -> NetError {
    NetError::endpoint(label, FailureKind::Connect, io::Error::other(detail))
}

/// Flushes, because TLS to an `https` proxy can hold written bytes back.
async fn write_all(
    label: &EndpointLabel,
    stream: &mut dyn Socket,
    bytes: &[u8],
) -> Result<(), NetError> {
    let written = async {
        stream.write_all(bytes).await?;
        stream.flush().await
    };
    written.await.map_err(|source| NetError::endpoint(label, FailureKind::Connect, source))
}

async fn read_exact(
    label: &EndpointLabel,
    stream: &mut dyn Socket,
    into: &mut [u8],
) -> Result<(), NetError> {
    match stream.read_exact(into).await {
        Ok(_) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::UnexpectedEof => {
            Err(NetError::protocol(label, "the proxy closed the connection"))
        }
        Err(source) => Err(NetError::endpoint(label, FailureKind::Connect, source)),
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, Transport};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    use super::*;
    use crate::http::{HttpClient, HttpRequest};

    fn route(host: &str, port: u16, protocol: ProxyProtocol) -> ProxyRoute {
        ProxyRoute { host: host.to_owned(), port, protocol, credentials: None }
    }

    fn tls_endpoint() -> Endpoint {
        Endpoint::parse(ChainId::Bitcoin, Transport::ElectrumSsl, "ssl://node.example:50002")
            .expect("an electrum endpoint")
    }

    fn plaintext_endpoint() -> Endpoint {
        Endpoint::parse(ChainId::Ethereum, Transport::WsJsonrpc, "ws://127.0.0.1:8546")
            .expect("a loopback websocket endpoint")
    }

    fn named_route(proxy: &ProxySetting) -> Result<Option<ProxyRoute>, NetError> {
        Ok(match SocketRoute::of(Some(proxy))? {
            SocketRoute::Named(route) => Some(route),
            SocketRoute::Direct | SocketRoute::System => None,
        })
    }

    fn system(all_proxy: &str) -> Result<Option<ProxyRoute>, NetError> {
        system_route(&Matcher::builder().all(all_proxy).build().into(), &tls_endpoint())
    }

    #[test]
    fn a_system_proxy_variable_is_read_as_the_route_it_names() {
        for value in ["socks5h://127.0.0.1:9050", "socks5://127.0.0.1:9050"] {
            assert_eq!(
                system(value).expect(value),
                Some(route("127.0.0.1", 9050, ProxyProtocol::Socks5))
            );
        }
        assert_eq!(
            system("http://proxy.example:8080").expect("an http proxy"),
            Some(route("proxy.example", 8080, ProxyProtocol::HttpConnect))
        );
    }

    #[test]
    fn a_system_proxy_without_a_scheme_is_an_http_route() {
        assert_eq!(
            system("proxy.example:8080").expect("an http proxy"),
            Some(route("proxy.example", 8080, ProxyProtocol::HttpConnect))
        );
        assert_eq!(
            system("[::1]:8080").expect("an ipv6 proxy"),
            Some(route("::1", 8080, ProxyProtocol::HttpConnect))
        );
    }

    #[test]
    fn a_variable_naming_no_proxy_is_no_route() {
        for value in ["", "ftp://proxy.example"] {
            assert_eq!(system(value).expect(value), None, "{value}");
        }
    }

    #[test]
    fn bug_a_system_proxy_that_cannot_be_read_is_told_apart_from_none() {
        for (address, is_expected) in [
            ("http=127.0.0.1:8080;https=127.0.0.1:8443", true),
            ("ftp://proxy.example", true),
            ("http://proxy.example:3128 ", true),
            ("\"http://proxy.example:3128\"", true),
            ("http:/proxy.example:3128", true),
            ("socks5a://proxy.example:1080", true),
            ("http://user:pass word@proxy.example:3128", true),
            ("http://user:pass|word@proxy.example:3128", true),
            ("socks5h://127.0.0.1:9050", false),
            ("", false),
        ] {
            assert_eq!(is_unread(address), is_expected, "{address}");
        }
        let matcher = Matcher::builder().http("http=127.0.0.1:8080").build();
        assert_eq!(
            SystemRoute::of(&matcher.into()),
            SystemRoute { tls: RouteKind::Direct, plaintext: RouteKind::Unreadable }
        );
    }

    /// From hyper-util's `win.rs`. Before 0.1.22 it takes the whole Windows setting for one address.
    #[test]
    fn bug_a_proxy_per_protocol_is_never_read_as_no_proxy() {
        for (server, kind) in [
            ("http=127.0.0.1:8080;https=127.0.0.1:8443", RouteKind::Direct),
            ("http=127.0.0.1:8080;https=127.0.0.1:8443;socks=127.0.0.1:9050", RouteKind::Direct),
            ("socks=127.0.0.1:9050", RouteKind::Unreadable),
            ("ftp=127.0.0.1:21 SOCKS=127.0.0.1:9050", RouteKind::Direct),
            ("us:e=r@127.0.0.1:3128", RouteKind::Proxy),
            ("127.0.0.1:3128", RouteKind::Proxy),
        ] {
            let matcher = Matcher::builder().http(server).https(server).build();
            let read = SystemRoute { tls: kind, plaintext: kind };
            assert_eq!(SystemRoute::of(&matcher.into()), read, "{server}");
            assert_eq!(is_unread(server), kind != RouteKind::Proxy, "{server}");
        }
    }

    #[test]
    fn bug_a_windows_proxy_for_tls_targets_is_asked_in_plain_http() {
        for (setting, address) in [
            ("http=127.0.0.1:8080;https=127.0.0.1:8443", "http://127.0.0.1:8443/"),
            ("https=127.0.0.1:8443 ; http=127.0.0.1:8080", "http://127.0.0.1:8443/"),
            ("http=127.0.0.1:8080;https=127.0.0.1:9443", "https://127.0.0.1:8443/"),
            ("", "https://127.0.0.1:8443/"),
        ] {
            let system = SystemProxy {
                matcher: Matcher::builder().https("https://127.0.0.1:8443/").build(),
                windows_proxy: setting.to_owned(),
            };
            let read = system.intercept("https://target.invalid").unwrap();
            assert_eq!(read, Some((address.to_owned(), None)), "{setting}");
        }
    }

    #[test]
    fn a_system_proxy_this_dialer_cant_speak_is_refused_rather_than_bypassed() {
        let refused = system("socks4://proxy.example:1080");
        assert!(matches!(refused, Err(NetError::Config { context: UNUSABLE, .. })), "{refused:?}");
    }

    #[test]
    fn a_tls_endpoint_takes_the_https_proxy_and_a_plaintext_one_the_http_proxy() {
        let system = Matcher::builder()
            .https("http://secure.example:3128")
            .http("http://plain.example:3128")
            .all("socks5h://everything.example:1080")
            .build()
            .into();
        assert_eq!(
            system_route(&system, &tls_endpoint()).expect("an https proxy"),
            Some(route("secure.example", 3128, ProxyProtocol::HttpConnect))
        );
        assert_eq!(
            system_route(&system, &plaintext_endpoint()).expect("an http proxy"),
            Some(route("plain.example", 3128, ProxyProtocol::HttpConnect))
        );
    }

    #[test]
    fn no_proxy_sends_a_listed_host_direct() {
        let system = Matcher::builder()
            .all("socks5h://127.0.0.1:9050")
            .no("example, 127.0.0.0/8")
            .build()
            .into();
        assert_eq!(system_route(&system, &tls_endpoint()).expect("no proxy"), None);
        assert_eq!(system_route(&system, &plaintext_endpoint()).expect("no proxy"), None);

        let elsewhere =
            Endpoint::parse(ChainId::Bitcoin, Transport::ElectrumSsl, "ssl://node.invalid:50002")
                .expect("an electrum endpoint");
        assert_eq!(
            system_route(&system, &elsewhere).expect("a socks proxy"),
            Some(route("127.0.0.1", 9050, ProxyProtocol::Socks5))
        );
    }

    #[test]
    fn a_named_proxy_without_a_port_takes_its_protocols_default() {
        let socks = ProxySetting::Socks5h { url: "socks5h://tor.example".to_owned() };
        assert_eq!(
            named_route(&socks).expect("a socks proxy"),
            Some(route("tor.example", 1080, ProxyProtocol::Socks5))
        );

        let http = ProxySetting::Http { url: "http://proxy.example".to_owned() };
        assert_eq!(
            named_route(&http).expect("an http proxy"),
            Some(route("proxy.example", 80, ProxyProtocol::HttpConnect))
        );

        let bracketed = ProxySetting::Socks5h { url: "socks5h://[::1]:9050".to_owned() };
        assert_eq!(
            named_route(&bracketed).expect("an ipv6 proxy"),
            Some(route("::1", 9050, ProxyProtocol::Socks5))
        );
    }

    #[test]
    fn credentials_in_a_proxy_address_are_decoded_and_never_printed() {
        let keyed = "http://us%40er:p%3Ass@proxy.example:8080";
        let named = ProxySetting::Http { url: keyed.to_owned() };
        for route in
            [named_route(&named).expect("an http proxy"), system(keyed).expect("an http proxy")]
        {
            let route = route.expect("a route");
            assert_eq!(
                route.credentials,
                Some(Credentials { username: "us@er".to_owned(), password: "p:ss".to_owned() })
            );
            let printed = format!("{route:?}");
            assert!(!printed.contains("us@er") && !printed.contains("p:ss"), "{printed}");
        }

        let named_only = "socks5h://tor@127.0.0.1:9050";
        let named = ProxySetting::Socks5h { url: named_only.to_owned() };
        for route in [
            named_route(&named).expect("a socks proxy"),
            system(named_only).expect("a socks proxy"),
        ] {
            assert_eq!(
                route.expect("a route").credentials,
                Some(Credentials { username: "tor".to_owned(), password: String::new() })
            );
        }
    }

    #[test]
    fn a_system_proxy_whose_address_is_no_url_is_never_bypassed_by_the_http_client() {
        for address in ["http://proxy.1", "http://proxy.example:31280000"] {
            let matcher = Matcher::builder().all(address).build();
            let destination = Url::parse("https://issuer.example/a.json").expect("a url");
            let proxy =
                intercepted(&matcher.into(), &destination).expect("a proxy that never answers");
            assert_eq!(proxy.host_str(), Some("proxy.invalid"), "{address}");
            system(address).expect_err(address);
        }
    }

    #[tokio::test]
    async fn a_socks_system_proxy_is_handed_the_target_as_a_name_by_the_http_client() {
        const TARGET: &str = "node.example";
        let limit = Duration::from_secs(5);
        let label = EndpointLabel::new("https", TARGET, None);
        for scheme in ["socks4", "socks5"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("a loopback port");
            let address = listener.local_addr().expect("a bound address");
            let matcher = Matcher::builder().all(format!("{scheme}://{address}")).build();
            let route = HttpRoute::System(Arc::new(matcher.into()));
            let client = HttpClient::routed(route).expect(scheme);
            let asked = async {
                let (mut stream, _) = listener.accept().await?;
                if scheme == "socks5" {
                    stream.read_exact(&mut [0u8; 3]).await?;
                    stream.write_all(&[0x05, 0x00]).await?;
                }
                let mut request = [0u8; 64];
                let read = stream.read(&mut request).await?;
                Ok::<Vec<u8>, io::Error>(request[..read].to_vec())
            };
            let (sent, asked) = tokio::join!(
                client.send_to(
                    &label,
                    "https://node.example",
                    HttpRequest::get().with_timeout(limit)
                ),
                timeout(limit, asked),
            );
            sent.expect_err("the fake proxy hangs up");
            let request = asked.expect("the proxy is asked").expect("the proxy read the request");
            assert!(
                request.windows(TARGET.len()).any(|name| name == TARGET.as_bytes()),
                "{scheme} was handed an address this machine looked up: {request:?}"
            );
        }
    }

    #[test]
    fn an_unusable_named_proxy_is_refused_rather_than_bypassed() {
        let broken = ProxySetting::Socks5h { url: "not a url".to_owned() };
        let refused = named_route(&broken);
        assert!(matches!(refused, Err(NetError::Config { context: UNUSABLE, .. })), "{refused:?}");
    }

    #[test]
    fn a_named_proxy_reqwest_cant_read_is_refused_rather_than_bypassed() {
        for host in ["proxy{1}.example", "proxy`.example", "proxy\"", "proxy%7B.example", "a%2Fb"] {
            for named in [
                ProxySetting::Socks5h { url: format!("socks5h://{host}:9050") },
                ProxySetting::Http { url: format!("http://{host}:8080") },
            ] {
                assert!(HttpRoute::of(Some(&named)).is_err(), "{named:?}");
                named_route(&named).expect_err(host);
            }
        }
    }

    #[test]
    fn a_socks_proxy_host_takes_the_form_dns_knows() {
        for (typed, host) in
            [("127.0.0.1\u{200b}", "127.0.0.1"), ("b\u{fc}cher.example", "xn--bcher-kva.example")]
        {
            let named = ProxySetting::Socks5h { url: format!("socks5h://tor:pass@{typed}:9050") };
            let route = named_route(&named).expect(host).expect("a route");
            assert_eq!((route.host.as_str(), route.port), (host, 9050));
            assert!(route.credentials.is_some());
        }
    }

    #[test]
    fn a_named_address_without_a_scheme_takes_its_routes_own() {
        let socks = ProxySetting::Socks5h { url: "127.0.0.1:9050".to_owned() };
        assert_eq!(
            named_route(&socks).expect("a socks proxy"),
            Some(route("127.0.0.1", 9050, ProxyProtocol::Socks5))
        );

        let http = ProxySetting::Http { url: "proxy.example:8080".to_owned() };
        assert_eq!(
            named_route(&http).expect("an http proxy"),
            Some(route("proxy.example", 8080, ProxyProtocol::HttpConnect))
        );
    }

    #[test]
    fn an_https_proxy_address_is_reached_over_tls() {
        let named = ProxySetting::Http { url: "https://proxy.example".to_owned() };
        assert_eq!(
            named_route(&named).expect("an https proxy"),
            Some(route("proxy.example", 443, ProxyProtocol::HttpsConnect))
        );
        assert_eq!(
            system("https://proxy.example:8443").expect("an https proxy"),
            Some(route("proxy.example", 8443, ProxyProtocol::HttpsConnect))
        );
    }

    #[test]
    fn an_http_proxy_naming_another_scheme_is_refused_for_sockets_and_the_http_client() {
        for url in ["htpp://proxy.example", "socks5://proxy.example:1080", "ftp://proxy.example"] {
            let named = ProxySetting::Http { url: url.to_owned() };
            named_route(&named).expect_err(url);
            assert!(HttpRoute::of(Some(&named)).is_err(), "{url}");
        }
    }
}
