//! After an edit the caller reloads the network layer's registry, then calls
//! [`WalletEngine::endpoints_changed`].
//!
//! A URL must already be canonical, because the database keys on the exact string.

use jelly_core::{ChainId, CoreError, EndpointHealthRecord, EndpointOverride};

use crate::WalletEngine;

impl WalletEngine {
    pub async fn list_endpoints(&self) -> Result<Vec<(ChainId, EndpointOverride)>, CoreError> {
        Ok(self.inner.store.list_endpoints().await?)
    }

    pub async fn add_endpoint(
        &self,
        chain: ChainId,
        url: String,
        display: String,
    ) -> Result<(), CoreError> {
        Ok(self.inner.store.add_endpoint(chain, url, display).await?)
    }

    pub async fn set_endpoint_enabled(
        &self,
        chain: ChainId,
        url: String,
        is_enabled: bool,
    ) -> Result<(), CoreError> {
        Ok(self.inner.store.set_endpoint_enabled(chain, url, is_enabled).await?)
    }

    pub async fn set_endpoint_pinned(
        &self,
        chain: ChainId,
        url: String,
        is_pinned: bool,
    ) -> Result<(), CoreError> {
        Ok(self.inner.store.set_endpoint_pinned(chain, url, is_pinned).await?)
    }

    pub async fn delete_endpoint(&self, chain: ChainId, url: String) -> Result<(), CoreError> {
        Ok(self.inner.store.delete_endpoint(chain, url).await?)
    }

    /// Deletes nothing when the endpoint was never used.
    pub async fn delete_endpoint_health(
        &self,
        chain: ChainId,
        url: String,
    ) -> Result<(), CoreError> {
        Ok(self.inner.store.delete_endpoint_health(chain, url).await?)
    }

    pub async fn list_endpoint_health(&self) -> Result<Vec<EndpointHealthRecord>, CoreError> {
        Ok(self.inner.store.list_endpoint_health().await?)
    }

    pub async fn put_endpoint_health(
        &self,
        records: Vec<EndpointHealthRecord>,
    ) -> Result<(), CoreError> {
        Ok(self.inner.store.put_endpoint_health(records).await?)
    }
}
