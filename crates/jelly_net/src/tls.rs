use std::error::Error as StdError;
use std::io;
use std::sync::{Arc, OnceLock};

use jelly_core::{ChainId, EndpointLabel, FailureKind, PinStore, SpkiPin};
use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{VerifierBuilderError, WebPkiServerVerifier};
use rustls::crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ConfigBuilder, DigitallySignedStruct, OtherError,
    PeerMisbehaved, RootCertStore, SignatureScheme, WantsVerifier,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::error::NetError;
use crate::spki::{PublicKeyParts, public_key_parts, spki_sha256, subject_public_key_info};

/// Key hashes are safe to log, and a report needs both.
#[derive(Debug, thiserror::Error)]
#[error("the tls key changed: pinned {pinned}, presented {presented}")]
struct KeyChanged {
    pinned: SpkiPin,
    presented: SpkiPin,
}

/// The rustls error sits inside `io::Error` wrappers whose `source` skips it, so each is opened with
/// `get_ref`.
fn rustls_error<'a>(error: &'a (dyn StdError + 'static)) -> Option<&'a rustls::Error> {
    let mut cause = Some(error);
    while let Some(current) = cause {
        if let Some(found) = current.downcast_ref() {
            return Some(found);
        }
        cause = match current.downcast_ref::<io::Error>().and_then(io::Error::get_ref) {
            Some(wrapped) => Some(wrapped),
            None => current.source(),
        };
    }
    None
}

/// The key a self-signed server presented in place of the pinned one, if that is what failed.
pub(crate) fn changed_key(error: &(dyn StdError + 'static)) -> Option<SpkiPin> {
    let rustls::Error::Other(OtherError(cause)) = rustls_error(error)? else { return None };
    cause.downcast_ref().map(|KeyChanged { presented, .. }| *presented)
}

/// `None` when the error isn't about TLS.
pub(crate) fn failure_kind(error: &(dyn StdError + 'static)) -> Option<FailureKind> {
    if changed_key(error).is_some() {
        return Some(FailureKind::KeyChanged);
    }
    let is_out_of_date = matches!(
        rustls_error(error)?,
        rustls::Error::InvalidCertificate(
            CertificateError::Expired
                | CertificateError::ExpiredContext { .. }
                | CertificateError::NotValidYet
                | CertificateError::NotValidYetContext { .. },
        )
    );
    Some(if is_out_of_date { FailureKind::CertificateDates } else { FailureKind::Tls })
}

fn tls_failure<E: StdError + Send + Sync + 'static>(label: &EndpointLabel, source: E) -> NetError {
    let kind = failure_kind(&source).unwrap_or(FailureKind::Tls);
    NetError::endpoint(label, kind, source)
}

const NO_PROTOCOL_VERSION: &str =
    "the crypto provider does not support the default protocol versions";

fn crypto_provider() -> &'static Arc<CryptoProvider> {
    static CELL: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    CELL.get_or_init(|| Arc::new(aws_lc_rs::default_provider()))
}

/// Not the platform store, so a root installed by policy can't intercept wallet traffic.
fn roots() -> &'static Arc<RootCertStore> {
    static CELL: OnceLock<Arc<RootCertStore>> = OnceLock::new();
    CELL.get_or_init(|| Arc::new(RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() }))
}

fn ca_verifier() -> Result<Arc<WebPkiServerVerifier>, NetError> {
    static CELL: OnceLock<Result<Arc<WebPkiServerVerifier>, VerifierBuilderError>> =
        OnceLock::new();
    CELL.get_or_init(|| {
        WebPkiServerVerifier::builder_with_provider(
            Arc::clone(roots()),
            Arc::clone(crypto_provider()),
        )
        .build()
    })
    .clone()
    .map_err(|source| {
        NetError::config("the compiled-in root certificate store is unusable", source)
    })
}

/// New for every route. A TLS ticket kept from a direct connection would tell the server who is
/// behind the proxy.
pub(crate) fn ca_validated_client_config() -> Result<Arc<ClientConfig>, NetError> {
    let config = ClientConfig::builder_with_provider(Arc::clone(crypto_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|source| NetError::config(NO_PROTOCOL_VERSION, source))?
        .with_root_certificates(Arc::clone(roots()))
        .with_no_client_auth();
    Ok(Arc::new(config))
}

/// Trust on first use, because most public Electrum servers are self-signed.
///
/// A verifier sees the host but not the port, so each port gets a config of its own.
#[derive(Debug)]
pub(crate) struct PinnedTls {
    builder: ConfigBuilder<ClientConfig, WantsVerifier>,
    ca: Arc<WebPkiServerVerifier>,
    pins: Arc<dyn PinStore>,
    chain: ChainId,
}

impl PinnedTls {
    pub(crate) fn new(pins: Arc<dyn PinStore>, chain: ChainId) -> Result<Self, NetError> {
        let builder = ClientConfig::builder_with_provider(Arc::clone(crypto_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|source| NetError::config(NO_PROTOCOL_VERSION, source))?;
        Ok(Self { builder, ca: ca_verifier()?, pins, chain })
    }

    /// Records a key only after the handshake, whose signature proves that the server holds it.
    pub(crate) async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        label: &EndpointLabel,
        host: &str,
        port: u16,
        stream: S,
    ) -> Result<TlsStream<S>, NetError> {
        let verifier = Arc::new(TofuVerifier {
            ca: Arc::clone(&self.ca),
            provider: Arc::clone(crypto_provider()),
            pins: Arc::clone(&self.pins),
            chain: self.chain,
            port,
            presented: Mutex::new(None),
        });
        let config = self
            .builder
            .clone()
            .dangerous()
            .with_custom_certificate_verifier(Arc::<TofuVerifier>::clone(&verifier))
            .with_no_client_auth();
        let stream = handshake(&TlsConnector::from(Arc::new(config)), label, host, stream).await?;
        verifier.record().map_err(|source| tls_failure(label, source))?;
        Ok(stream)
    }
}

pub(crate) async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    connector: &TlsConnector,
    label: &EndpointLabel,
    host: &str,
    stream: S,
) -> Result<TlsStream<S>, NetError> {
    let name = ServerName::try_from(host.to_owned())
        .map_err(|source| NetError::endpoint(label, FailureKind::Tls, source))?;
    connector.connect(name, stream).await.map_err(|source| tls_failure(label, source))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict<'a> {
    Known,
    Record,
    Refused(&'a SpkiPin),
}

/// A CA-valid key may replace a pin, because a CA certificate gets a fresh key on
/// renewal.
fn verdict<'a>(
    recorded: Option<&'a SpkiPin>,
    presented: &[u8; 32],
    is_ca_valid: bool,
) -> Verdict<'a> {
    match recorded {
        None => Verdict::Record,
        Some(pin) if pin.sha256 == *presented => Verdict::Known,
        Some(_) if is_ca_valid => Verdict::Record,
        Some(pin) => Verdict::Refused(pin),
    }
}

#[derive(Debug)]
struct Presented {
    host: String,
    sha256: [u8; 32],
    is_ca_valid: bool,
}

#[derive(Debug)]
struct TofuVerifier {
    ca: Arc<WebPkiServerVerifier>,
    provider: Arc<CryptoProvider>,
    pins: Arc<dyn PinStore>,
    chain: ChainId,
    port: u16,
    presented: Mutex<Option<Presented>>,
}

impl TofuVerifier {
    fn is_new(&self, presented: &Presented) -> Result<bool, rustls::Error> {
        let Presented { host, sha256, is_ca_valid } = presented;
        let recorded = self.pins.get(self.chain, host, self.port);
        match verdict(recorded.as_ref(), sha256, *is_ca_valid) {
            Verdict::Known => Ok(false),
            Verdict::Record => Ok(true),
            Verdict::Refused(&pinned) => {
                let changed = KeyChanged { pinned, presented: SpkiPin { sha256: *sha256 } };
                Err(OtherError(Arc::new(changed)).into())
            }
        }
    }

    /// Judges again, since another handshake may have recorded a key in the meantime.
    fn record(&self) -> Result<(), rustls::Error> {
        let Some(presented) = self.presented.lock().take() else { return Ok(()) };
        if self.is_new(&presented)? {
            let pin = SpkiPin { sha256: presented.sha256 };
            self.pins.put(self.chain, &presented.host, self.port, pin);
        }
        Ok(())
    }
}

impl ServerCertVerifier for TofuVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let sha256 = spki_sha256(end_entity.as_ref()).ok_or(CertificateError::BadEncoding)?;
        let host = server_name.to_str().to_ascii_lowercase();
        if self.pins.get(self.chain, &host, self.port) == Some(SpkiPin { sha256 }) {
            return Ok(ServerCertVerified::assertion());
        }
        let is_ca_valid = self
            .ca
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
            .is_ok();
        let presented = Presented { host, sha256, is_ca_valid };
        if self.is_new(&presented)? {
            *self.presented.lock() = Some(presented);
        }
        Ok(ServerCertVerified::assertion())
    }

    /// Checks against the key alone, because rustls's own check parses the whole
    /// certificate and refuses version 1.
    ///
    /// rustls has a key-only check for TLS 1.3 but not 1.2. A TLS 1.2 scheme names no
    /// curve, so the algorithm matching the key's own checks the signature.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let PublicKeyParts { algorithm: algorithm_id, key } =
            subject_public_key_info(cert.as_ref())
                .and_then(public_key_parts)
                .ok_or(CertificateError::BadEncoding)?;
        let candidates = self
            .provider
            .signature_verification_algorithms
            .mapping
            .iter()
            .find_map(|&(scheme, candidates)| (scheme == dss.scheme).then_some(candidates))
            .ok_or(PeerMisbehaved::SignedHandshakeWithUnadvertisedSigScheme)?;
        let Some(algorithm) = candidates
            .iter()
            .find(|candidate| candidate.public_key_alg_id().as_ref() == algorithm_id)
        else {
            let signature_algorithm_id = candidates
                .first()
                .map_or_default(|candidate| candidate.signature_alg_id().as_ref().to_vec());
            return Err(CertificateError::UnsupportedSignatureAlgorithmForPublicKeyContext {
                signature_algorithm_id,
                public_key_algorithm_id: algorithm_id.to_vec(),
            }
            .into());
        };
        algorithm
            .verify_signature(key, message, dss.signature())
            .map(|()| HandshakeSignatureValid::assertion())
            .map_err(|_| CertificateError::BadSignature.into())
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let spki = subject_public_key_info(cert.as_ref()).ok_or(CertificateError::BadEncoding)?;
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(spki),
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use jelly_core::test_util::MemoryPinStore;

    use super::*;

    const FIRST: [u8; 32] = [7u8; 32];
    const SECOND: [u8; 32] = [9u8; 32];

    fn pinned(key: [u8; 32]) -> SpkiPin {
        SpkiPin { sha256: key }
    }

    #[test]
    fn an_unseen_host_is_recorded_however_it_was_signed() {
        assert_eq!(verdict(None, &FIRST, false), Verdict::Record);
        assert_eq!(verdict(None, &FIRST, true), Verdict::Record);
    }

    #[test]
    fn the_recorded_key_needs_no_authority() {
        assert_eq!(verdict(Some(&pinned(FIRST)), &FIRST, false), Verdict::Known);
        assert_eq!(verdict(Some(&pinned(FIRST)), &FIRST, true), Verdict::Known);
    }

    #[test]
    fn a_self_signed_key_that_changed_is_refused_and_never_re_pinned() {
        let recorded = pinned(FIRST);
        assert_eq!(verdict(Some(&recorded), &SECOND, false), Verdict::Refused(&recorded));
    }

    const ROOT: &[u8] = include_bytes!("../tests/fixtures/test_root.der");

    /// Signed by `ROOT` for `node.example`, and valid from 28 December 2026 to 23 December 2046.
    const LEAF: &[u8] = include_bytes!("../tests/fixtures/test_leaf.der");

    fn judged_by(
        roots: RootCertStore,
        host: &str,
        at_unix_secs: u64,
    ) -> Result<bool, rustls::Error> {
        let provider = Arc::clone(crypto_provider());
        let ca = WebPkiServerVerifier::builder_with_provider(roots.into(), Arc::clone(&provider));
        let pins = Arc::new(MemoryPinStore::new());
        pins.put(ChainId::Bitcoin, host, 50002, pinned(FIRST));
        let verifier = TofuVerifier {
            ca: ca.build().expect("a verifier"),
            provider,
            pins: Arc::<MemoryPinStore>::clone(&pins),
            chain: ChainId::Bitcoin,
            port: 50002,
            presented: Mutex::new(None),
        };
        let name = ServerName::try_from(host).expect("a host name");
        let now = UnixTime::since_unix_epoch(Duration::from_secs(at_unix_secs));
        verifier.verify_server_cert(&CertificateDer::from(LEAF), &[], &name, &[], now)?;
        verifier.record()?;
        Ok(pins.get(ChainId::Bitcoin, host, 50002) != Some(pinned(FIRST)))
    }

    #[test]
    fn only_a_certificate_that_passes_the_ca_checks_replaces_a_pin() {
        let trusting = || {
            let mut roots = RootCertStore::empty();
            roots.add(CertificateDer::from(ROOT)).expect("a root");
            roots
        };
        let valid = 1_800_000_000;
        assert_eq!(judged_by(trusting(), "node.example", valid), Ok(true));
        for (roots, host, at_unix_secs) in [
            (trusting(), "node.example", 2_500_000_000),
            (trusting(), "node.example", 1_700_000_000),
            (trusting(), "other.example", valid),
            (RootCertStore::clone(roots()), "node.example", valid),
        ] {
            let refused = judged_by(roots, host, at_unix_secs).expect_err("the pin holds");
            assert_eq!(failure_kind(&refused), Some(FailureKind::KeyChanged), "{refused}");
        }
    }

    #[test]
    fn bug_a_certificate_outside_its_dates_is_told_apart_from_any_other() {
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from(ROOT)).expect("a root");
        let ca = WebPkiServerVerifier::builder_with_provider(
            roots.into(),
            Arc::clone(crypto_provider()),
        );
        let ca = ca.build().expect("a verifier");
        for (host, at_unix_secs, kind) in [
            ("node.example", 2_500_000_000, FailureKind::CertificateDates),
            ("node.example", 1_700_000_000, FailureKind::CertificateDates),
            ("other.example", 1_800_000_000, FailureKind::Tls),
        ] {
            let name = ServerName::try_from(host).expect("a host name");
            let now = UnixTime::since_unix_epoch(Duration::from_secs(at_unix_secs));
            let refused = ca
                .verify_server_cert(&CertificateDer::from(LEAF), &[], &name, &[], now)
                .expect_err("not valid");
            // As tokio-rustls and reqwest hand it on.
            let wrapped = io::Error::other(io::Error::other(refused));
            assert_eq!(failure_kind(&wrapped), Some(kind), "{host} at {at_unix_secs}");
        }
        assert_eq!(failure_kind(&io::Error::other("refused")), None);
    }

    #[test]
    fn a_ca_valid_replacement_is_recorded_over_the_old_key() {
        assert_eq!(verdict(Some(&pinned(FIRST)), &SECOND, true), Verdict::Record);
    }

    #[test]
    fn every_route_starts_without_the_tickets_of_another() {
        let first = ca_validated_client_config().expect("a config");
        let second = ca_validated_client_config().expect("a config");
        assert!(!Arc::ptr_eq(&first, &second), "a shared config shares its session store");
    }
}
