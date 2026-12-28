use std::iter::repeat;

use hyper_util::client::proxy::matcher::Matcher;
use windows_registry::CURRENT_USER;

use crate::proxy::{NO_SUCH_PROXY, followable, variable};

const INTERNET_SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

#[derive(Default)]
struct Settings {
    is_enabled: bool,
    server: String,
    bypass: String,
    script: String,
}

#[derive(Default)]
struct Variables {
    all: String,
    http: String,
    https: String,
    no: String,
}

/// hyper-util's own reader takes a proxy per protocol, and a script, for no proxy at all.
pub(crate) fn matcher() -> Matcher {
    let variables = Variables {
        all: variable("ALL_PROXY"),
        http: variable("HTTP_PROXY"),
        https: variable("HTTPS_PROXY"),
        no: variable("NO_PROXY"),
    };
    let settings = CURRENT_USER.open(INTERNET_SETTINGS).map_or_default(|key| {
        let text = |name| key.get_string(name).unwrap_or_default();
        Settings {
            is_enabled: key.get_u32("ProxyEnable").is_ok_and(|flag| flag != 0),
            server: text("ProxyServer"),
            bypass: text("ProxyOverride"),
            script: text("AutoConfigURL"),
        }
    });
    matcher_of(variables, &settings)
}

/// Only a browser can run a script, so without another proxy it leads nowhere rather than direct.
fn matcher_of(variables: Variables, settings: &Settings) -> Matcher {
    let Variables { all, http, https, no } = variables;
    let [all, http, https] = [all, http, https].map(followable);
    let ([named_http, named_https], named_no) = if settings.is_enabled {
        (addresses(&settings.server), bypassed(&settings.bypass))
    } else {
        Default::default()
    };
    let scripted = if settings.script.is_empty() { "" } else { NO_SUCH_PROXY };
    Matcher::builder()
        .http(first_named([&http, &named_http, &all, scripted]))
        .https(first_named([&https, &named_https, &all, scripted]))
        .no(first_named([&no, &named_no]))
        .build()
}

fn first_named<const COUNT: usize>(values: [&str; COUNT]) -> &str {
    values.into_iter().find(|value| !value.is_empty()).unwrap_or_default()
}

/// The proxy for `http` and the one for `https`.
///
/// The setting is one address for every protocol or a list such as
/// `http=a:80;https=b:81;socks=c:1080`. Windows connects directly for a protocol the list leaves
/// out, and reads `https=` as a plain proxy that tunnels.
fn addresses(server: &str) -> [String; 2] {
    let entries = || server.split([';', ' ', '\t', '\r', '\n']).filter(|entry| !entry.is_empty());
    let named = |protocol: &str| {
        entries().find_map(|entry| {
            let (name, address) = entry.split_once('=')?;
            (name.eq_ignore_ascii_case(protocol) && !address.is_empty()).then_some(address)
        })
    };
    let is_per_protocol = |entry: &str| {
        entry.split_once('=').is_some_and(|(name, _)| {
            ["http", "https", "ftp", "gopher", "socks"]
                .iter()
                .any(|protocol| name.eq_ignore_ascii_case(protocol))
        })
    };
    ["http", "https"].map(|protocol| {
        let address = named(protocol)
            .or_else(|| entries().find(|entry| !is_per_protocol(entry)))
            .map(ToOwned::to_owned)
            .or_else(|| {
                let address = named("socks")?;
                let has_scheme = address.contains("://");
                Some(if has_scheme { address.to_owned() } else { format!("socks5h://{address}") })
            })
            .unwrap_or_default();
        followable(address)
    })
}

/// `10.*;*.example` as the list of networks and domains a [`Matcher`] reads.
fn bypassed(overrides: &str) -> String {
    let entries = overrides.split(';').map(|entry| {
        let entry = entry.trim();
        let parts: Vec<&str> = entry.split('.').collect();
        let known = parts.iter().take_while(|part| part.parse::<u8>().is_ok()).count();
        let is_network = (1..4).contains(&known)
            && known < parts.len()
            && parts[known..].iter().all(|&part| part == "*");
        if !is_network {
            return entry.replace("*.", "");
        }
        let octets: Vec<&str> = parts[..known].iter().copied().chain(repeat("0")).take(4).collect();
        format!("{}/{}", octets.join("."), known * 8)
    });
    entries.collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use jelly_core::{ChainId, Transport};
    use url::Url;

    use super::*;
    use crate::endpoint::Endpoint;
    use crate::error::NetError;
    use crate::proxy::Route;

    fn read(settings: &Settings) -> Route {
        Route::System(matcher_of(Variables::default(), settings).into())
    }

    fn enabled(server: &str) -> Settings {
        Settings { is_enabled: true, server: server.to_owned(), ..Settings::default() }
    }

    fn proxy(route: &Route, target: &str) -> Result<Option<String>, NetError> {
        let target = Url::parse(target).expect("a url");
        Ok(route.proxy_for(&target)?.map(|proxy| proxy.to_string()))
    }

    const TLS: &str = "https://node.example:50002";
    const PLAINTEXT: &str = "http://node.example:8545";

    #[test]
    fn bug_a_proxy_per_protocol_is_never_read_as_no_proxy() {
        for (server, tls, plaintext) in [
            (
                "http=127.0.0.1:8080;https=127.0.0.1:8443",
                "http://127.0.0.1:8443/",
                "http://127.0.0.1:8080/",
            ),
            (
                "http=127.0.0.1:8080;https=127.0.0.1:8443;socks=127.0.0.1:9050",
                "http://127.0.0.1:8443/",
                "http://127.0.0.1:8080/",
            ),
            ("socks=127.0.0.1:9050", "socks5h://127.0.0.1:9050/", "socks5h://127.0.0.1:9050/"),
            (
                "ftp=127.0.0.1:21 SOCKS=127.0.0.1:9050",
                "socks5h://127.0.0.1:9050/",
                "socks5h://127.0.0.1:9050/",
            ),
            (
                "us:e=r@127.0.0.1:3128",
                "http://us:e%3Dr@127.0.0.1:3128/",
                "http://us:e%3Dr@127.0.0.1:3128/",
            ),
            ("127.0.0.1:3128", "http://127.0.0.1:3128/", "http://127.0.0.1:3128/"),
        ] {
            let route = read(&enabled(server));
            for (target, expected) in [(TLS, tls), (PLAINTEXT, plaintext)] {
                let found = proxy(&route, target).expect(server);
                assert_eq!(found.as_deref(), Some(expected), "{server} for {target}");
            }
        }
    }

    #[test]
    fn a_protocol_the_list_leaves_out_goes_direct_as_in_windows() {
        let route = read(&enabled("http=127.0.0.1:8080"));
        assert_eq!(proxy(&route, TLS).expect("a route"), None);
        assert!(proxy(&route, PLAINTEXT).expect("a route").is_some());
    }

    #[test]
    fn a_setting_jelly_cannot_follow_is_refused_rather_than_bypassed() {
        let scripted =
            Settings { script: "http://wpad.example/proxy.pac".to_owned(), ..Settings::default() };
        for settings in [scripted, enabled("https=proxy{1}")] {
            proxy(&read(&settings), TLS).expect_err("not a direct route");
        }
        let off = Settings { server: "127.0.0.1:3128".to_owned(), ..Settings::default() };
        assert_eq!(proxy(&read(&off), TLS).expect("a proxy that is off"), None);
    }

    #[test]
    fn bug_a_variable_jelly_cannot_read_is_refused_rather_than_bypassed() {
        for address in [
            "\"http://proxy.example:3128\"",
            "http://proxy.example:3128 ",
            "http:/proxy.example:3128",
            "http://proxy.example:31280000",
            "socks5a://proxy.example:1080",
            "http://user:pass word@proxy.example:3128",
            "http://user:pass|word@proxy.example:3128",
        ] {
            let variables = Variables { all: address.to_owned(), ..Variables::default() };
            let route = Route::System(matcher_of(variables, &Settings::default()).into());
            for target in [TLS, PLAINTEXT] {
                proxy(&route, target).expect_err(address);
            }
        }
    }

    #[test]
    fn a_variable_goes_before_the_setting_for_its_protocol() {
        let variables =
            Variables { https: "http://variable.example:1".to_owned(), ..Variables::default() };
        let route = Route::System(matcher_of(variables, &enabled("setting.example:2")).into());
        assert_eq!(
            proxy(&route, TLS).expect("a route").as_deref(),
            Some("http://variable.example:1/")
        );
        assert_eq!(
            proxy(&route, PLAINTEXT).expect("a route").as_deref(),
            Some("http://setting.example:2/")
        );
    }

    #[test]
    fn a_host_windows_bypasses_the_proxy_for_goes_direct() {
        let settings =
            Settings { bypass: "10.*; 192.168.*.*;*.lan;<local>".to_owned(), ..enabled("p:80") };
        let route = read(&settings);
        for (host, is_direct) in [
            ("10.1.2.3", true),
            ("192.168.1.4", true),
            ("node.lan", true),
            ("192.169.1.4", false),
            ("node.example", false),
        ] {
            let endpoint = Endpoint::parse(
                ChainId::Bitcoin,
                Transport::ElectrumSsl,
                &format!("ssl://{host}:50002"),
            )
            .expect(host);
            let found = route.socket_hop(&endpoint).expect(host);
            assert_eq!(found.is_none(), is_direct, "{host}");
        }
    }
}
