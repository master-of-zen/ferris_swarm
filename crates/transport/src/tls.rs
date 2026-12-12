//! Persistent Ed25519 self-signed worker identity, TLS 1.3 ALPN `h2` configs, and
//! `PinnedOrWebPkiVerifier`.

use std::fmt;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::{Arc, Once};

use ferris_swarm_domain::{DomainError, PairingTokenV1};
use rand::RngCore;
use rcgen::{CertificateParams, KeyPair, PKCS_ED25519};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error as RustlsError, SignatureScheme};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

static CRYPTO_INIT: Once = Once::new();

/// Installs the `aws-lc-rs` `rustls` crypto provider once per process.
pub fn install_crypto_provider() {
    CRYPTO_INIT.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Persistent worker cryptographic identity (`worker_id`, Ed25519 TLS cert/key, Bearer token).
#[derive(Clone)]
pub struct WorkerIdentity {
    pub worker_id: String,
    pub cert_pem: String,
    pub key_pem: String,
    pub cert_der: Vec<u8>,
    pub cert_sha256: [u8; 32],
    pub token: String,
}

impl fmt::Debug for WorkerIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerIdentity")
            .field("worker_id", &self.worker_id)
            .field("cert_sha256", &hex::encode(self.cert_sha256))
            .field("token", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl WorkerIdentity {
    /// Loads an existing identity from `state_dir` or generates and persists a new Ed25519
    /// self-signed certificate, `worker_id`, and 256-bit Bearer token with `0600` permissions.
    pub fn load_or_create(
        state_dir: &Path,
        override_token: Option<String>,
    ) -> Result<Self, DomainError> {
        install_crypto_provider();
        std::fs::create_dir_all(state_dir).map_err(|err| {
            DomainError::Io(format!(
                "failed creating worker state dir {}: {err}",
                state_dir.display()
            ))
        })?;

        let id_path = state_dir.join("worker_id");
        let cert_path = state_dir.join("cert.pem");
        let key_path = state_dir.join("key.pem");
        let token_path = state_dir.join("token");

        let worker_id = if id_path.is_file() {
            std::fs::read_to_string(&id_path)
                .map_err(|err| DomainError::Io(format!("failed reading worker_id: {err}")))?
                .trim()
                .to_string()
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            write_file_0600(&id_path, id.as_bytes())?;
            id
        };

        let (cert_pem, key_pem, cert_der) = if cert_path.is_file() && key_path.is_file() {
            let cp = std::fs::read_to_string(&cert_path)
                .map_err(|err| DomainError::Io(format!("failed reading cert.pem: {err}")))?;
            let kp = std::fs::read_to_string(&key_path)
                .map_err(|err| DomainError::Io(format!("failed reading key.pem: {err}")))?;
            let der = parse_first_cert_der(&cp)?;
            (cp, kp, der)
        } else {
            let mut params = CertificateParams::new(vec![
                "ferris-swarm-worker".to_string(),
                "localhost".to_string(),
            ])
            .map_err(|err| DomainError::Transport(format!("failed building cert params: {err}")))?;
            params.distinguished_name.push(
                rcgen::DnType::CommonName,
                format!("ferris-swarm-{worker_id}"),
            );
            let key_pair = KeyPair::generate_for(&PKCS_ED25519).map_err(|err| {
                DomainError::Transport(format!("failed generating Ed25519 keypair: {err}"))
            })?;
            let cert = params.self_signed(&key_pair).map_err(|err| {
                DomainError::Transport(format!("failed self-signing worker cert: {err}"))
            })?;
            let cp = cert.pem();
            let kp = key_pair.serialize_pem();
            let der = cert.der().to_vec();
            write_file_0600(&cert_path, cp.as_bytes())?;
            write_file_0600(&key_path, kp.as_bytes())?;
            (cp, kp, der)
        };

        let token = if let Some(tok) = override_token.filter(|t| !t.trim().is_empty()) {
            tok.trim().to_string()
        } else if token_path.is_file() {
            std::fs::read_to_string(&token_path)
                .map_err(|err| DomainError::Io(format!("failed reading token: {err}")))?
                .trim()
                .to_string()
        } else {
            let mut raw = [0_u8; 32];
            rand::rng().fill_bytes(&mut raw);
            let tok = hex::encode(raw);
            write_file_0600(&token_path, tok.as_bytes())?;
            tok
        };

        let cert_sha256: [u8; 32] = Sha256::digest(&cert_der).into();

        Ok(Self {
            worker_id,
            cert_pem,
            key_pem,
            cert_der,
            cert_sha256,
            token,
        })
    }

    /// Builds a [`PairingTokenV1`] for printing on worker startup.
    pub fn pairing_token(&self, endpoint_hint: Option<String>) -> PairingTokenV1 {
        PairingTokenV1 {
            worker_id: self.worker_id.clone(),
            cert_sha256: self.cert_sha256,
            token: self.token.clone(),
            endpoint_hint,
        }
    }

    /// Builds a TLS 1.3-only `rustls::ServerConfig` advertising ALPN `h2`.
    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>, DomainError> {
        install_crypto_provider();
        let cert = CertificateDer::from(self.cert_der.clone());
        let key = parse_first_key_der(&self.key_pem)?;

        let mut cfg =
            rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .map_err(|err| {
                    DomainError::Transport(format!("invalid worker TLS cert/key: {err}"))
                })?;

        cfg.alpn_protocols = vec![b"h2".to_vec()];
        Ok(Arc::new(cfg))
    }
}

/// Custom `rustls` verifier requiring exact leaf certificate SHA-256 match while verifying the
/// TLS 1.3 handshake signature (and tolerating LAN DHCP IP changes without IP SAN matching).
#[derive(Debug)]
struct PinnedLeafVerifier {
    expected_sha256: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl PinnedLeafVerifier {
    fn new(expected_sha256: [u8; 32]) -> Self {
        install_crypto_provider();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        Self {
            expected_sha256,
            provider,
        }
    }
}

impl ServerCertVerifier for PinnedLeafVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if bool::from(actual.ct_eq(&self.expected_sha256)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Err(RustlsError::InvalidCertificate(
            CertificateError::ApplicationVerificationFailure,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds a TLS 1.3-only `rustls::ClientConfig` with ALPN `h2` explicitly set for
/// `reqwest::ClientBuilder::tls_backend_preconfigured`.
///
/// When `pinned_cert_sha256` is `Some`, verifies exact leaf certificate SHA-256 without IP SAN
/// matching; when `None`, delegates strictly to system WebPKI roots (`rustls-platform-verifier`).
pub fn build_client_tls_config(
    pinned_cert_sha256: Option<[u8; 32]>,
) -> Result<rustls::ClientConfig, DomainError> {
    install_crypto_provider();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());

    let mut cfg = if let Some(pin) = pinned_cert_sha256 {
        rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedLeafVerifier::new(pin)))
            .with_no_client_auth()
    } else {
        let verifier = rustls_platform_verifier::Verifier::new(provider).map_err(|err| {
            DomainError::Transport(format!(
                "failed initializing platform WebPKI verifier: {err}"
            ))
        })?;
        rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth()
    };

    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(cfg)
}

/// Resolves an advertised `https://<ip>:<port>` endpoint hint without needing `if-addrs`.
pub fn resolve_lan_endpoint_hint(bind_addr: SocketAddr, advertise_addr: Option<&str>) -> String {
    if let Some(explicit) = advertise_addr.filter(|s| !s.trim().is_empty()) {
        let trimmed = explicit.trim();
        return if trimmed.starts_with("https://") {
            trimmed.to_string()
        } else {
            format!("https://{trimmed}")
        };
    }

    let ip: IpAddr = if bind_addr.ip().is_unspecified() {
        UdpSocket::bind("0.0.0.0:0")
            .and_then(|sock| {
                sock.connect("1.1.1.1:80")?;
                sock.local_addr()
            })
            .map_or_else(|_| IpAddr::from([127, 0, 0, 1]), |a| a.ip())
    } else {
        bind_addr.ip()
    };

    match ip {
        IpAddr::V4(v4) => format!("https://{v4}:{}", bind_addr.port()),
        IpAddr::V6(v6) => format!("https://[{v6}]:{}", bind_addr.port()),
    }
}

/// Writes `bytes` to `path` with `0600` permissions on Unix.
pub fn write_file_0600(path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)
        .map_err(|err| DomainError::Io(format!("failed writing {}: {err}", path.display())))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(path, perms).map_err(|err| {
            DomainError::Io(format!(
                "failed setting 0600 permissions on {}: {err}",
                path.display()
            ))
        })?;
    }
    Ok(())
}

fn parse_first_cert_der(pem: &str) -> Result<Vec<u8>, DomainError> {
    use rustls::pki_types::pem::PemObject;
    let cert = CertificateDer::from_pem_slice(pem.as_bytes())
        .map_err(|err| DomainError::Transport(format!("failed parsing certificate PEM: {err}")))?;
    Ok(cert.to_vec())
}

fn parse_first_key_der(pem: &str) -> Result<PrivateKeyDer<'static>, DomainError> {
    use rustls::pki_types::pem::PemObject;
    PrivateKeyDer::from_pem_slice(pem.as_bytes())
        .map_err(|err| DomainError::Transport(format!("failed parsing private key PEM: {err}")))
}
