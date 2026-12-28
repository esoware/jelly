use jelly_core::EndpointLabel;
use jelly_net::{IDENTITY_TIMEOUT, Identity, NetError};
use serde_json::json;
use tokio::time::timeout;

use crate::daemon::{DaemonEndpoint, SMALL_ANSWER_BYTES};
use crate::rpc::TipAnswer;

const MAINNET: &str = "mainnet";

/// Forks of Monero call their own network `mainnet` too.
const GENESIS_BLOCK_ID: &str = "418015bb9ae982a1975da7d79277c2705727a56894ba0fb246adaabb1f4632e3";

pub(crate) async fn identify(daemon: &DaemonEndpoint) -> Result<Identity, NetError> {
    let asked = async {
        let info = daemon.json_rpc("get_info", &json!({}), SMALL_ANSWER_BYTES).await?;
        let verdict = verdict(daemon.label(), &info)?;
        if matches!(verdict, Identity::Mismatch { .. }) {
            return Ok(verdict);
        }
        let genesis: String =
            daemon.json_rpc("on_get_block_hash", &json!([0]), SMALL_ANSWER_BYTES).await?;
        if genesis == GENESIS_BLOCK_ID {
            Ok(verdict)
        } else {
            Ok(Identity::Mismatch { expected: GENESIS_BLOCK_ID.to_owned(), found: genesis })
        }
    };
    timeout(IDENTITY_TIMEOUT, asked)
        .await
        .unwrap_or_else(|_| Err(NetError::timed_out(daemon.label(), IDENTITY_TIMEOUT)))
}

/// monerod has reported `nettype` since 2018, so a daemon that omits it proves nothing.
fn verdict(endpoint: &EndpointLabel, info: &TipAnswer) -> Result<Identity, NetError> {
    if info.status != "OK" {
        return Err(NetError::protocol(endpoint, "get_info did not report OK"));
    }
    match info.nettype.as_deref() {
        Some(MAINNET) => {
            Ok(Identity::confirmed(format!("monero mainnet at height {}", info.height)))
        }
        Some(other) => {
            Ok(Identity::Mismatch { expected: MAINNET.to_owned(), found: other.to_owned() })
        }
        None => Err(NetError::protocol(endpoint, "the daemon did not report its network type")),
    }
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::endpoint;
    use serde_json::Value;

    use super::*;

    fn info(status: &str, nettype: &Value) -> TipAnswer {
        serde_json::from_value(json!({
            "status": status, "nettype": nettype, "height": 3_000_000, "synchronized": true,
        }))
        .expect("the fixture parses")
    }

    #[test]
    fn a_mainnet_daemon_is_confirmed_and_any_other_network_is_named() {
        assert_eq!(
            verdict(&endpoint(), &info("OK", &json!("mainnet"))).unwrap(),
            Identity::confirmed("monero mainnet at height 3000000")
        );
        assert_eq!(
            verdict(&endpoint(), &info("OK", &json!("stagenet"))).unwrap(),
            Identity::Mismatch { expected: "mainnet".to_owned(), found: "stagenet".to_owned() }
        );
    }

    #[test]
    fn a_daemon_that_names_no_network_fails_rather_than_confirming_or_mismatching() {
        let silent = serde_json::from_value(
            json!({"status": "OK", "height": 3_000_000, "synchronized": true}),
        );
        for answer in [silent.expect("the fixture parses"), info("OK", &Value::Null)] {
            let error =
                verdict(&endpoint(), &answer).expect_err("a missing network proves nothing");
            assert!(
                matches!(
                    error,
                    NetError::Protocol { detail: "the daemon did not report its network type", .. }
                ),
                "{answer:?}: {error}"
            );
        }
    }

    #[test]
    fn a_daemon_that_does_not_report_ok_fails_rather_than_confirming() {
        let error = verdict(&endpoint(), &info("BUSY", &json!("mainnet")))
            .expect_err("a busy daemon proves nothing");
        assert!(matches!(error, NetError::Protocol { .. }), "{error}");
    }
}
