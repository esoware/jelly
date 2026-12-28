use std::io;
use std::sync::Arc;
use std::time::Duration;

use jelly_core::{
    ChainId, EndpointLabel, FailureKind, PinStore, SpkiPin, Transport, test_util::MemoryPinStore,
};
use jelly_net::{Dialer, Endpoint, NetError, ProbeReport};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use rustls::version::{TLS12, TLS13};
use rustls::{DEFAULT_VERSIONS, ServerConfig, SupportedProtocolVersion};
use tokio::io::AsyncWriteExt as _;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

/// The `ElectrumX` setup guide uses `openssl x509 -req`, which made version 1 certificates
/// before OpenSSL 3.0.
const V1_CERTIFICATE: &[u8] = include_bytes!("../fixtures/v1_self_signed.der");
const V1_KEY: &[u8] = include_bytes!("../fixtures/v1_self_signed.key.der");

const OTHER_KEY: &[u8] = include_bytes!("../fixtures/other_p256.key.der");

async fn signing_server(
    key: &[u8],
    versions: &[&'static SupportedProtocolVersion],
) -> io::Result<(u16, JoinHandle<io::Result<()>>)> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec()));
    let signing = aws_lc_rs::sign::any_supported_type(&key).expect("a p-256 key");
    let certified = CertifiedKey::new(vec![CertificateDer::from(V1_CERTIFICATE.to_vec())], signing);
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_protocol_versions(versions)
        .expect("the provider speaks every version")
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(certified)));
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let mut tls = acceptor.accept(stream).await?;
        tls.write_all(b"{}\n").await
    });
    Ok((port, server))
}

async fn first_use(port: u16) -> Result<(), NetError> {
    connect_recording(Arc::new(MemoryPinStore::new()), port).await
}

async fn connect_recording(pins: Arc<dyn PinStore>, port: u16) -> Result<(), NetError> {
    let dialer = Dialer::pinned(pins, ChainId::Bitcoin, None, Duration::from_secs(5))
        .expect("a pinned dialer");
    let endpoint = Endpoint::parse(
        ChainId::Bitcoin,
        Transport::ElectrumSsl,
        &format!("ssl://127.0.0.1:{port}"),
    )
    .expect("a loopback electrum endpoint");
    dialer.connect(&endpoint).await.map(drop)
}

#[tokio::test]
async fn a_self_signed_version_1_certificate_completes_a_tls_1_2_handshake() {
    let (port, server) = signing_server(V1_KEY, &[&TLS12]).await.expect("a loopback tls server");

    let connected = first_use(port).await;
    server.abort();

    assert!(connected.is_ok(), "{connected:?}");
}

#[tokio::test]
async fn a_pin_holds_only_for_the_port_it_was_recorded_on() {
    let (pinned_port, pinned_server) =
        signing_server(V1_KEY, DEFAULT_VERSIONS).await.expect("a loopback tls server");
    let (other_port, other_server) =
        signing_server(V1_KEY, DEFAULT_VERSIONS).await.expect("a loopback tls server");
    let pins = Arc::new(MemoryPinStore::new());
    let elsewhere = SpkiPin { sha256: [9u8; 32] };
    pins.put(ChainId::Bitcoin, "127.0.0.1", pinned_port, elsewhere);
    let dialer = Dialer::pinned(
        Arc::<MemoryPinStore>::clone(&pins),
        ChainId::Bitcoin,
        None,
        Duration::from_secs(5),
    )
    .expect("a pinned dialer");
    let loopback = |port: u16| {
        Endpoint::parse(
            ChainId::Bitcoin,
            Transport::ElectrumSsl,
            &format!("ssl://127.0.0.1:{port}"),
        )
        .expect("a loopback electrum endpoint")
    };

    let refused = dialer.connect(&loopback(pinned_port)).await.map(drop);
    let connected = dialer.connect(&loopback(other_port)).await.map(drop);
    pinned_server.abort();
    other_server.abort();

    assert!(
        matches!(refused, Err(NetError::Endpoint { kind: FailureKind::KeyChanged, .. })),
        "{refused:?}"
    );
    assert!(connected.is_ok(), "another port of the host is a first use: {connected:?}");
    assert_eq!(pins.get(ChainId::Bitcoin, "127.0.0.1", pinned_port), Some(elsewhere));
    assert!(pins.get(ChainId::Bitcoin, "127.0.0.1", other_port).is_some());
}

#[tokio::test]
async fn a_handshake_signed_by_a_key_the_certificate_does_not_hold_is_refused() {
    for version in [&TLS12, &TLS13] {
        let (port, server) =
            signing_server(OTHER_KEY, &[version]).await.expect("a loopback tls server");

        let refused = first_use(port).await;
        server.abort();

        assert!(
            matches!(refused, Err(NetError::Endpoint { kind: FailureKind::Tls, .. })),
            "{:?}: {refused:?}",
            version.version
        );
    }
}

#[tokio::test]
async fn bug_a_key_the_server_never_proved_it_holds_is_not_pinned() {
    let (port, server) =
        signing_server(OTHER_KEY, DEFAULT_VERSIONS).await.expect("a loopback tls server");
    let pins = Arc::new(MemoryPinStore::new());

    connect_recording(Arc::<MemoryPinStore>::clone(&pins), port)
        .await
        .expect_err("the handshake is signed by a key the certificate does not hold");
    server.abort();

    assert_eq!(
        pins.get(ChainId::Bitcoin, "127.0.0.1", port),
        None,
        "a handshake that failed should leave no pin, because the pin locks out the real server"
    );
}

#[tokio::test]
async fn bug_a_changed_key_is_reported_with_its_hash_and_trusted_once_the_user_says_so() {
    let (port, server) =
        signing_server(V1_KEY, DEFAULT_VERSIONS).await.expect("a loopback tls server");
    let pins = Arc::new(MemoryPinStore::new());
    pins.put(ChainId::Bitcoin, "127.0.0.1", port, SpkiPin { sha256: [9u8; 32] });
    let refused = connect_recording(Arc::<MemoryPinStore>::clone(&pins), port).await;
    server.abort();

    let refused = refused.expect_err("another key is pinned");
    assert_eq!(refused.kind(), FailureKind::KeyChanged);
    let label = EndpointLabel::new("ssl", "127.0.0.1", Some(port));
    let ProbeReport::KeyChanged { spki_sha256 } = ProbeReport::from_failure(&label, &refused)
    else {
        panic!("a changed key has a result of its own: {refused}");
    };
    let presented = SpkiPin::parse(&spki_sha256).expect("32 bytes of hex");

    let (port, server) =
        signing_server(V1_KEY, DEFAULT_VERSIONS).await.expect("a loopback tls server");
    pins.put(ChainId::Bitcoin, "127.0.0.1", port, presented);
    let trusted = connect_recording(pins, port).await;
    server.abort();
    assert!(trusted.is_ok(), "{trusted:?}");
}

#[tokio::test]
async fn a_shipped_key_is_held_to_on_first_contact_and_gives_way_to_a_stored_one() {
    let (known_port, server) =
        signing_server(V1_KEY, DEFAULT_VERSIONS).await.expect("a loopback tls server");
    let pins = Arc::new(MemoryPinStore::new());
    connect_recording(Arc::<MemoryPinStore>::clone(&pins), known_port).await.expect("first use");
    server.abort();
    let real = pins.get(ChainId::Bitcoin, "127.0.0.1", known_port).expect("a pin");
    let other = SpkiPin { sha256: [9u8; 32] };

    for (shipped, stored, is_accepted) in [
        (real, None, true),
        (other, None, false),
        (other, Some(real), true),
        (real, Some(other), false),
    ] {
        let (port, server) =
            signing_server(V1_KEY, DEFAULT_VERSIONS).await.expect("a loopback tls server");
        let pins = Arc::new(MemoryPinStore::new());
        if let Some(stored) = stored {
            pins.put(ChainId::Bitcoin, "127.0.0.1", port, stored);
        }
        let dialer = Dialer::pinned(
            Arc::<MemoryPinStore>::clone(&pins),
            ChainId::Bitcoin,
            None,
            Duration::from_secs(5),
        )
        .expect("a pinned dialer");
        let endpoint = Endpoint::parse(
            ChainId::Bitcoin,
            Transport::ElectrumSsl,
            &format!("ssl://127.0.0.1:{port}"),
        )
        .expect("a loopback electrum endpoint")
        .with_shipped_pin(Some(shipped));
        let connected = dialer.connect(&endpoint).await.map(drop);
        server.abort();
        assert_eq!(connected.is_ok(), is_accepted, "{shipped} over {stored:?}: {connected:?}");
        assert_eq!(pins.get(ChainId::Bitcoin, "127.0.0.1", port), stored);
    }
}
