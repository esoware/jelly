use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{ChainId, PinStore, ProxySetting};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;

use crate::endpoint::Endpoint;
use crate::error::{NetError, within};
use crate::proxy::{self, Purpose, Route};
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
    purpose: Option<Purpose>,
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
        chain: ChainId,
        proxy: Option<ProxySetting>,
        connect_timeout: Duration,
    ) -> Result<Self, NetError> {
        let trust = Trust::Pinned(Arc::new(PinnedTls::new(pins, chain)?));
        Ok(Self { trust, proxy, purpose: Some(Purpose::Chain(chain)), connect_timeout })
    }

    pub(crate) fn ca_validated(
        proxy: Option<ProxySetting>,
        purpose: Option<Purpose>,
        connect_timeout: Duration,
    ) -> Result<Self, NetError> {
        let trust = Trust::CaValidated(TlsConnector::from(tls::ca_validated_client_config()?));
        Ok(Self { trust, proxy, purpose, connect_timeout })
    }

    pub const fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    pub async fn connect(&self, endpoint: &Endpoint) -> Result<Box<dyn Socket>, NetError> {
        within(endpoint.label(), self.connect_timeout, self.open(endpoint)).await
    }

    async fn open(&self, endpoint: &Endpoint) -> Result<Box<dyn Socket>, NetError> {
        let label = endpoint.label();
        let (host, port) = endpoint.host_port();
        let tunnel =
            proxy::route_socket(&Route::of(self.proxy.as_ref(), self.purpose)?, endpoint).await?;
        if endpoint.is_plaintext() {
            return Ok(tunnel);
        }
        Ok(Box::new(match &self.trust {
            Trust::CaValidated(connector) => tls::handshake(connector, label, host, tunnel).await?,
            Trust::Pinned(pinned) => pinned.handshake(label, host, port, tunnel).await?,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use jelly_core::Transport;
    use tokio::net::{TcpListener, TcpSocket, TcpStream, lookup_host};
    use tokio::time::timeout;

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
            let dialer = Dialer::ca_validated(Some(proxy), None, Duration::from_secs(5))
                .expect("a ca validated dialer");
            let rendered = format!("{dialer:?}");
            assert!(!rendered.contains("private-user"), "{rendered}");
            assert!(!rendered.contains("private-password"), "{rendered}");
            assert!(!rendered.contains("proxy.example"), "{rendered}");
        }
    }

    #[tokio::test]
    async fn bug_an_address_that_never_answers_leaves_time_for_the_hosts_next_one() {
        let resolved: Vec<SocketAddr> =
            lookup_host(("localhost", 0)).await.expect("localhost resolves").collect();
        // Needs a second address of `localhost`, the only host a test reaches offline.
        let [first, next, others @ ..] = &resolved[..] else { return };
        let Ok(listener) = TcpListener::bind(next).await else { return };
        let port = listener.local_addr().expect("an address").port();
        let mut answering = vec![listener];
        for other in others {
            let mut address = *other;
            address.set_port(port);
            let Ok(listener) = TcpListener::bind(address).await else { return };
            answering.push(listener);
        }
        let mut silent = *first;
        silent.set_port(port);
        let socket = if silent.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() };
        let Ok(socket) = socket else { return };
        if socket.bind(silent).is_err() {
            return;
        }
        let Ok(_full) = socket.listen(1) else { return };
        let mut waiting = Vec::new();
        while let Ok(Ok(stream)) =
            timeout(Duration::from_millis(100), TcpStream::connect(silent)).await
        {
            waiting.push(stream);
        }

        let dialer = Dialer::ca_validated(None, None, Duration::from_secs(1)).expect("a dialer");
        let url = format!("ws://localhost:{port}");
        let endpoint = Endpoint::parse(ChainId::Ethereum, Transport::WsJsonrpc, &url)
            .expect("a loopback websocket endpoint");
        let connected = dialer.connect(&endpoint).await.map(drop);
        drop(waiting);
        drop(answering);

        assert!(
            connected.is_ok(),
            "{} never answers, so {} should be tried in time: {connected:?}",
            silent.ip(),
            next.ip()
        );
    }
}
