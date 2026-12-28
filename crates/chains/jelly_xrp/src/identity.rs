use async_trait::async_trait;
use jelly_net::{Endpoint, HttpEndpoint, IDENTITY_TIMEOUT, Identity, IdentityCheck, NetError};
use serde_json::{Value, json};

use crate::method::Method;
use crate::node::request;

const MAINNET: &str = "XRP Ledger mainnet";
/// The `LedgerHashes` entry of ledgers 65,536 to 131,071, which every synced server keeps. Its last
/// hash is ledger 130,816's.
const OLD_LEDGER_HASHES: &str = "80FF75BFB4F671EBB41858C316EAF264462435E67D571AEC8C4E26FEB053C13B";
const OLD_LEDGER_HASH: &str = "499AA6071F7CDE2031F46D362654B13BC7013156A8244A894098625BCC39A977";

#[derive(Debug)]
pub(crate) struct XrpIdentity;

async fn holds_old_ledger(connection: &HttpEndpoint) -> Result<bool, NetError> {
    let params = json!({"index": OLD_LEDGER_HASHES, "ledger_index": "validated"});
    let entry = request(connection, Method::LedgerEntry, &params, Some(IDENTITY_TIMEOUT)).await?;
    if entry["validated"] != true {
        return Err(NetError::protocol(connection.label(), "missing XRP network identity"));
    }
    let last_hash =
        entry.pointer("/node/Hashes").and_then(Value::as_array).and_then(|all| all.last());
    Ok(last_hash.is_some_and(|hash| hash == OLD_LEDGER_HASH))
}

#[async_trait]
impl IdentityCheck<HttpEndpoint> for XrpIdentity {
    async fn identify(
        &self,
        _endpoint: &Endpoint,
        connection: &HttpEndpoint,
    ) -> Result<Identity, NetError> {
        let info =
            request(connection, Method::ServerInfo, &json!({}), Some(IDENTITY_TIMEOUT)).await?;
        let found = match info.pointer("/info/network_id").and_then(Value::as_u64) {
            Some(0) => None,
            Some(network_id) => Some(format!("network {network_id}")),
            // rippled leaves it out unless its config names the network, as few do.
            None if holds_old_ledger(connection).await? => None,
            None => Some(String::from("another ledger")),
        };
        Ok(found.map_or_else(
            || Identity::confirmed(MAINNET),
            |found| Identity::Mismatch { expected: String::from(MAINNET), found },
        ))
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::Transport;
    use jelly_net::{HttpClient, test_util::LoopbackHttp};

    use super::*;
    use crate::config::CHAIN;

    async fn identity_of(info: Value, entry: Value) -> Result<Identity, NetError> {
        let server = LoopbackHttp::start(move |request| {
            let call: Value = serde_json::from_str(&request.body).expect("a json request");
            let result = match call["method"].as_str() {
                Some("server_info") => json!({"info": info}),
                Some("ledger_entry") => entry.clone(),
                method => panic!("the check needs no {method:?} call"),
            };
            ("200 OK", json!({"result": result}).to_string())
        })
        .await
        .expect("a loopback server");
        let endpoint = Endpoint::parse(CHAIN, Transport::HttpJsonrpc, server.url()).unwrap();
        let client = HttpClient::new(None).expect("an http client");
        let connection = HttpEndpoint::new(client, endpoint.clone());
        XrpIdentity.identify(&endpoint, &connection).await
    }

    #[tokio::test]
    async fn bug_a_server_whose_config_names_no_network_proves_mainnet_by_an_old_ledger() {
        // Read from s1.ripple.com, xrplcluster.com, and honeycluster.io on 2026-12-28, with 254 of
        // the hashes left out.
        let entry = |last_hash: &str| {
            json!({"index": "80FF75BFB4F671EBB41858C316EAF264462435E67D571AEC8C4E26FEB053C13B",
                "ledger_index": 109_287_528, "validated": true, "status": "success", "node": {
                    "Flags": 0, "LastLedgerSequence": 130_816, "LedgerEntryType": "LedgerHashes",
                    "Hashes": ["AD230716115E26667FFDA239B9BC63499FF02A475CCD9275D8F8AEB46154558D",
                        last_hash]}})
        };
        let mainnet = "499AA6071F7CDE2031F46D362654B13BC7013156A8244A894098625BCC39A977";
        let other = "818CE6D8378E9D8EA5D676FC1BE996B8317DFB3716DED37CBEFD4C10A7B9C3F7";
        let missing = json!({"error": "entryNotFound", "error_code": 21, "validated": true,
            "ledger_index": 9_000, "status": "error"});
        let mut unvalidated = entry(mainnet);
        unvalidated["validated"] = false.into();

        let proved = identity_of(json!({}), entry(mainnet)).await.unwrap();
        assert!(matches!(proved, Identity::Confirmed { .. }), "{proved:?}");
        for entry in [entry(other), missing] {
            let refused = identity_of(json!({}), entry).await.unwrap();
            assert!(matches!(refused, Identity::Mismatch { .. }), "{refused:?}");
        }
        for entry in [unvalidated, json!({}), json!({"error": "noCurrent"})] {
            identity_of(json!({}), entry).await.expect_err("the server proves nothing");
        }
        let testnet = identity_of(json!({"network_id": 1}), entry(mainnet)).await.unwrap();
        assert!(matches!(testnet, Identity::Mismatch { .. }), "the server's own word stands");
    }
}
