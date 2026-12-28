use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::endpoint::Endpoint;
use crate::error::NetError;
use crate::proxy::DIRECT_CONNECT_TIMEOUT;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Identity {
    Confirmed { detail: String },
    Unchecked,
    Mismatch { expected: String, found: String },
}

impl Identity {
    pub fn confirmed(detail: impl Into<String>) -> Self {
        Self::Confirmed { detail: detail.into() }
    }
}

pub const IDENTITY_TIMEOUT: Duration = Duration::from_secs(10);

#[async_trait]
pub trait Connect<C>: Send + Sync + fmt::Debug {
    fn connect_timeout(&self) -> Duration {
        DIRECT_CONNECT_TIMEOUT
    }

    async fn connect(&self, endpoint: &Endpoint) -> Result<Arc<C>, NetError>;

    async fn identify(&self, endpoint: &Endpoint, connection: &C) -> Result<Identity, NetError>;
}

#[async_trait]
pub trait IdentityCheck<C>: Send + Sync + fmt::Debug {
    async fn identify(&self, endpoint: &Endpoint, connection: &C) -> Result<Identity, NetError>;
}

#[derive(Debug, Clone, Copy)]
pub struct NoIdentity;

#[async_trait]
impl<C: Send + Sync + 'static> IdentityCheck<C> for NoIdentity {
    async fn identify(&self, _endpoint: &Endpoint, _connection: &C) -> Result<Identity, NetError> {
        Ok(Identity::Unchecked)
    }
}
