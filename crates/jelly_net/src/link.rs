use std::fmt;
use std::time::Duration;

use jelly_core::EndpointLabel;
use url::{Host, Url};

use crate::error::NetError;
use crate::http::{HttpClient, HttpRequest};

const IPFS_GATEWAY: &str = "https://ipfs.io/ipfs/";

/// A link from someone with no standing, such as the issuer of a token. It may name only a
/// public web server, so it can't reach into the user's own network.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicLink {
    url: Url,
    label: EndpointLabel,
}

impl PublicLink {
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        let url = match trimmed.strip_prefix("ipfs://") {
            Some(path) => {
                let path = path.strip_prefix("ipfs/").unwrap_or(path);
                Url::parse(&format!("{IPFS_GATEWAY}{path}")).ok()?
            }
            None => Url::parse(trimmed).ok()?,
        };
        let is_public_host = match url.host()? {
            Host::Domain(host) => {
                let host = host.trim_end_matches('.');
                host.contains('.')
                    && !["localhost", "local", "internal", "lan", "home.arpa"]
                        .iter()
                        .any(|zone| host.strip_suffix(zone).is_some_and(|rest| rest.ends_with('.')))
            }
            Host::Ipv4(_) | Host::Ipv6(_) => false,
        };
        let is_plain =
            url.username().is_empty() && url.password().is_none() && url.port().is_none();
        if url.scheme() != "https" || !is_public_host || !is_plain {
            return None;
        }
        let label = EndpointLabel::new("https", url.host_str()?, None);
        Some(Self { url, label })
    }

    pub fn host(&self) -> &str {
        self.label.host()
    }
}

impl fmt::Debug for PublicLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PublicLink").field("label", &self.label).finish_non_exhaustive()
    }
}

impl HttpClient {
    pub async fn fetch(
        &self,
        link: &PublicLink,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Vec<u8>, NetError> {
        let request = HttpRequest::get(timeout).with_max_bytes(max_bytes);
        self.send_public(&link.label, &link.url, request).await?.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hyper_util::client::proxy::matcher::Matcher;
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio::net::TcpListener;

    use super::*;
    use crate::credentials::Credentials;
    use crate::proxy::HttpRoute;

    #[test]
    fn a_link_names_a_public_web_server_over_tls() {
        for public in [
            "https://tether.to/usdt-ton.json",
            " https://cdn.dogs.dev/dogs.json?v=2 ",
            "ipfs://bafkreibcglldkfdekdkxgumlveoe6qv3pbiceypkwtli33clbzul7leo4m",
        ] {
            assert!(PublicLink::parse(public).is_some(), "{public}");
        }
        for refused in [
            "",
            "token.json",
            "http://tether.to/usdt-ton.json",
            "file:///etc/passwd",
            "data:application/json,{}",
            "https://localhost/a.json",
            "https://printer.local/a.json",
            "https://db.internal./a.json",
            "https://127.0.0.1/a.json",
            "https://2130706433/a.json",
            "https://[::1]/a.json",
            "https://user:secret@tether.to/a.json",
            "https://tether.to:8443/a.json",
        ] {
            assert_eq!(PublicLink::parse(refused), None, "{refused}");
        }
    }

    #[test]
    fn an_ipfs_link_goes_through_the_gateway_with_or_without_its_own_prefix() {
        for link in ["ipfs://cid/logo.png", "ipfs://ipfs/cid/logo.png"] {
            let link = PublicLink::parse(link).unwrap();
            assert_eq!(link.url.as_str(), "https://ipfs.io/ipfs/cid/logo.png");
        }
    }

    #[tokio::test]
    async fn a_name_that_points_into_the_users_network_is_never_connected_to() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let link = PublicLink {
            url: Url::parse(&format!("https://localhost:{port}/a.json")).unwrap(),
            label: EndpointLabel::new("https", "localhost", None),
        };
        // A system proxy that covers no host or skips this one leaves the connection direct.
        let skipping = Matcher::builder().all("http://proxy.example").no("localhost").build();
        for route in [
            HttpRoute::Direct,
            HttpRoute::System(Arc::new(Matcher::builder().build())),
            HttpRoute::System(Arc::new(skipping)),
        ] {
            let client = HttpClient::routed(route).unwrap();
            tokio::select! {
                fetched = client.fetch(&link, Duration::from_secs(5), 100) => {
                    fetched.unwrap_err();
                }
                _ = listener.accept() => panic!("a private address was connected to"),
            }
        }
    }

    #[tokio::test]
    async fn a_link_goes_through_the_system_proxy_the_client_was_built_with() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let matcher =
            Matcher::builder().all(format!("http://us%40er:100%25%3Aoff@{address}")).build();
        let client = HttpClient::routed(HttpRoute::System(Arc::new(matcher))).unwrap();
        let link = PublicLink::parse("https://issuer.example/a.json").unwrap();
        let asked = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(stream).lines();
            let mut head = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap().filter(|line| !line.is_empty())
            {
                head.push(line.to_ascii_lowercase());
            }
            head
        };
        let limit = Duration::from_secs(5);
        let (fetched, head) =
            tokio::join!(client.fetch(&link, limit, 100), tokio::time::timeout(limit, asked));
        fetched.unwrap_err();
        let head = head.expect("the proxy is asked");
        assert_eq!(head[0], "connect issuer.example:443 http/1.1");
        let credentials =
            Credentials { username: "us@er".to_owned(), password: "100%:off".to_owned() };
        let expected = format!("proxy-authorization: {}", credentials.basic()).to_ascii_lowercase();
        assert!(head.contains(&expected), "{head:?}");
    }

    #[test]
    fn a_link_prints_only_its_host() {
        let link = PublicLink::parse("https://tether.to/a?key=secret").unwrap();
        let printed = format!("{link:?}");
        assert!(printed.contains("tether.to") && !printed.contains("secret"), "{printed}");
    }
}
