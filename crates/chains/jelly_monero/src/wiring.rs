use std::sync::Arc;

use jelly_core::{BuildError, BuildRequest, ChainAdapter, ChainError};
use jelly_net::{Endpoint, Network, ProbeReport, TimeoutPolicy};

use crate::account::MoneroAccount;
use crate::adapter::MoneroAdapter;
use crate::config::MoneroConfig;
use crate::daemon::MoneroConnector;
use crate::entry::{ENTRY, SPEC};
use crate::node::PooledNode;
use crate::params::CHAIN;

/// From June 2018. Trezor firmware 2.0.8 brought the derivation of a Monero account from a BIP-39
/// phrase in October 2018, so nothing was paid to one before.
const FIRST_DERIVED_BLOCK: u64 = 1_600_000;

pub async fn build(
    network: &Network,
    request: &BuildRequest,
) -> Result<Arc<dyn ChainAdapter>, BuildError> {
    let material = request.account_key(CHAIN).ok_or(BuildError::NoKeys { chain: CHAIN })?;
    let account = MoneroAccount::try_from(material)
        .map_err(|error| ChainError::internal("the Monero account key is unusable", error))?;

    let pool = network.primary_pool(&SPEC, daemon_rpc(network))?;
    let node = PooledNode::new(pool);

    let adapter = MoneroAdapter::new(
        Arc::new(node),
        account,
        MoneroConfig::default(),
        Arc::clone(&request.cursors),
        Arc::clone(network.clock()),
        request.restore_height(CHAIN).max(FIRST_DERIVED_BLOCK),
        generated_at(request),
    )
    .await?;
    Ok(Arc::new(adapter))
}

/// Only a generated phrase starts out with the height for the wallet's creation, and it keeps that
/// height until the user sets one.
fn generated_at(request: &BuildRequest) -> Option<i64> {
    let created_at_unix_secs = request.wallet_created_at_unix_secs;
    let range = ENTRY.height_range_at(created_at_unix_secs)?;
    let stored = request.restore_heights.get(&CHAIN)?;
    (range.start() == stored).then_some(created_at_unix_secs)
}

/// Uses the pool's own connector, so the endpoint editor and the pool's guard can't
/// disagree.
pub async fn probe(network: &Network, endpoint: &Endpoint) -> ProbeReport {
    jelly_net::probe(&daemon_rpc(network), network.clock().as_ref(), endpoint).await
}

fn daemon_rpc(network: &Network) -> MoneroConnector {
    MoneroConnector::new(
        network.http(),
        TimeoutPolicy::for_transport(SPEC.primary_transport()).per_attempt,
    )
}

#[cfg(test)]
mod tests {
    use jelly_core::test_util::build_request;

    use super::*;

    #[test]
    fn a_phrase_counts_as_generated_only_with_the_height_stored_at_its_creation() {
        const CREATED_AT_UNIX_SECS: i64 = 1_767_225_600;
        let with_height = |height: Option<u64>| {
            generated_at(&BuildRequest {
                restore_heights: height.map(|height| (CHAIN, height)).into_iter().collect(),
                wallet_created_at_unix_secs: CREATED_AT_UNIX_SECS,
                ..build_request(&[CHAIN])
            })
        };
        let first = *ENTRY.height_range_at(CREATED_AT_UNIX_SECS).unwrap().start();
        assert_eq!(with_height(Some(first)), Some(CREATED_AT_UNIX_SECS));
        for other in [None, Some(0), Some(first - 1), Some(first + 1)] {
            assert_eq!(with_height(other), None, "{other:?}");
        }
    }
}
