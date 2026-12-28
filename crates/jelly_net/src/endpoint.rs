use std::borrow::Cow;
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use jelly_core::{ChainId, EndpointLabel, SpkiPin, Transport, wire_enum};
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
    /// For a Tor route, which encrypts everything on its way to an onion service. It hands any
    /// other name to an exit, `.i2p` included.
    LoopbackOrOnion,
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
    note: Option<String>,
    is_plaintext: bool,
    label: EndpointLabel,
    port: u16,
    shipped_pin: Option<SpkiPin>,
    min_interval: Option<Duration>,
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
            note: None,
            is_plaintext: parts.is_plaintext,
            label: EndpointLabel::new(parts.scheme, &parts.host, parts.named_port),
            port: parts.port,
            shipped_pin: None,
            min_interval: None,
        })
    }

    #[must_use]
    pub(crate) fn with_note(mut self, note: Option<String>) -> Self {
        self.note = note;
        self
    }

    /// The key an Electrum server had when this version of Jelly was made.
    #[must_use]
    pub const fn with_shipped_pin(mut self, pin: Option<SpkiPin>) -> Self {
        self.shipped_pin = pin;
        self
    }

    /// How far apart its requests go out, one at a time.
    #[must_use]
    pub const fn with_min_interval(mut self, min_interval: Option<Duration>) -> Self {
        self.min_interval = min_interval;
        self
    }

    #[must_use]
    pub const fn with_origin(mut self, origin: EndpointOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// Sends its requests to `stand_in` and keeps its label.
    #[cfg(feature = "test-util")]
    #[must_use]
    pub fn served_by(self, stand_in: &Self) -> Self {
        Self { url: stand_in.url.clone(), is_plaintext: stand_in.is_plaintext, ..self }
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

    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    pub(crate) const fn min_interval(&self) -> Option<Duration> {
        self.min_interval
    }

    pub const fn is_plaintext(&self) -> bool {
        self.is_plaintext
    }

    pub const fn label(&self) -> &EndpointLabel {
        &self.label
    }

    pub(crate) const fn shipped_pin(&self) -> Option<SpkiPin> {
        self.shipped_pin
    }

    /// What a pin is stored under, along with the chain.
    pub fn host_port(&self) -> (&str, u16) {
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

    let is_electrum = transport == Transport::ElectrumSsl;
    let is_plaintext = match parsed.scheme() {
        "https" | "wss" | "ssl" | "tls" => false,
        "http" | "ws" if !is_electrum => true,
        "tcp" if is_electrum => true,
        _ => return Err(UrlRejection::UnsupportedScheme),
    };

    let raw_host = parsed.host_str().ok_or(UrlRejection::MissingHost)?;
    let named_host = dns_host(raw_host).map_err(|_| UrlRejection::Unparsable)?;
    let host = named_host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    let can_be_plaintext = match plaintext {
        PlaintextPolicy::LoopbackOnly => is_loopback(&host),
        PlaintextPolicy::LoopbackOrOnion => is_loopback(&host) || is_in_zone(&host, "onion"),
        PlaintextPolicy::Allowed => true,
    };
    if is_plaintext && !can_be_plaintext {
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

/// The URL standard percent-encodes `ssl` and `socks5h` hosts. DNS and TLS take RFC 5890 ASCII.
pub(crate) fn dns_host(host: &str) -> Result<Cow<'_, str>, ParseError> {
    if host.contains('%') {
        Ok(Cow::Owned(Host::parse(host)?.to_string()))
    } else {
        Ok(Cow::Borrowed(host))
    }
}

const fn scheme_of(transport: Transport, is_plaintext: bool) -> &'static str {
    match (transport, is_plaintext) {
        (Transport::ElectrumSsl, false) => "ssl",
        (Transport::ElectrumSsl, true) => "tcp",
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

pub(crate) fn is_loopback(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|address| address.is_loopback())
}

/// A name only Tor or I2P resolves.
pub(crate) fn is_hidden_service(host: &str) -> bool {
    is_in_zone(host, "onion") || is_in_zone(host, "i2p")
}

fn is_in_zone(host: &str, zone: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host);
    host.rsplit_once('.')
        .is_some_and(|(name, last)| !name.is_empty() && last.eq_ignore_ascii_case(zone))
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
    fn an_electrum_address_names_a_port_and_is_plaintext_only_as_tcp() {
        let no_port = electrum("ssl://example.com").expect_err("no port");
        assert_eq!(no_port, UrlRejection::MissingPort);
        let no_port = electrum("tcp://127.0.0.1").expect_err("no port");
        assert_eq!(no_port, UrlRejection::MissingPort);

        assert_eq!(electrum("tcp://127.0.0.1:50001").expect("loopback"), "tcp://127.0.0.1:50001");
        let lan = "tcp://192.168.1.10:50001";
        assert_eq!(electrum(lan).expect_err("plaintext"), UrlRejection::PlaintextNotAllowed);
        let allowed = canonicalize(lan, Transport::ElectrumSsl, PlaintextPolicy::Allowed);
        assert_eq!(allowed.expect("insecure was allowed"), lan);

        for (url, transport) in [
            ("http://127.0.0.1:50002", Transport::ElectrumSsl),
            ("ws://127.0.0.1:50002", Transport::ElectrumSsl),
            ("tcp://127.0.0.1:8545", Transport::HttpJsonrpc),
        ] {
            let refused = canonicalize(url, transport, PlaintextPolicy::Allowed).expect_err(url);
            assert_eq!(refused, UrlRejection::UnsupportedScheme, "{url}");
        }
    }

    #[test]
    fn only_a_real_onion_host_counts_as_one() {
        let is_hidden = |url: &str, transport| {
            Endpoint::parse_with(ChainId::Bitcoin, transport, url, PlaintextPolicy::Allowed)
                .is_ok_and(|endpoint| is_hidden_service(endpoint.label().host()))
        };
        for (url, transport) in [
            ("https://example.onion", Transport::HttpJsonrpc),
            ("http://example.i2p", Transport::MoneroRpc),
            ("https://example.onion:443", Transport::HttpJsonrpc),
            ("tcp://sub.EXAMPLE.Onion:50001", Transport::ElectrumSsl),
            ("ssl://example.onion.:50002", Transport::ElectrumSsl),
        ] {
            assert!(is_hidden(url, transport), "{url}");
        }
        for (url, transport) in [
            ("https://example.org/foo.onion:443", Transport::HttpJsonrpc),
            ("https://example.org?host=a.onion", Transport::HttpJsonrpc),
            ("https://user.onion@example.org", Transport::HttpJsonrpc),
            ("https://example.onion.org", Transport::HttpJsonrpc),
            ("https://onion", Transport::HttpJsonrpc),
            ("https://[fe80::1%25foo.onion]", Transport::HttpJsonrpc),
            ("ssl://example.org%00.onion:50002", Transport::ElectrumSsl),
            ("ssl://example.org%20.onion:50002", Transport::ElectrumSsl),
            ("https://example.org\0.onion", Transport::HttpJsonrpc),
            ("https://example.org .onion", Transport::HttpJsonrpc),
        ] {
            assert!(!is_hidden(url, transport), "{url}");
        }
    }

    #[test]
    fn plaintext_to_an_onion_host_is_encrypted_only_by_tor() {
        let onion = "http://example.onion:18081";
        let parse = |policy| canonicalize(onion, Transport::MoneroRpc, policy);
        assert_eq!(parse(PlaintextPolicy::LoopbackOnly), Err(UrlRejection::PlaintextNotAllowed));
        assert_eq!(parse(PlaintextPolicy::LoopbackOrOnion), Ok(onion.to_owned()));
        let i2p = "http://example.i2p:18081";
        assert_eq!(
            canonicalize(i2p, Transport::MoneroRpc, PlaintextPolicy::LoopbackOrOnion),
            Err(UrlRejection::PlaintextNotAllowed)
        );
        let endpoint = Endpoint::parse_with(
            ChainId::Monero,
            Transport::MoneroRpc,
            onion,
            PlaintextPolicy::LoopbackOrOnion,
        );
        assert!(endpoint.expect("an onion host").is_plaintext(), "the dialer must not start tls");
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
