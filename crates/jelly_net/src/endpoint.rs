use std::borrow::Cow;
use std::fmt;
use std::net::IpAddr;

use jelly_core::{ChainId, EndpointLabel, Transport, wire_enum};
use url::{Host, ParseError, Url};

use crate::error::NetError;

wire_enum! {
    #[cfg_attr(feature = "ipc", derive(specta::Type))]
    /// Declaration order is preference order.
    pub enum EndpointOrigin {
        Pinned => "pinned",
        User => "user",
        Default => "default",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaintextPolicy {
    LoopbackOnly,
    Allowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlRejection {
    Empty,
    Unparsable,
    MissingHost,
    UnsupportedScheme,
    PlaintextNotAllowed,
    MissingPort,
    UnusedTransport,
}

impl UrlRejection {
    #[cfg(any(test, feature = "test-util"))]
    pub const ALL: [Self; 7] = [
        Self::Empty,
        Self::Unparsable,
        Self::MissingHost,
        Self::UnsupportedScheme,
        Self::PlaintextNotAllowed,
        Self::MissingPort,
        Self::UnusedTransport,
    ];

    pub const fn message(self) -> &'static str {
        match self {
            Self::Empty => "Enter an endpoint URL.",
            Self::Unparsable => "Enter a valid endpoint URL.",
            Self::MissingHost => "Include a hostname in the URL.",
            Self::UnsupportedScheme => "Use a URL scheme supported by this connection type.",
            Self::PlaintextNotAllowed => {
                "Use an encrypted connection or allow insecure access for this endpoint."
            }
            Self::MissingPort => "Include a port in the Electrum URL.",
            Self::UnusedTransport => "This network does not use this kind of endpoint.",
        }
    }
}

impl fmt::Display for UrlRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    chain: ChainId,
    transport: Transport,
    origin: EndpointOrigin,
    url: String,
    input: String,
    note: Option<String>,
    is_plaintext: bool,
    label: EndpointLabel,
    port: u16,
}

impl Endpoint {
    pub fn parse(chain: ChainId, transport: Transport, input: &str) -> Result<Self, NetError> {
        Self::parse_with(chain, transport, input, PlaintextPolicy::LoopbackOnly)
    }

    pub(crate) fn parse_with(
        chain: ChainId,
        transport: Transport,
        input: &str,
        plaintext: PlaintextPolicy,
    ) -> Result<Self, NetError> {
        let parts = canonical_parts(input, transport, plaintext)?;
        Ok(Self {
            chain,
            transport,
            origin: EndpointOrigin::Default,
            url: parts.url,
            input: input.trim().to_owned(),
            note: None,
            is_plaintext: parts.is_plaintext,
            label: EndpointLabel::new(parts.scheme, &parts.host, parts.named_port),
            port: parts.port,
        })
    }

    #[must_use]
    pub(crate) fn with_input(mut self, input: &str) -> Self {
        input.trim().clone_into(&mut self.input);
        self
    }

    #[must_use]
    pub(crate) fn with_note(mut self, note: Option<String>) -> Self {
        self.note = note;
        self
    }

    #[must_use]
    pub const fn with_origin(mut self, origin: EndpointOrigin) -> Self {
        self.origin = origin;
        self
    }

    pub const fn chain(&self) -> ChainId {
        self.chain
    }

    pub const fn transport(&self) -> Transport {
        self.transport
    }

    pub const fn origin(&self) -> EndpointOrigin {
        self.origin
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn input(&self) -> &str {
        &self.input
    }

    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    pub const fn is_plaintext(&self) -> bool {
        self.is_plaintext
    }

    pub const fn label(&self) -> &EndpointLabel {
        &self.label
    }

    pub(crate) fn host_port(&self) -> (&str, u16) {
        (self.label.host(), self.port)
    }

    pub(crate) fn join(&self, path: &str, query: &str) -> String {
        let (base, carried) = self.url.split_once('?').unwrap_or((self.url.as_str(), ""));
        let mut url = String::with_capacity(self.url.len() + path.len() + query.len() + 2);
        url.push_str(base.trim_end_matches('/'));
        if !path.is_empty() {
            if !path.starts_with('/') {
                url.push('/');
            }
            url.push_str(path);
        }
        for (index, part) in
            [carried, query].into_iter().filter(|part| !part.is_empty()).enumerate()
        {
            url.push(if index == 0 { '?' } else { '&' });
            url.push_str(part);
        }
        url
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("chain", &self.chain)
            .field("transport", &self.transport)
            .field("origin", &self.origin)
            .field("label", &self.label)
            .field("is_plaintext", &self.is_plaintext)
            .finish_non_exhaustive()
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.label, f)
    }
}

/// The database keys endpoints on this form.
pub(crate) fn canonicalize(
    input: &str,
    transport: Transport,
    plaintext: PlaintextPolicy,
) -> Result<String, UrlRejection> {
    canonical_parts(input, transport, plaintext).map(|parts| parts.url)
}

struct CanonicalParts {
    url: String,
    scheme: &'static str,
    host: String,
    named_port: Option<u16>,
    port: u16,
    is_plaintext: bool,
}

fn canonical_parts(
    input: &str,
    transport: Transport,
    plaintext: PlaintextPolicy,
) -> Result<CanonicalParts, UrlRejection> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(UrlRejection::Empty);
    }
    let parsed = Url::parse(trimmed).map_err(|_| UrlRejection::Unparsable)?;

    let is_plaintext = match parsed.scheme() {
        "https" | "wss" | "ssl" | "tls" => false,
        "http" | "ws" => true,
        _ => return Err(UrlRejection::UnsupportedScheme),
    };
    if is_plaintext && transport == Transport::ElectrumSsl {
        return Err(UrlRejection::UnsupportedScheme);
    }

    let raw_host = parsed.host_str().ok_or(UrlRejection::MissingHost)?;
    let named_host = dns_host(raw_host).map_err(|_| UrlRejection::Unparsable)?;
    let host = named_host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    if host.is_empty() {
        return Err(UrlRejection::MissingHost);
    }
    if is_plaintext && plaintext == PlaintextPolicy::LoopbackOnly && !is_loopback(&host) {
        return Err(UrlRejection::PlaintextNotAllowed);
    }

    let scheme = scheme_of(transport, is_plaintext);
    let named_port = normalized_port(&parsed, scheme);
    let Some(port) = named_port.or_else(|| default_port(scheme)) else {
        return Err(UrlRejection::MissingPort);
    };

    let mut url = String::with_capacity(trimmed.len() + 8);
    url.push_str(scheme);
    url.push_str("://");
    if !parsed.username().is_empty() || parsed.password().is_some() {
        url.push_str(parsed.username());
        if let Some(password) = parsed.password() {
            url.push(':');
            url.push_str(password);
        }
        url.push('@');
    }
    if host.contains(':') {
        url.push('[');
        url.push_str(&host);
        url.push(']');
    } else {
        url.push_str(&host);
    }
    if let Some(named_port) = named_port {
        url.push(':');
        url.push_str(&named_port.to_string());
    }
    url.push_str(parsed.path().trim_end_matches('/'));
    if let Some(query) = parsed.query() {
        url.push('?');
        url.push_str(query);
    }

    Ok(CanonicalParts { url, scheme, host, named_port, port, is_plaintext })
}

/// The URL standard percent-encodes the host of a scheme like `ssl` or `socks5h`, but DNS and TLS
/// take only the ASCII form of RFC 5890.
pub(crate) fn dns_host(host: &str) -> Result<Cow<'_, str>, ParseError> {
    if host.contains('%') {
        Ok(Cow::Owned(Host::parse(host)?.to_string()))
    } else {
        Ok(Cow::Borrowed(host))
    }
}

const fn scheme_of(transport: Transport, is_plaintext: bool) -> &'static str {
    match (transport, is_plaintext) {
        (Transport::ElectrumSsl, _) => "ssl",
        (Transport::WsJsonrpc, false) => "wss",
        (Transport::WsJsonrpc, true) => "ws",
        (_, false) => "https",
        (_, true) => "http",
    }
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "https" | "wss" => Some(443),
        "http" | "ws" => Some(80),
        _ => None,
    }
}

fn normalized_port(parsed: &Url, scheme: &str) -> Option<u16> {
    let port = parsed.port_or_known_default()?;
    if Some(port) == default_port(scheme) { None } else { Some(port) }
}

fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|address| address.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(url: &str) -> Result<String, UrlRejection> {
        canonicalize(url, Transport::HttpJsonrpc, PlaintextPolicy::LoopbackOnly)
    }

    fn electrum(url: &str) -> Result<String, UrlRejection> {
        canonicalize(url, Transport::ElectrumSsl, PlaintextPolicy::LoopbackOnly)
    }

    #[test]
    fn case_and_trailing_slashes_collapse_to_one_key() {
        for spelling in [
            "https://example.com/eth",
            "https://Example.COM/eth",
            "HTTPS://EXAMPLE.com/eth/",
            "https://example.com:443/eth//",
        ] {
            let canonical = http(spelling).expect(spelling);
            assert_eq!(canonical, "https://example.com/eth", "{spelling}");
        }
    }

    #[test]
    fn a_default_port_is_dropped_and_a_named_one_is_kept() {
        assert_eq!(http("https://example.com:443").expect("443"), "https://example.com");
        assert_eq!(http("https://example.com:8545").expect("8545"), "https://example.com:8545");
        assert_eq!(http("http://127.0.0.1:80").expect("loopback"), "http://127.0.0.1");
    }

    #[test]
    fn a_query_string_is_part_of_the_identity() {
        let canonical = http("https://solana.leorpc.com/?api_key=FREE").expect("a keyed url");
        assert_eq!(canonical, "https://solana.leorpc.com?api_key=FREE");
    }

    #[test]
    fn socket_schemes_normalize_per_transport() {
        assert_eq!(electrum("tls://example.com:50002").expect("tls"), "ssl://example.com:50002");
        assert_eq!(electrum("SSL://Example.com:50002").expect("ssl"), "ssl://example.com:50002");
        assert_eq!(http("wss://example.com").expect("wss"), "https://example.com");
        assert_eq!(http("ssl://example.com:8545").expect("ssl"), "https://example.com:8545");
    }

    #[test]
    fn a_websocket_address_keeps_its_scheme_and_drops_its_default_port() {
        let websocket =
            |url: &str| canonicalize(url, Transport::WsJsonrpc, PlaintextPolicy::LoopbackOnly);
        assert_eq!(websocket("wss://example.com:443").expect("wss"), "wss://example.com");
        assert_eq!(websocket("wss://Example.com/ws/").expect("wss"), "wss://example.com/ws");
        assert_eq!(
            websocket("https://example.com").expect("a secure scheme folds in"),
            "wss://example.com"
        );
        assert_eq!(
            websocket("ws://127.0.0.1:8545").expect("loopback plaintext"),
            "ws://127.0.0.1:8545"
        );

        let refused = websocket("ws://example.com").expect_err("plaintext outside loopback");
        assert_eq!(refused, UrlRejection::PlaintextNotAllowed);
    }

    #[test]
    fn plaintext_needs_loopback_or_permission() {
        let refused = http("http://example.com").expect_err("plaintext");
        assert_eq!(refused, UrlRejection::PlaintextNotAllowed);

        assert_eq!(http("http://127.0.0.1:18081").expect("loopback"), "http://127.0.0.1:18081");
        assert_eq!(http("http://localhost:8545").expect("localhost"), "http://localhost:8545");

        let allowed =
            canonicalize("http://example.com", Transport::MoneroRpc, PlaintextPolicy::Allowed)
                .expect("insecure was allowed");
        assert_eq!(allowed, "http://example.com");
    }

    #[test]
    fn an_electrum_address_must_be_tls_and_must_name_a_port() {
        let no_port = electrum("ssl://example.com").expect_err("no port");
        assert_eq!(no_port, UrlRejection::MissingPort);

        let plaintext = electrum("http://example.com:50002").expect_err("plaintext");
        assert_eq!(plaintext, UrlRejection::UnsupportedScheme);

        let permitted = canonicalize(
            "http://127.0.0.1:50002",
            Transport::ElectrumSsl,
            PlaintextPolicy::Allowed,
        )
        .expect_err("electrum is tls only");
        assert_eq!(permitted, UrlRejection::UnsupportedScheme);
    }

    #[test]
    fn an_ipv6_literal_keeps_its_brackets_in_the_url_and_loses_them_for_the_socket() {
        let endpoint =
            Endpoint::parse(ChainId::Bitcoin, Transport::ElectrumSsl, "ssl://[2001:db8::1]:50002")
                .expect("an ipv6 electrum address");

        assert_eq!(endpoint.url(), "ssl://[2001:db8::1]:50002");
        assert_eq!(endpoint.host_port(), ("2001:db8::1", 50002));
        assert_eq!(endpoint.label().to_string(), "ssl://[2001:db8::1]:50002");
    }

    #[test]
    fn a_socket_address_without_a_port_takes_its_schemes_default() {
        let secure = Endpoint::parse(ChainId::Ethereum, Transport::WsJsonrpc, "wss://ws.example")
            .expect("a websocket endpoint");
        assert_eq!(secure.host_port(), ("ws.example", 443));

        let plain = Endpoint::parse(ChainId::Ethereum, Transport::WsJsonrpc, "ws://127.0.0.1")
            .expect("a loopback websocket endpoint");
        assert_eq!(plain.host_port(), ("127.0.0.1", 80));
    }

    #[test]
    fn bug_an_internationalized_electrum_host_becomes_the_name_dns_knows() {
        // The URL standard leaves the host of a scheme like `ssl` opaque, but DNS takes only the
        // ASCII form of RFC 5890.
        let canonical = electrum("ssl://b\u{fc}cher.example:50002").expect("a host and a port");
        assert_eq!(
            canonical, "ssl://xn--bcher-kva.example:50002",
            "the host should take the form a lookup and a certificate use"
        );
    }

    #[test]
    fn an_endpoint_joins_a_path_onto_its_canonical_url() {
        let endpoint = Endpoint::parse(
            ChainId::Monero,
            Transport::MoneroRpc,
            "https://xmr-node.cakewallet.com:18081",
        )
        .expect("a monero node");

        assert_eq!(endpoint.url(), "https://xmr-node.cakewallet.com:18081");
        assert_eq!(
            endpoint.join("/json_rpc", ""),
            "https://xmr-node.cakewallet.com:18081/json_rpc"
        );
        assert_eq!(
            endpoint.join("get_blocks.bin", ""),
            "https://xmr-node.cakewallet.com:18081/get_blocks.bin"
        );
        assert_eq!(endpoint.join("", ""), endpoint.url());
        assert!(!endpoint.is_plaintext());
        assert_eq!(endpoint.transport(), Transport::MoneroRpc);
        assert_eq!(endpoint.origin(), EndpointOrigin::Default);
        assert_eq!(endpoint.chain(), ChainId::Monero);
    }

    #[test]
    fn a_path_goes_in_front_of_the_query_the_endpoint_already_carries() {
        let keyed = Endpoint::parse(
            ChainId::Monero,
            Transport::MoneroRpc,
            "https://node.example:18081/rpc?api_key=SECRET",
        )
        .expect("a keyed node");

        assert_eq!(keyed.url(), "https://node.example:18081/rpc?api_key=SECRET");
        assert_eq!(
            keyed.join("/json_rpc", ""),
            "https://node.example:18081/rpc/json_rpc?api_key=SECRET"
        );
        assert_eq!(keyed.join("", ""), keyed.url());
    }

    #[test]
    fn a_query_is_merged_into_the_one_the_endpoint_already_carries() {
        let keyed = Endpoint::parse(
            ChainId::Monero,
            Transport::MoneroRpc,
            "https://node.example:18081/rpc?api_key=SECRET",
        )
        .expect("a keyed node");
        assert_eq!(
            keyed.join("", "module=account"),
            "https://node.example:18081/rpc?api_key=SECRET&module=account"
        );

        let plain =
            Endpoint::parse(ChainId::Ethereum, Transport::HistoryApi, "https://api.example/v2")
                .expect("a rest endpoint");
        assert_eq!(plain.join("", "module=account"), "https://api.example/v2?module=account");
        assert_eq!(plain.join("/api", ""), "https://api.example/v2/api");
    }
}
