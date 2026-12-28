use jelly_core::{Transport, random_bytes};

use crate::endpoint::{Endpoint, EndpointOrigin};

/// Each shipped Electrum list ends in its two oldest server builds.
const OLDEST_BUILDS: usize = 2;

/// Mixes the shipped servers, so that no operator sees the addresses of every wallet. What answers
/// first keeps its place, since health ranks before order.
///
/// `endpoints` is in the registry's order, with the user's own rows first. Those stay, and so do
/// the RPC providers of the other chains, which are listed by how well they serve a wallet.
pub(crate) fn shuffle_defaults(transport: Transport, endpoints: &mut [Endpoint]) {
    let kept_last = match transport {
        Transport::ElectrumSsl => OLDEST_BUILDS,
        Transport::MoneroRpc => 0,
        Transport::HttpJsonrpc
        | Transport::WsJsonrpc
        | Transport::Blockbook
        | Transport::TronHttp
        | Transport::FeeApi
        | Transport::HistoryApi => return,
    };
    let shipped = endpoints.partition_point(|row| row.origin() != EndpointOrigin::Default);
    let end = endpoints.len().saturating_sub(kept_last).max(shipped);
    endpoints[shipped..end]
        .sort_by_cached_key(|_| random_bytes::<8>().map_or([0; 8], |bytes| *bytes));
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use jelly_core::ChainId;

    use super::*;

    fn rows(chain: ChainId, transport: Transport, scheme: &str) -> Vec<Endpoint> {
        let row = |name: &str, origin| {
            let url = format!("{scheme}://{name}.invalid:50002");
            Endpoint::parse(chain, transport, &url).expect("a url").with_origin(origin)
        };
        let shipped = (0..8).map(|index| row(&format!("s{index}"), EndpointOrigin::Default));
        [row("pinned", EndpointOrigin::Pinned), row("own", EndpointOrigin::User)]
            .into_iter()
            .chain(shipped)
            .collect()
    }

    #[test]
    fn bug_only_the_newer_shipped_servers_change_places() {
        for (chain, transport, scheme, kept_last) in [
            (ChainId::Bitcoin, Transport::ElectrumSsl, "ssl", 2),
            (ChainId::Monero, Transport::MoneroRpc, "https", 0),
            (ChainId::Ethereum, Transport::HttpJsonrpc, "https", 8),
        ] {
            let listed = rows(chain, transport, scheme);
            let mut firsts = BTreeSet::new();
            for _ in 0..200 {
                let mut shuffled = listed.clone();
                shuffle_defaults(transport, &mut shuffled);
                assert_eq!(shuffled[..2], listed[..2], "{chain:?}: the user's own rows");
                let end = listed.len() - kept_last;
                assert_eq!(shuffled[end..], listed[end..], "{chain:?}: what stays last");
                firsts.insert(shuffled[2].url().to_owned());
                let sorted = |rows: &[Endpoint]| -> BTreeSet<String> {
                    rows.iter().map(|row| row.url().to_owned()).collect()
                };
                assert_eq!(sorted(&shuffled), sorted(&listed));
            }
            assert_eq!(firsts.len(), (8 - kept_last).max(1), "{chain:?}: {firsts:?}");
        }
    }

    #[test]
    fn a_list_with_nothing_newer_keeps_its_order() {
        let listed = rows(ChainId::Bitcoin, Transport::ElectrumSsl, "ssl");
        for count in 0..=4 {
            let mut shuffled = listed[..count].to_vec();
            shuffle_defaults(Transport::ElectrumSsl, &mut shuffled);
            assert_eq!(shuffled, listed[..count]);
        }
    }
}
