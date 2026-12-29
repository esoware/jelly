use async_trait::async_trait;
use jelly_net::{Endpoint, HttpEndpoint, IDENTITY_TIMEOUT, Identity, IdentityCheck, NetError};
use serde_json::{Value, json};

use crate::method::Method;
use crate::node::request;

/// The `LedgerHashes` entry of ledgers 65,536 to 131,071, which every synced server keeps, and the
/// last hash in it.
const OLD_LEDGER_HASHES: &str = "80FF75BFB4F671EBB41858C316EAF264462435E67D571AEC8C4E26FEB053C13B";
const OLD_LEDGER_HASH: &str = "499AA6071F7CDE2031F46D362654B13BC7013156A8244A894098625BCC39A977";

#[derive(Debug)]
pub(crate) struct XrpIdentity;

#[async_trait]
impl IdentityCheck<HttpEndpoint> for XrpIdentity {
    async fn identify(
        &self,
        _endpoint: &Endpoint,
        connection: &HttpEndpoint,
    ) -> Result<Identity, NetError> {
        let result = request(connection, Method::ServerInfo, &json!({}), IDENTITY_TIMEOUT).await?;
        let mut network_id = result.pointer("/info/network_id").and_then(Value::as_u64);
        if network_id.is_none() {
            // rippled leaves it out unless its config names the network, as few do.
            let params = json!({"index": OLD_LEDGER_HASHES, "ledger_index": "validated"});
            let entry = request(connection, Method::LedgerEntry, &params, IDENTITY_TIMEOUT).await?;
            let hashes = entry.pointer("/node/Hashes").and_then(Value::as_array);
            let is_mainnet =
                hashes.and_then(|hashes| hashes.last()).is_some_and(|hash| hash == OLD_LEDGER_HASH);
            network_id = is_mainnet.then_some(0);
        }
        let network_id = network_id.ok_or_else(|| {
            NetError::protocol(connection.label(), "missing XRP network identity")
        })?;
        if network_id == 0 {
            Ok(Identity::confirmed("XRP Ledger mainnet"))
        } else {
            Ok(Identity::Mismatch {
                expected: String::from("XRP Ledger mainnet"),
                found: format!("network {network_id}"),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::Transport;
    use jelly_net::{HttpClient, test_util::LoopbackHttp};

    use super::*;
    use crate::config::CHAIN;

    #[tokio::test]
    async fn bug_a_server_whose_config_names_no_network_proves_mainnet_by_an_old_ledger() {
        let other = "818CE6D8378E9D8EA5D676FC1BE996B8317DFB3716DED37CBEFD4C10A7B9C3F7";
        for (last_hash, is_mainnet) in [(OLD_LEDGER_HASH, true), (other, false)] {
            let server = LoopbackHttp::start(move |_| {
                let hashes = json!([other, last_hash]);
                ("200 OK", json!({"result":{"info":{},"node":{"Hashes":hashes}}}).to_string())
            })
            .await
            .unwrap();
            let endpoint = Endpoint::parse(CHAIN, Transport::HttpJsonrpc, server.url()).unwrap();
            let connection = HttpEndpoint::new(HttpClient::new(None).unwrap(), endpoint.clone());
            let identity = XrpIdentity.identify(&endpoint, &connection).await;
            assert_eq!(matches!(identity, Ok(Identity::Confirmed { .. })), is_mainnet);
        }
    }
}
