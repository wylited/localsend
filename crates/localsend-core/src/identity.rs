//! Device identity: an ECDSA P-256 self-signed certificate used for TLS and as
//! the device fingerprint.
//!
//! The fingerprint is the SHA-256 of the certificate DER, encoded as uppercase
//! hex, matching the official LocalSend implementation. The key is persisted
//! so the fingerprint is stable across restarts.

use std::{
    fmt, fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use rcgen::{CertificateParams, DnType, KeyPair};
use rustls::{
    DigitallySignedStruct, DistinguishedName, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::WebPkiSupportedAlgorithms,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use sha2::{Digest, Sha256};

use crate::Error;

const CERT_FILE: &str = "cert.der";
const KEY_FILE: &str = "key.der";

/// A device identity (certificate + private key).
#[derive(Clone)]
pub struct Identity {
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    fingerprint: String,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// Load the identity from `dir`, generating and persisting one if absent.
    pub fn load_or_create(dir: &Path) -> Result<Self, Error> {
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        if cert_path.is_file() && key_path.is_file() {
            return Self::from_der(fs::read(cert_path)?, fs::read(key_path)?);
        }
        let identity = Self::generate()?;
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        write_private(&key_path, &identity.key_der)?;
        fs::write(&cert_path, &identity.cert_der)?;
        Ok(identity)
    }

    /// Generate a fresh identity.
    pub fn generate() -> Result<Self, Error> {
        let key_pair = KeyPair::generate().map_err(|e| Error::Certificate(e.to_string()))?;
        let mut params = CertificateParams::new(Vec::<String>::new())
            .map_err(|e| Error::Certificate(e.to_string()))?;
        params
            .distinguished_name
            .push(DnType::CommonName, "LocalSend User");
        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| Error::Certificate(e.to_string()))?;
        Self::from_der(cert.der().to_vec(), key_pair.serialize_der())
    }

    /// Build an identity from DER-encoded certificate and PKCS#8 key.
    pub fn from_der(cert_der: Vec<u8>, key_der: Vec<u8>) -> Result<Self, Error> {
        // Validate that the key is usable before advertising the fingerprint.
        KeyPair::try_from(key_der.as_slice()).map_err(|e| Error::Certificate(e.to_string()))?;
        let fingerprint = fingerprint_from_der(&cert_der);
        Ok(Self {
            cert_der,
            key_der,
            fingerprint,
        })
    }

    /// Uppercase hex SHA-256 of the certificate DER.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// DER-encoded certificate.
    pub fn cert_der(&self) -> &[u8] {
        &self.cert_der
    }

    /// DER-encoded PKCS#8 private key.
    pub fn key_der(&self) -> &[u8] {
        &self.key_der
    }

    fn cert_chain(&self) -> Vec<CertificateDer<'static>> {
        vec![CertificateDer::from(self.cert_der.clone())]
    }

    fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_der.clone()))
    }

    /// Build a rustls server configuration.
    ///
    /// Client certificates are always requested; when `require_client_cert` is
    /// false they are optional, which keeps compatibility with older clients
    /// and browsers while still binding identity when a certificate is present.
    pub fn server_config(
        &self,
        require_client_cert: bool,
    ) -> Result<Arc<rustls::ServerConfig>, Error> {
        let verifier = Arc::new(AnyClientCertVerifier {
            mandatory: require_client_cert,
            algs: provider().signature_verification_algorithms,
        });
        let mut config = rustls::ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
            .with_client_cert_verifier(verifier)
            .with_single_cert(self.cert_chain(), self.private_key())?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    /// Build a rustls client configuration pinned to `expected_fingerprint`
    /// (TOFU when `None`).
    pub fn client_config(
        &self,
        expected_fingerprint: Option<&str>,
    ) -> Result<Arc<rustls::ClientConfig>, Error> {
        let verifier = Arc::new(PinnedServerCertVerifier {
            expected: expected_fingerprint.map(|f| f.to_ascii_uppercase()),
            algs: provider().signature_verification_algorithms,
        });
        let mut config = rustls::ClientConfig::builder_with_provider(provider())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(self.cert_chain(), self.private_key())?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Uppercase hex SHA-256 of a DER certificate.
pub fn fingerprint_from_der(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02X}"));
    }
    out
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Directory used for the identity; exposed for tooling.
pub fn identity_paths(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join(CERT_FILE), dir.join(KEY_FILE))
}

/// Accepts any certificate that is syntactically valid; used because LocalSend
/// peers use self-signed certificates.
struct AnyClientCertVerifier {
    mandatory: bool,
    algs: WebPkiSupportedAlgorithms,
}

impl fmt::Debug for AnyClientCertVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnyClientCertVerifier")
            .field("mandatory", &self.mandatory)
            .finish_non_exhaustive()
    }
}

impl ClientCertVerifier for AnyClientCertVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// Pins the server certificate to a known fingerprint (or accepts any valid
/// self-signed certificate during first contact).
struct PinnedServerCertVerifier {
    expected: Option<String>,
    algs: WebPkiSupportedAlgorithms,
}

impl fmt::Debug for PinnedServerCertVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedServerCertVerifier")
            .field("expected", &self.expected)
            .finish_non_exhaustive()
    }
}

impl ServerCertVerifier for PinnedServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(expected) = &self.expected {
            let actual = fingerprint_from_der(end_entity.as_ref());
            if !actual.eq_ignore_ascii_case(expected) {
                tracing::warn!(
                    expected = %expected,
                    actual = %actual,
                    "peer certificate fingerprint mismatch"
                );
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::ApplicationVerificationFailure,
                ));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_uppercase_hex_sha256() {
        let identity = Identity::generate().unwrap();
        let fp = identity.fingerprint();
        assert_eq!(fp.len(), 64);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(fp, fp.to_ascii_uppercase());
        assert_eq!(fp, fingerprint_from_der(identity.cert_der()));
    }

    #[test]
    fn identity_roundtrips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let first = Identity::load_or_create(dir.path()).unwrap();
        let second = Identity::load_or_create(dir.path()).unwrap();
        assert_eq!(first.fingerprint(), second.fingerprint());
        assert_eq!(first.cert_der(), second.cert_der());
    }

    #[test]
    fn tls_configs_build() {
        let identity = Identity::generate().unwrap();
        identity.server_config(false).unwrap();
        identity.server_config(true).unwrap();
        identity.client_config(None).unwrap();
        identity
            .client_config(Some(identity.fingerprint()))
            .unwrap();
    }
}
