use std::sync::{Arc, OnceLock};

use jelly_core::{ChainId, Clock, EndpointLabel, FailureKind, PinStore, SpkiPin};
use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{VerifierBuilderError, WebPkiServerVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ConfigBuilder, DigitallySignedStruct, PeerMisbehaved,
    RootCertStore, SignatureScheme, WantsVerifier,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::error::NetError;
use crate::spki::{public_key_parts, spki_sha256, subject_public_key_info};

const NO_PROTOCOL_VERSION: &str =
    "the ring provider does not support the default protocol versions";

fn crypto_provider() -> &'static Arc<CryptoProvider> {
    static CELL: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    CELL.get_or_init(|| Arc::new(ring::default_provider()))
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

pub(crate) fn ca_validated_client_config() -> Result<Arc<ClientConfig>, NetError> {
    static CELL: OnceLock<Result<Arc<ClientConfig>, rustls::Error>> = OnceLock::new();
    CELL.get_or_init(|| {
        let config = ClientConfig::builder_with_provider(Arc::clone(crypto_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(Arc::clone(roots()))
            .with_no_client_auth();
        Ok(Arc::new(config))
    })
    .clone()
    .map_err(|source| NetError::config(NO_PROTOCOL_VERSION, source))
}

/// Trust on first use, because most public Electrum servers are self-signed.
///
/// A verifier sees the host but not the port, so each port gets a config of its own.
#[derive(Debug)]
pub(crate) struct PinnedTls {
    builder: ConfigBuilder<ClientConfig, WantsVerifier>,
    ca: Arc<WebPkiServerVerifier>,
    pins: Arc<dyn PinStore>,
    clock: Arc<dyn Clock>,
    chain: ChainId,
}

impl PinnedTls {
    pub(crate) fn new(
        pins: Arc<dyn PinStore>,
        clock: Arc<dyn Clock>,
        chain: ChainId,
    ) -> Result<Self, NetError> {
        let builder = ClientConfig::builder_with_provider(Arc::clone(crypto_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|source| NetError::config(NO_PROTOCOL_VERSION, source))?;
        Ok(Self { builder, ca: ca_verifier()?, pins, clock, chain })
    }

    /// Records a new key only once the handshake is done, because the certificate comes before the
    /// signature that proves the server holds its key.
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
            clock: Arc::clone(&self.clock),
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
        verifier.record().map_err(|source| NetError::endpoint(label, FailureKind::Tls, source))?;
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
    connector
        .connect(name, stream)
        .await
        .map_err(|source| NetError::endpoint(label, FailureKind::Tls, source))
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

/// Serves one handshake.
#[derive(Debug)]
struct TofuVerifier {
    ca: Arc<WebPkiServerVerifier>,
    provider: Arc<CryptoProvider>,
    pins: Arc<dyn PinStore>,
    clock: Arc<dyn Clock>,
    chain: ChainId,
    port: u16,
    presented: Mutex<Option<Presented>>,
}

impl TofuVerifier {
    fn is_new(&self, presented: &Presented) -> Result<bool, rustls::Error> {
        let Presented { host, sha256, is_ca_valid } = presented;
        let recorded = self.pins.get(self.chain, host, self.port).map_err(|_| no_pin_store())?;
        match verdict(recorded.as_ref(), sha256, *is_ca_valid) {
            Verdict::Known => Ok(false),
            Verdict::Record => Ok(true),
            // Key hashes are safe to log, and a report needs both.
            Verdict::Refused(pin) => Err(rustls::Error::General(format!(
                "the tls key for {host} changed: pinned {pin}, presented {}",
                hex::encode(sha256)
            ))),
        }
    }

    /// Judges the key again, since another handshake may have recorded one in the meantime.
    fn record(&self) -> Result<(), rustls::Error> {
        let Some(presented) = self.presented.lock().take() else { return Ok(()) };
        if self.is_new(&presented)? {
            let first_seen = self.clock.now_secs().unwrap_or_default();
            let pin = SpkiPin { sha256: presented.sha256, first_seen_unix_secs: first_seen };
            self.pins
                .put(self.chain, &presented.host, self.port, pin)
                .map_err(|_| no_pin_store())?;
        }
        Ok(())
    }
}

fn no_pin_store() -> rustls::Error {
    rustls::Error::General("pin store unavailable".to_owned())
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
        let (algorithm_id, key) = subject_public_key_info(cert.as_ref())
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
    use super::*;

    const FIRST: [u8; 32] = [7u8; 32];
    const SECOND: [u8; 32] = [9u8; 32];

    fn pinned(key: [u8; 32]) -> SpkiPin {
        SpkiPin { sha256: key, first_seen_unix_secs: 1_700_000_000 }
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

    #[test]
    fn a_ca_valid_replacement_is_recorded_over_the_old_key() {
        assert_eq!(verdict(Some(&pinned(FIRST)), &SECOND, true), Verdict::Record);
    }
}
