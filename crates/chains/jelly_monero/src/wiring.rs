use std::sync::Arc;

use jelly_core::{BuildError, BuildRequest, ChainAdapter, ChainError};
use jelly_net::{Endpoint, Network, ProbeReport, TimeoutPolicy};

use crate::account::MoneroAccount;
use crate::adapter::MoneroAdapter;
use crate::config::MoneroConfig;
use crate::daemon::MoneroConnector;
use crate::entry::SPEC;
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
    )
    .await?;
    Ok(Arc::new(adapter))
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
