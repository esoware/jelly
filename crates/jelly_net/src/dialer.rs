use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{ChainId, Clock, PinStore, ProxySetting};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;

use crate::endpoint::Endpoint;
use crate::error::{NetError, within};
use crate::proxy;
use crate::tls::{self, PinnedTls};

pub trait Socket: AsyncRead + AsyncWrite + Send + Unpin + fmt::Debug + 'static {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + fmt::Debug + 'static> Socket for T {}

#[derive(Clone)]
enum Trust {
    CaValidated(TlsConnector),
    Pinned(Arc<PinnedTls>),
}

#[derive(Clone)]
pub struct Dialer {
    trust: Trust,
    proxy: Option<ProxySetting>,
    connect_timeout: Duration,
}

impl fmt::Debug for Dialer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dialer")
            .field("is_proxied", &self.proxy.is_some())
            .field("connect_timeout", &self.connect_timeout)
            .finish_non_exhaustive()
    }
}

impl Dialer {
    pub fn pinned(
        pins: Arc<dyn PinStore>,
        clock: Arc<dyn Clock>,
        chain: ChainId,
        proxy: Option<ProxySetting>,
        connect_timeout: Duration,
    ) -> Result<Self, NetError> {
        let trust = Trust::Pinned(Arc::new(PinnedTls::new(pins, clock, chain)?));
        Ok(Self { trust, proxy, connect_timeout })
    }

    pub(crate) fn ca_validated(
        proxy: Option<ProxySetting>,
        connect_timeout: Duration,
    ) -> Result<Self, NetError> {
        let trust = Trust::CaValidated(TlsConnector::from(tls::ca_validated_client_config()?));
        Ok(Self { trust, proxy, connect_timeout })
    }

    pub async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Socket>, NetError> {
        within(endpoint.label(), self.connect_timeout, self.open(endpoint)).await
    }

    async fn open(&self, endpoint: &Endpoint) -> Result<Box<dyn Socket>, NetError> {
        let label = endpoint.label();
        let (host, port) = endpoint.host_port();
        let tunnel = proxy::route_socket(self.proxy.as_ref(), endpoint).await?;
        if endpoint.is_plaintext() {
            return Ok(tunnel);
        }
        let connector = match &self.trust {
            Trust::CaValidated(connector) => connector.clone(),
            Trust::Pinned(pinned) => TlsConnector::from(pinned.client_config(port)),
        };
        Ok(Box::new(tls::handshake(&connector, label, host, tunnel).await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dialer_never_prints_its_proxy_address() {
        for proxy in [
            ProxySetting::Http {
                url: "http://private-user:private-password@proxy.example".to_owned(),
            },
            ProxySetting::Socks5h {
                url: "socks5h://private-user:private-password@proxy.example".to_owned(),
            },
        ] {
            let dialer = Dialer::ca_validated(Some(proxy), Duration::from_secs(5))
                .expect("a ca validated dialer");
            let rendered = format!("{dialer:?}");
            assert!(!rendered.contains("private-user"), "{rendered}");
            assert!(!rendered.contains("private-password"), "{rendered}");
            assert!(!rendered.contains("proxy.example"), "{rendered}");
        }
    }
}
