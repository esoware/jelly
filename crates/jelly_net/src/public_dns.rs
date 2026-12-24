use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::net::lookup_host;

/// Drops every address on the user's own machine or network, so a public name that points at one
/// leads nowhere.
///
/// It runs at each connection, so an answer that changes after a check has nothing to gain.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found = lookup_host((name.as_str(), 0)).await?;
            let public: Vec<SocketAddr> = found.filter(|address| is_public(address.ip())).collect();
            if public.is_empty() {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
            }
            Ok::<Addrs, _>(Box::new(public.into_iter()))
        })
    }
}

fn is_public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => match address.segments() {
            // A NAT64 gateway reaches the IPv4 address in the last two, RFC 6052.
            [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
                is_public_v4(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low)))
            }
            // These also carry an IPv4 address: the deprecated IPv4-compatible form, which holds
            // `::` and `::1` too, a network's own NAT64 prefix from RFC 8215, and 6to4.
            [0, 0, 0, 0, 0, 0, _, _] | [0x64, 0xff9b, 1, ..] | [0x2002, ..] => false,
            _ => {
                !(address.is_multicast()
                    || address.is_unique_local()
                    || address.is_unicast_link_local())
            }
        },
    }
}

/// 198.18.0.0/15 stays, because VPN clients answer every name from it and route it out.
fn is_public_v4(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    let is_carrier_shared = first == 100 && (64..128).contains(&second);
    // The user's own end of DS-Lite and 464XLAT, RFC 7335.
    let is_translation_client = matches!(address.octets(), [192, 0, 0, 0..8]);
    !(first == 0
        || is_carrier_shared
        || is_translation_client
        || address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_multicast())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_outside_the_users_own_network_are_public() {
        for public in
            ["1.1.1.1", "198.18.0.7", "100.128.0.1", "2606:4700::1111", "64:ff9b::101:101"]
        {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
        for private in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:192.168.1.1",
            "::192.168.1.1",
            "64:ff9b::c0a8:101",
            "64:ff9b:1::c0a8:101",
            "2002:c0a8:101::1",
            "fd00::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
    }

    #[test]
    fn bug_the_address_a_machine_gives_itself_on_an_ipv6_only_network_is_not_public() {
        // RFC 7335: 192.0.0.0/29 numbers the user's end of DS-Lite and 464XLAT.
        for private in ["192.0.0.1", "192.0.0.2"] {
            assert!(
                !is_public(private.parse().unwrap()),
                "{private} is the user's own machine, so a public name should not reach it"
            );
        }
    }

    #[tokio::test]
    async fn a_name_with_only_local_addresses_does_not_resolve() {
        assert!(PublicResolver.resolve("localhost".parse().unwrap()).await.is_err());
    }
}
