use std::net::Ipv6Addr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use std::{env, io};

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use hyper_util::client::proxy::matcher::Matcher;
use jelly_core::{ChainId, EndpointLabel, FailureKind, ProxySetting, random_bytes, wire_enum};
use reqwest::ClientBuilder;
use serde::Serialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, lookup_host};
use tokio::time::sleep;
use tokio_rustls::TlsConnector;
use url::Url;

use crate::credentials::Credentials;
use crate::dialer::Socket;
use crate::endpoint::{Endpoint, dns_host, is_hidden_service, is_loopback};
use crate::error::NetError;
use crate::tls;

const UNUSABLE: &str = "the proxy address is not usable";

const UNMATCHABLE: &str = "the endpoint can't be checked against the system proxy";

/// Stands for a proxy that can't be read. RFC 6761 keeps the name from ever resolving.
pub(crate) const NO_SUCH_PROXY: &str = "http://proxy.invalid";

pub(crate) const DIRECT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// A new Tor circuit, and an onion service above all, can take longer than a direct connection. The
/// 15 seconds of a pool's attempt still leave time for the request.
const PROXIED_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_CONNECT_HEAD_BYTES: usize = 8 * 1024;

/// The Connection Attempt Delay of RFC 8305, section 5.
const NEXT_ADDRESS_DELAY: Duration = Duration::from_millis(250);

/// What a connection is for. Behind Tor, each has a circuit of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Chain(ChainId),
    Prices,
    TokenSearch,
}

impl Purpose {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Chain(chain) => chain.as_str(),
            Self::Prices => "prices",
            Self::TokenSearch => "token_search",
        }
    }

    /// Tor takes any credentials and keeps streams with different ones apart.
    fn credentials(self) -> Credentials {
        static SESSION: OnceLock<String> = OnceLock::new();
        let password = SESSION
            .get_or_init(|| random_bytes::<16>().map_or_default(|bytes| hex::encode(*bytes)));
        Credentials { username: self.as_str().to_owned(), password: password.clone() }
    }
}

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
        Self::of(&Route::System(Arc::new(system_matcher())))
    }

    fn of(route: &Route) -> Self {
        let kind = |target: &str| match route.proxy_for(&Url::parse(target).expect("a url")) {
            Ok(None) => RouteKind::Direct,
            Ok(Some(_)) => RouteKind::Proxy,
            Err(_) => RouteKind::Unreadable,
        };
        Self { tls: kind("https://target.invalid"), plaintext: kind("http://target.invalid") }
    }
}

/// `address` in a form hyper-util reads. What it can't read, it takes for no proxy at all.
pub(crate) fn followable(address: String) -> String {
    // The form GNOME Terminal exports.
    let address = match address.strip_prefix("socks://") {
        Some(host) => format!("socks5h://{host}"),
        None => address,
    };
    let target = "http://target.invalid".parse().expect("a uri");
    let is_readable = Matcher::builder().all(address.as_str()).build().intercept(&target).is_some();
    if address.is_empty() || is_readable { address } else { NO_SUCH_PROXY.to_owned() }
}

pub(crate) fn variable(name: &str) -> String {
    env::var_os(name).unwrap_or_default().to_string_lossy().into_owned()
}

fn system_matcher() -> Matcher {
    #[cfg(windows)]
    return crate::windows_proxy::matcher();
    #[cfg(not(windows))]
    matcher_of(|name| {
        let lowercase = name.to_ascii_lowercase();
        variable(if env::var_os(name).is_some() { name } else { &lowercase })
    })
}

#[cfg(any(test, not(windows)))]
fn matcher_of(variable: impl Fn(&str) -> String) -> Matcher {
    let named = ["ALL_PROXY", "HTTP_PROXY", "HTTPS_PROXY"].map(&variable);
    let followed = named.clone().map(followable);
    if followed == named {
        return Matcher::from_system();
    }
    let [mut all, http, https] = followed;
    // The settings of macOS can name a proxy too, which only `from_system` reads.
    if cfg!(target_os = "macos") && all.is_empty() {
        NO_SUCH_PROXY.clone_into(&mut all);
    }
    Matcher::builder().all(all).http(http).https(https).no(variable("NO_PROXY")).build()
}

/// Holds the system proxy as it was read, since a client that asks twice about one request has to
/// get one answer.
#[derive(Clone)]
pub(crate) enum Route {
    Direct,
    Named(Url),
    System(Arc<Matcher>),
}

impl Route {
    pub(crate) fn of(
        proxy: Option<&ProxySetting>,
        purpose: Option<Purpose>,
    ) -> Result<Self, NetError> {
        let Some(proxy) = proxy else {
            return Ok(Self::Direct);
        };
        Ok(match named_url(proxy, purpose)? {
            Some(url) => Self::Named(url),
            None => Self::System(Arc::new(system_matcher())),
        })
    }

    /// `no_proxy` stops reqwest from using a proxy the environment names after the user chose
    /// direct.
    pub(crate) fn apply(&self, builder: ClientBuilder) -> ClientBuilder {
        if matches!(self, Self::Direct) {
            return builder.no_proxy();
        }
        let route = self.clone();
        // With no address, reqwest would connect directly past the proxy.
        builder.proxy(reqwest::Proxy::custom(move |target| {
            route
                .proxy_for(target)
                .unwrap_or_else(|_| Some(Url::parse(NO_SUCH_PROXY).expect("a url")))
        }))
    }

    /// The proxy a connection to `target` goes through, with its credentials in the address.
    /// `None` when this machine connects itself, and so looks the host up.
    pub(crate) fn proxy_for(&self, target: &Url) -> Result<Option<Url>, NetError> {
        let host = target.host_str().unwrap_or_default();
        if is_loopback(host.trim_start_matches('[').trim_end_matches(']')) {
            return Ok(None);
        }
        match self {
            Self::Direct => Ok(None),
            Self::Named(url) => Ok(Some(url.clone())),
            Self::System(matcher) => system_proxy(matcher, target),
        }
    }

    /// RFC 7686, section 2: a name only Tor resolves stays out of DNS.
    pub(crate) fn refuse_lookup(
        &self,
        label: &EndpointLabel,
        target: &Url,
    ) -> Result<(), NetError> {
        if is_hidden_service(target.host_str().unwrap_or_default()) && self.is_direct(target) {
            let refused = io::Error::other("this host is reached only through a proxy");
            return Err(NetError::endpoint(label, FailureKind::Connect, refused));
        }
        Ok(())
    }

    pub(crate) fn can_reach(&self, endpoint: &Endpoint) -> bool {
        socket_target(endpoint)
            .is_ok_and(|target| self.refuse_lookup(endpoint.label(), &target).is_ok())
    }

    pub(crate) fn connect_timeout(&self) -> Duration {
        let is_direct = SystemRoute { tls: RouteKind::Direct, plaintext: RouteKind::Direct }
            == SystemRoute::of(self);
        if is_direct { DIRECT_CONNECT_TIMEOUT } else { PROXIED_CONNECT_TIMEOUT }
    }

    pub(crate) fn is_direct(&self, target: &Url) -> bool {
        matches!(self.proxy_for(target), Ok(None))
    }

    /// Asks about TLS as `https` and about plaintext as `http`.
    pub(crate) fn socket_hop(&self, endpoint: &Endpoint) -> Result<Option<ProxyRoute>, NetError> {
        let target = socket_target(endpoint)?;
        self.refuse_lookup(endpoint.label(), &target)?;
        self.proxy_for(&target)?.map(|proxy| socket_route(&proxy)).transpose()
    }
}

fn socket_target(endpoint: &Endpoint) -> Result<Url, NetError> {
    let (host, port) = endpoint.host_port();
    let scheme = if endpoint.is_plaintext() { "http" } else { "https" };
    Url::parse(&format!("{scheme}://{}/", authority(host, port)))
        .map_err(|source| NetError::config(UNMATCHABLE, source))
}

/// A route this dialer can't speak is refused, because connecting directly would bypass the
/// proxy.
fn socket_route(proxy: &Url) -> Result<ProxyRoute, NetError> {
    route_of(proxy).ok_or_else(unsupported)
}

fn unsupported() -> NetError {
    NetError::config(UNUSABLE, io::Error::from(io::ErrorKind::Unsupported))
}

fn system_proxy(matcher: &Matcher, target: &Url) -> Result<Option<Url>, NetError> {
    let destination =
        target.as_str().parse().map_err(|source| NetError::config(UNMATCHABLE, source))?;
    let Some(intercept) = matcher.intercept(&destination) else {
        return Ok(None);
    };
    let mut proxy = Url::parse(&intercept.uri().to_string())
        .map_err(|source| NetError::config(UNUSABLE, source))?;
    if proxy == Url::parse(NO_SUCH_PROXY).expect("a url") {
        return Err(unsupported());
    }
    // reqwest looks the target up on this machine for `socks4` and `socks5`.
    let by_name = match proxy.scheme() {
        "socks4" => Some("socks4a"),
        "socks5" => Some("socks5h"),
        _ => None,
    };
    if let Some(scheme) = by_name {
        proxy.set_scheme(scheme).expect("one socks scheme can replace another");
    }
    if let Some(credentials) = Credentials::intercepted(&intercept) {
        credentials.write_to(&mut proxy);
    }
    Ok(Some(proxy))
}

/// reqwest resolves names locally for `socks5`, so every SOCKS address becomes `socks5h`.
///
/// reqwest skips a proxy whose scheme it can't speak and connects directly, so an HTTP
/// address must be `http` or `https`.
fn named_url(proxy: &ProxySetting, purpose: Option<Purpose>) -> Result<Option<Url>, NetError> {
    let unusable = |source| NetError::config(UNUSABLE, source);
    let parsed = match proxy {
        ProxySetting::System => return Ok(None),
        ProxySetting::Tor { url } | ProxySetting::Socks5h { url } => {
            let trimmed = url.trim();
            let unschemed = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
            let mut parsed = Url::parse(&format!("socks5h://{unschemed}")).map_err(unusable)?;
            let host =
                dns_host(parsed.host_str().unwrap_or_default()).map_err(unusable)?.into_owned();
            parsed.set_host(Some(&host)).map_err(unusable)?;
            if let (ProxySetting::Tor { .. }, Some(purpose)) = (proxy, purpose) {
                purpose.credentials().write_to(&mut parsed);
            }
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

pub(crate) async fn route_socket(
    route: &Route,
    endpoint: &Endpoint,
) -> Result<Box<dyn Socket>, NetError> {
    let label = endpoint.label();
    let (host, port) = endpoint.host_port();
    let Some(route) = route.socket_hop(endpoint)? else {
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
    use jelly_core::Transport;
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

    fn system_route(
        matcher: &Matcher,
        endpoint: &Endpoint,
    ) -> Result<Option<ProxyRoute>, NetError> {
        let proxy = system_proxy(matcher, &socket_target(endpoint)?)?;
        proxy.map(|proxy| socket_route(&proxy)).transpose()
    }

    fn proxy_route(
        proxy: &ProxySetting,
        endpoint: &Endpoint,
    ) -> Result<Option<ProxyRoute>, NetError> {
        Route::of(Some(proxy), None)?.socket_hop(endpoint)
    }

    fn system(all_proxy: &str) -> Result<Option<ProxyRoute>, NetError> {
        system_route(&Matcher::builder().all(all_proxy).build(), &tls_endpoint())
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
        assert_eq!(system("").expect("no proxy"), None);
    }

    #[test]
    fn a_variable_that_cannot_be_read_is_refused_rather_than_bypassed() {
        let through = |value: &str| {
            let named =
                |name: &str| if name == "ALL_PROXY" { value.to_owned() } else { String::new() };
            system_route(&matcher_of(named), &tls_endpoint())
        };
        for value in [
            "ftp://proxy.example",
            "\"http://proxy.example:3128\"",
            "http://proxy.example:3128 ",
            "http://user:pass word@proxy.example:3128",
        ] {
            let refused = through(value);
            let is_refused = matches!(refused, Err(NetError::Config { context: UNUSABLE, .. }));
            assert!(is_refused, "{value}: {refused:?}");
        }
        assert_eq!(
            through("socks://127.0.0.1:9050/").expect("the form of GNOME Terminal"),
            Some(route("127.0.0.1", 9050, ProxyProtocol::Socks5))
        );
    }

    #[test]
    fn a_system_proxy_this_dialer_cant_speak_is_refused_rather_than_bypassed() {
        let refused = system("socks4://proxy.example:1080");
        assert!(matches!(refused, Err(NetError::Config { context: UNUSABLE, .. })), "{refused:?}");
    }

    #[test]
    fn a_tls_endpoint_takes_the_https_proxy_and_a_plaintext_one_the_http_proxy() {
        let matcher = Matcher::builder()
            .https("http://secure.example:3128")
            .http("http://plain.example:3128")
            .all("socks5h://everything.example:1080")
            .build();
        assert_eq!(
            system_route(&matcher, &tls_endpoint()).expect("an https proxy"),
            Some(route("secure.example", 3128, ProxyProtocol::HttpConnect))
        );
        assert_eq!(
            system_route(&matcher, &plaintext_endpoint()).expect("an http proxy"),
            Some(route("plain.example", 3128, ProxyProtocol::HttpConnect))
        );
    }

    #[test]
    fn a_connection_through_a_proxy_gets_longer_than_a_direct_one() {
        let socks = ProxySetting::Socks5h { url: "127.0.0.1:9050".to_owned() };
        let system = |matcher: Matcher| Route::System(Arc::new(matcher));
        for (route, seconds) in [
            (Route::Direct, 5),
            (system(Matcher::builder().build()), 5),
            (system(Matcher::builder().https("http://proxy.example:3128").build()), 10),
            (Route::of(Some(&socks), None).expect("a route"), 10),
        ] {
            assert_eq!(route.connect_timeout(), Duration::from_secs(seconds));
        }
    }

    #[test]
    fn a_system_route_is_reported_for_tls_and_for_plaintext() {
        let matcher = Matcher::builder().http("http://plain.example:3128").build();
        assert_eq!(
            SystemRoute::of(&Route::System(Arc::new(matcher))),
            SystemRoute { tls: RouteKind::Direct, plaintext: RouteKind::Proxy }
        );
    }

    #[test]
    fn no_proxy_sends_a_listed_host_direct() {
        let matcher =
            Matcher::builder().all("socks5h://127.0.0.1:9050").no("example, 127.0.0.0/8").build();
        assert_eq!(system_route(&matcher, &tls_endpoint()).expect("no proxy"), None);
        assert_eq!(system_route(&matcher, &plaintext_endpoint()).expect("no proxy"), None);

        let elsewhere =
            Endpoint::parse(ChainId::Bitcoin, Transport::ElectrumSsl, "ssl://node.invalid:50002")
                .expect("an electrum endpoint");
        assert_eq!(
            system_route(&matcher, &elsewhere).expect("a socks proxy"),
            Some(route("127.0.0.1", 9050, ProxyProtocol::Socks5))
        );
    }

    #[test]
    fn a_named_proxy_without_a_port_takes_its_protocols_default() {
        let socks = ProxySetting::Socks5h { url: "socks5h://tor.example".to_owned() };
        assert_eq!(
            proxy_route(&socks, &tls_endpoint()).expect("a socks proxy"),
            Some(route("tor.example", 1080, ProxyProtocol::Socks5))
        );

        let http = ProxySetting::Http { url: "http://proxy.example".to_owned() };
        assert_eq!(
            proxy_route(&http, &tls_endpoint()).expect("an http proxy"),
            Some(route("proxy.example", 80, ProxyProtocol::HttpConnect))
        );

        let bracketed = ProxySetting::Socks5h { url: "socks5h://[::1]:9050".to_owned() };
        assert_eq!(
            proxy_route(&bracketed, &tls_endpoint()).expect("an ipv6 proxy"),
            Some(route("::1", 9050, ProxyProtocol::Socks5))
        );
    }

    #[test]
    fn credentials_in_a_proxy_address_are_decoded_and_never_printed() {
        let keyed = "http://us%40er:p%3Ass@proxy.example:8080";
        let named = ProxySetting::Http { url: keyed.to_owned() };
        for route in [
            proxy_route(&named, &tls_endpoint()).expect("an http proxy"),
            system(keyed).expect("an http proxy"),
        ] {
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
            proxy_route(&named, &tls_endpoint()).expect("a socks proxy"),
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
        let route = Route::System(Arc::new(Matcher::builder().all("http://proxy.1").build()));
        let destination = Url::parse("https://issuer.example/a.json").expect("a url");
        route.proxy_for(&destination).expect_err("the address is no url");
        assert!(!route.is_direct(&destination));
        let unreadable =
            SystemRoute { tls: RouteKind::Unreadable, plaintext: RouteKind::Unreadable };
        assert_eq!(SystemRoute::of(&route), unreadable);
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
            let client = HttpClient::routed(Route::System(Arc::new(matcher))).expect(scheme);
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
        let refused = proxy_route(&broken, &tls_endpoint());
        assert!(matches!(refused, Err(NetError::Config { context: UNUSABLE, .. })), "{refused:?}");
    }

    #[test]
    fn a_named_proxy_reqwest_cant_read_is_refused_rather_than_bypassed() {
        for host in ["proxy{1}.example", "proxy`.example", "proxy\"", "proxy%7B.example", "a%2Fb"] {
            for named in [
                ProxySetting::Socks5h { url: format!("socks5h://{host}:9050") },
                ProxySetting::Http { url: format!("http://{host}:8080") },
            ] {
                assert!(Route::of(Some(&named), None).is_err(), "{named:?}");
                proxy_route(&named, &tls_endpoint()).expect_err(host);
            }
        }
    }

    #[test]
    fn a_socks_proxy_host_takes_the_form_dns_knows() {
        for (typed, host) in
            [("127.0.0.1\u{200b}", "127.0.0.1"), ("b\u{fc}cher.example", "xn--bcher-kva.example")]
        {
            let named = ProxySetting::Socks5h { url: format!("socks5h://tor:pass@{typed}:9050") };
            let route = proxy_route(&named, &tls_endpoint()).expect(host).expect("a route");
            assert_eq!((route.host.as_str(), route.port), (host, 9050));
            assert!(route.credentials.is_some());
        }
    }

    #[test]
    fn a_named_address_without_a_scheme_takes_its_routes_own() {
        let socks = ProxySetting::Socks5h { url: "127.0.0.1:9050".to_owned() };
        assert_eq!(
            proxy_route(&socks, &tls_endpoint()).expect("a socks proxy"),
            Some(route("127.0.0.1", 9050, ProxyProtocol::Socks5))
        );

        let http = ProxySetting::Http { url: "proxy.example:8080".to_owned() };
        assert_eq!(
            proxy_route(&http, &tls_endpoint()).expect("an http proxy"),
            Some(route("proxy.example", 8080, ProxyProtocol::HttpConnect))
        );
    }

    #[test]
    fn an_https_proxy_address_is_reached_over_tls() {
        let named = ProxySetting::Http { url: "https://proxy.example".to_owned() };
        assert_eq!(
            proxy_route(&named, &tls_endpoint()).expect("an https proxy"),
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
            proxy_route(&named, &tls_endpoint()).expect_err(url);
            assert!(Route::of(Some(&named), None).is_err(), "{url}");
        }
    }
}
