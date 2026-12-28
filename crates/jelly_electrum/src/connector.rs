use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use jelly_net::{Connect, DialedSockets, Dialer, Endpoint, Identity, NetError};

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
    fn connect_timeout(&self) -> Duration {
        self.dialer.connect_timeout()
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<ElectrumClient>, NetError> {
        let sockets = Box::new(DialedSockets::new(self.dialer.clone(), endpoint.clone()));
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
