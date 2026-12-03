use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use jelly_core::EndpointLabel;
use jelly_net::{Connect, Dialer, Endpoint, Identity, NetError, Socket};

use crate::chain::ElectrumChain;
use crate::client::ElectrumClient;

#[derive(Debug, Clone)]
pub struct ElectrumConnector {
    dialer: Dialer,
    chain: ElectrumChain,
}

impl ElectrumConnector {
    pub const fn new(dialer: Dialer, chain: ElectrumChain) -> Self {
        Self { dialer, chain }
    }
}

#[async_trait]
impl Connect<ElectrumClient> for ElectrumConnector {
    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<ElectrumClient>, NetError> {
        let sockets =
            Box::new(DialedSockets { dialer: self.dialer.clone(), endpoint: endpoint.clone() });
        let client = ElectrumClient::open(sockets, self.chain).await?;
        Ok(Arc::new(client))
    }

    async fn identify(
        &self,
        _endpoint: &Endpoint,
        connection: &ElectrumClient,
    ) -> Result<Identity, NetError> {
        Ok(connection.verify_identity().await?)
    }
}

#[async_trait]
pub(crate) trait SocketSource: Send + Sync + fmt::Debug {
    fn label(&self) -> &EndpointLabel;

    async fn open(&self) -> Result<Box<dyn Socket>, NetError>;
}

#[derive(Debug)]
struct DialedSockets {
    dialer: Dialer,
    endpoint: Endpoint,
}

#[async_trait]
impl SocketSource for DialedSockets {
    fn label(&self) -> &EndpointLabel {
        self.endpoint.label()
    }

    async fn open(&self) -> Result<Box<dyn Socket>, NetError> {
        self.dialer.connect(&self.endpoint).await
    }
}
