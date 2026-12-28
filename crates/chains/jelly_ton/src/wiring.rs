use std::sync::Arc;

use jelly_core::{BuildError, BuildRequest, ChainAdapter};
use jelly_net::{Endpoint, HttpConnector, Network, ProbeReport};

use crate::adapter::TonAdapter;
use crate::entry::SPEC;
use crate::identity::TonIdentity;
use crate::node::PooledNode;
use crate::spacing::Spacing;

pub async fn build(
    network: &Network,
    request: &BuildRequest,
) -> Result<Arc<dyn ChainAdapter>, BuildError> {
    let spacing = Arc::new(Spacing::new(Arc::clone(network.clock())));
    let pool = network.primary_pool(&SPEC, rpc(network, Arc::clone(&spacing)))?;
    let node = PooledNode::new(pool, network.http(), spacing);
    let adapter = TonAdapter::new(
        Arc::new(node),
        Arc::clone(&request.cursors),
        Arc::clone(network.clock()),
        request.custom_tokens(SPEC.chain),
    );
    Ok(Arc::new(adapter))
}

pub async fn probe(network: &Network, endpoint: &Endpoint) -> ProbeReport {
    let spacing = Arc::new(Spacing::new(Arc::clone(network.clock())));
    jelly_net::probe(&rpc(network, spacing), network.clock().as_ref(), endpoint).await
}

fn rpc(network: &Network, spacing: Arc<Spacing>) -> HttpConnector {
    HttpConnector::new(network.http(), Arc::new(TonIdentity(spacing)))
}
