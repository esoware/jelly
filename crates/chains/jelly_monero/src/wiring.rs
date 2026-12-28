use std::sync::Arc;

use jelly_core::{BuildError, BuildRequest, ChainAdapter, ChainError};
use jelly_net::{Endpoint, Network, ProbeReport, TimeoutPolicy};

use crate::account::MoneroAccount;
use crate::adapter::MoneroAdapter;
use crate::config::MoneroConfig;
use crate::daemon::MoneroConnector;
use crate::entry::SPEC;
use crate::node::PooledNode;
use crate::params::{CHAIN, FIRST_DERIVED_BLOCK, FIRST_RINGCT_BLOCK};

pub async fn build(
    network: &Network,
    request: &BuildRequest,
) -> Result<Arc<dyn ChainAdapter>, BuildError> {
    let material = request.account_key(CHAIN).ok_or(BuildError::NoKeys { chain: CHAIN })?;
    let account = MoneroAccount::try_from(material)
        .map_err(|error| ChainError::internal("the Monero account key is unusable", error))?;

    let pool = network.primary_pool(&SPEC, daemon_rpc(network))?;
    let node = PooledNode::new(pool);
    let first_block = if request.imported_accounts.contains(&CHAIN) {
        FIRST_RINGCT_BLOCK
    } else {
        FIRST_DERIVED_BLOCK
    };

    let adapter = MoneroAdapter::new(
        Arc::new(node),
        account,
        MoneroConfig::default(),
        Arc::clone(&request.cursors),
        Arc::clone(network.clock()),
        request.restore_height(CHAIN).max(first_block),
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
