use jelly_core::EndpointLabel;
use jelly_net::{
    Endpoint, HttpClient, HttpRequest, IDENTITY_TIMEOUT, Identity, JsonRpcRequest, NetError,
    json_rpc_decode,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const MAINNET: &str = "mainnet";

/// Forks of Monero call their own network `mainnet` too.
const GENESIS_BLOCK_ID: &str = "418015bb9ae982a1975da7d79277c2705727a56894ba0fb246adaabb1f4632e3";

#[derive(Debug, Deserialize)]
struct Info {
    status: String,
    nettype: Option<String>,
    height: Option<u64>,
}

pub(crate) async fn identify(
    client: &HttpClient,
    endpoint: &Endpoint,
) -> Result<Identity, NetError> {
    let info: Info = ask(client, endpoint, "get_info", &[(); 0]).await?;
    let verdict = verdict(endpoint.label(), &info)?;
    if matches!(verdict, Identity::Mismatch { .. }) {
        return Ok(verdict);
    }
    let genesis: String = ask(client, endpoint, "on_get_block_hash", &[0]).await?;
    if genesis == GENESIS_BLOCK_ID {
        Ok(verdict)
    } else {
        Ok(Identity::Mismatch { expected: GENESIS_BLOCK_ID.to_owned(), found: genesis })
    }
}

async fn ask<T: DeserializeOwned>(
    client: &HttpClient,
    endpoint: &Endpoint,
    method: &str,
    params: &(impl Serialize + Sync),
) -> Result<T, NetError> {
    let request = JsonRpcRequest::new(1, method, params)?;
    let body = client
        .send(
            endpoint,
            "/json_rpc",
            HttpRequest::post_json(request.as_str()).with_timeout(IDENTITY_TIMEOUT),
        )
        .await?
        .into_body()?;
    json_rpc_decode(endpoint.label(), &body)
}

/// monerod has reported `nettype` since 2018, so a daemon that omits it proves nothing.
fn verdict(endpoint: &EndpointLabel, info: &Info) -> Result<Identity, NetError> {
    if info.status != "OK" {
        return Err(NetError::protocol(endpoint, "get_info did not report OK"));
    }
    match info.nettype.as_deref() {
        Some(MAINNET) => Ok(Identity::confirmed(format!(
            "monero mainnet at height {}",
            info.height.unwrap_or_default()
        ))),
        Some(other) => {
            Ok(Identity::Mismatch { expected: MAINNET.to_owned(), found: other.to_owned() })
        }
        None => Err(NetError::protocol(endpoint, "the daemon did not report its network type")),
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;

    use super::*;

    fn info(json: &str) -> Info {
        serde_json::from_str(json).expect("the fixture parses")
    }

    #[test]
    fn a_mainnet_daemon_is_confirmed_and_any_other_network_is_named() {
        assert_eq!(
            verdict(&endpoint(), &info(r#"{"status":"OK","nettype":"mainnet","height":3000000}"#))
                .unwrap(),
            Identity::confirmed("monero mainnet at height 3000000")
        );
        assert_eq!(
            verdict(&endpoint(), &info(r#"{"status":"OK","nettype":"stagenet","height":1}"#))
                .unwrap(),
            Identity::Mismatch { expected: "mainnet".to_owned(), found: "stagenet".to_owned() }
        );
    }

    #[test]
    fn a_daemon_that_names_no_network_fails_rather_than_confirming_or_mismatching() {
        for body in [r#"{"status":"OK"}"#, r#"{"status":"OK","nettype":null,"height":3000000}"#] {
            let error =
                verdict(&endpoint(), &info(body)).expect_err("a missing network proves nothing");
            assert!(
                matches!(
                    error,
                    NetError::Protocol { detail: "the daemon did not report its network type", .. }
                ),
                "{body}: {error}"
            );
        }
    }

    #[test]
    fn a_daemon_that_does_not_report_ok_fails_rather_than_confirming() {
        let error = verdict(&endpoint(), &info(r#"{"status":"BUSY","nettype":"mainnet"}"#))
            .expect_err("a busy daemon proves nothing");
        assert!(matches!(error, NetError::Protocol { .. }), "{error}");
    }
}
