use jelly_core::{KeyKind, Transport};

use crate::common::ENTRIES;

#[test]
fn every_network_declares_the_same_keys_uris_transports_and_capabilities() {
    for entry in ENTRIES {
        let spec = entry.spec();
        let chain = spec.chain;
        assert_eq!(
            spec.slip44, 60,
            "{chain}: Ethereum's coin type, so a seed has one address everywhere"
        );
        assert_eq!(spec.key_kind, KeyKind::Secp256k1, "{chain}");
        assert_eq!(spec.default_path, "m/44'/60'/0'/0/{index}", "{chain}");
        assert!(spec.script_kinds.is_empty(), "{chain}");
        assert_eq!(spec.default_script, None, "{chain}");
        assert_eq!(spec.resolve_script(Some(44), None).unwrap(), None, "{chain}");
        assert_eq!(spec.fee_rate_unit, None, "{chain}: gas is not priced by size");
        assert_eq!(
            spec.uri_scheme, "ethereum",
            "{chain}: EIP-681 names every EVM network ethereum"
        );
        assert_eq!(
            spec.transports,
            [Transport::HttpJsonrpc, Transport::WsJsonrpc, Transport::HistoryApi],
            "{chain}"
        );
        assert_eq!(spec.primary_transport, Transport::HttpJsonrpc, "{chain}");
        assert_eq!(spec.transport_for("wss://node.invalid"), Transport::WsJsonrpc, "{chain}");
        assert_eq!(
            (spec.can_bump_fee, spec.can_cancel, spec.has_subaddresses, spec.needs_account_key),
            (true, true, false, false),
            "{chain}: a fee bump, a cancel, no subaddresses, and a scan from public data"
        );
    }
}
