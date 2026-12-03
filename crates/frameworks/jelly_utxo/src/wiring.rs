use std::sync::Arc;

use jelly_core::{BuildError, BuildRequest, ChainAdapter, ChainSpec, Transport};
use jelly_electrum::ElectrumConnector;
use jelly_net::{Endpoint, NetError, Network, ProbeReport};

use crate::adapter::UtxoAdapter;
use crate::fee_api::{FeeApi, MempoolFeeApi};
use crate::params::{FeeMarket, UtxoParams};

fn electrum(network: &Network, params: &UtxoParams) -> Result<ElectrumConnector, NetError> {
    Ok(ElectrumConnector::new(network.electrum_dialer(params.chain)?, params.electrum_chain()))
}

/// Opens no sockets.
pub async fn build(
    spec: &ChainSpec,
    params: &UtxoParams,
    network: &Network,
    request: &BuildRequest,
) -> Result<Arc<dyn ChainAdapter>, BuildError> {
    let pool = network.primary_pool(spec, electrum(network, params)?)?;
    let fee_api: Option<Arc<dyn FeeApi>> = if let FeeMarket::Auction(auction) = params.fee_market
        && let Some(fee_pool) = network.rest_pool(spec.chain, Transport::FeeApi)?
    {
        Some(Arc::new(MempoolFeeApi::new(fee_pool, &auction)))
    } else {
        None
    };
    let cursors = Arc::clone(&request.cursors);
    let adapter = UtxoAdapter::new(params, pool, cursors, Arc::clone(network.clock()), fee_api)?;
    Ok(Arc::new(adapter))
}

/// Uses the pool's own connector, so the endpoint editor and the pool's guard can't
/// disagree.
///
/// The registry probes REST services itself, so any other transport here came from
/// outside the registry.
pub async fn probe(params: &UtxoParams, network: &Network, endpoint: &Endpoint) -> ProbeReport {
    if endpoint.transport() != Transport::ElectrumSsl {
        return ProbeReport::unused_transport(endpoint.label());
    }
    match electrum(network, params) {
        Ok(connector) => jelly_net::probe(&connector, network.clock().as_ref(), endpoint).await,
        Err(error) => ProbeReport::from_failure(endpoint.label(), &error),
    }
}
