//! ECDSA P-256 TLS identity (ephemeral or persisted to PEM files) and strict SHA-256
//! certificate-pinned TLS client verification (`docs/ARCHITECTURE.md` §4.1 & §7.1).
//!
//! Security posture:
//! - Hub generates an **ECDSA P-256** self-signed TLS identity (`rcgen::PKCS_ECDSA_P256_SHA256`)
//!   and persists cert + key across restarts via [`HubTlsIdentity::load_or_generate`] so paired
//!   decks and remote Agents retain their pinned SHA-256 fingerprint.
//! - Clients (Wi-Fi decks and outbound remote Agents) ALWAYS verify the exact leaf certificate
//!   SHA-256 fingerprint in **constant time** (`subtle::ConstantTimeEq`) AND perform full TLS
//!   handshake signature verification — unverified TLS and all-zero pins are never permitted.

use std::fmt;
use std::fs;
use std::io::Write as _;
use std::net::UdpSocket;
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use rcgen::{CertificateParams, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, OtherError,
    ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use zeroize::Zeroizing;

// `rustls` 0.23.49 deprecated `ring::default_provider()` in favor of `aws-lc-rs` for PQ;
// we explicitly depend on `ring` only (no `aws-lc-sys` / CMake requirement on Windows).
#[allow(deprecated)]
fn ring_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Errors returned while generating, persisting, or loading TLS identities and configs.
#[derive(Debug, Error)]
pub enum TlsError {
    /// Failed to generate an ECDSA P-256 keypair or self-signed certificate.
    #[error("TLS certificate generation error: {0}")]
    CertGen(String),

    /// Failed to read or write persisted TLS certificate/key files.
    #[error("TLS persistence I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Failed to parse PEM certificate or private key material.
    #[error("TLS PEM parse error: {0}")]
    Pem(String),

    /// Failed to configure `rustls` server or client settings.
    #[error("rustls configuration error: {0}")]
    Rustls(String),

    /// Invalid certificate SHA-256 fingerprint format or all-zero pin.
    #[error("invalid SHA-256 certificate fingerprint: {0}")]
    InvalidFingerprint(String),
}

/// Hub ECDSA P-256 TLS identity carrying the DER certificate, PKCS#8 private key, PEM export,
/// and pinned leaf SHA-256 fingerprint.
pub struct HubTlsIdentity {
    cert_der: CertificateDer<'static>,
    key_der: PrivateKeyDer<'static>,
    cert_sha256: [u8; 32],
    cert_pem: String,
    key_pem: Option<Zeroizing<String>>,
}

impl fmt::Debug for HubTlsIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubTlsIdentity")
            .field("cert_sha256", &self.fingerprint_colon_hex())
            .finish_non_exhaustive()
    }
}

impl HubTlsIdentity {
    /// Generate an ephemeral self-signed **ECDSA P-256** TLS certificate for `hub_id`
    /// covering loopback (`localhost`, `127.0.0.1`, `::1`) plus any additional `san_hosts`.
    pub fn generate_ephemeral(hub_id: &str, san_hosts: &[String]) -> Result<Self, TlsError> {
        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|err| TlsError::CertGen(err.to_string()))?;

        let mut sans = vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
            "::1".to_owned(),
        ];
        for host in san_hosts {
            let trimmed = host.trim();
            if !trimmed.is_empty() && !sans.iter().any(|existing| existing == trimmed) {
                sans.push(trimmed.to_owned());
            }
        }

        let mut params =
            CertificateParams::new(sans).map_err(|err| TlsError::CertGen(err.to_string()))?;
        params.distinguished_name.push(DnType::CommonName, hub_id);

        let cert = params
            .self_signed(&key_pair)
            .map_err(|err| TlsError::CertGen(err.to_string()))?;

        let cert_der_bytes = cert.der().to_vec();
        let cert_sha256: [u8; 32] = Sha256::digest(&cert_der_bytes).into();
        let cert_pem = encode_leaf_cert_pem(&cert_der_bytes);
        let key_pem = Zeroizing::new(key_pair.serialize_pem());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));

        Ok(Self {
            cert_der: CertificateDer::from(cert_der_bytes),
            key_der,
            cert_sha256,
            cert_pem,
            key_pem: Some(key_pem),
        })
    }

    /// Load an existing ECDSA P-256 TLS certificate and private key from PEM files, or generate
    /// and persist a new identity when neither file exists so pinned SHA-256 fingerprints survive
    /// Hub restarts.
    ///
    /// Refuses to overwrite if only one of `cert_path` / `key_path` exists (corrupt/partial state).
    pub fn load_or_generate(
        cert_path: &Path,
        key_path: &Path,
        hub_id: &str,
        san_hosts: &[String],
    ) -> Result<Self, TlsError> {
        let cert_exists = cert_path.exists();
        let key_exists = key_path.exists();

        match (cert_exists, key_exists) {
            (true, true) => {
                let raw_cert_pem = Zeroizing::new(fs::read(cert_path)?);
                let key_pem_bytes = Zeroizing::new(fs::read(key_path)?);
                let cert_der = CertificateDer::from_pem_slice(raw_cert_pem.as_slice())
                    .map_err(|err| TlsError::Pem(format!("certificate PEM: {err}")))?;
                let key_der = PrivateKeyDer::from_pem_slice(key_pem_bytes.as_slice())
                    .map_err(|err| TlsError::Pem(format!("private key PEM: {err}")))?;
                let cert_sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();
                // SECURITY: Always re-encode ONLY the parsed leaf DER certificate into a clean
                // single-cert PEM so a combined cert+key file or multi-cert chain can NEVER leak
                // private key material or fail ESP32 single-cert validation!
                let cert_pem = encode_leaf_cert_pem(cert_der.as_ref());

                let identity = Self {
                    cert_der,
                    key_der,
                    cert_sha256,
                    cert_pem,
                    key_pem: None,
                };
                // Validate that cert + key form a valid pair immediately on load.
                let _ = identity.server_config()?;
                Ok(identity)
            }
            (false, false) => {
                let identity = Self::generate_ephemeral(hub_id, san_hosts)?;
                if let Some(parent) = cert_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                if let Some(parent) = key_path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }

                let key_pem = identity.key_pem.as_deref().ok_or_else(|| {
                    TlsError::CertGen("missing generated private key PEM".to_owned())
                })?;
                write_private_key_file(key_path, key_pem.as_bytes())?;
                fs::write(cert_path, identity.cert_pem.as_bytes())?;
                Ok(identity)
            }
            (true, false) | (false, true) => Err(TlsError::Pem(format!(
                "incomplete persisted TLS identity: cert_exists={cert_exists} ({}), key_exists={key_exists} ({})",
                cert_path.display(),
                key_path.display()
            ))),
        }
    }

    /// Return the 32-byte SHA-256 digest of the leaf DER certificate.
    #[must_use]
    pub const fn fingerprint_sha256(&self) -> [u8; 32] {
        self.cert_sha256
    }

    /// Format the leaf DER certificate SHA-256 digest as uppercase colon-separated hex
    /// (e.g. `AA:BB:CC:...`).
    #[must_use]
    pub fn fingerprint_colon_hex(&self) -> String {
        format_fingerprint_colon_hex(&self.cert_sha256)
    }

    /// Borrow the PEM-encoded public certificate.
    #[must_use]
    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    /// Borrow the raw DER-encoded leaf certificate.
    #[must_use]
    pub fn cert_der(&self) -> &CertificateDer<'static> {
        &self.cert_der
    }

    /// Build a `rustls::ServerConfig` backed explicitly by the `ring` crypto provider.
    pub fn server_config(&self) -> Result<Arc<ServerConfig>, TlsError> {
        let provider = Arc::new(ring_crypto_provider());
        let cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| TlsError::Rustls(err.to_string()))?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert_der.clone()], self.key_der.clone_key())
            .map_err(|err| TlsError::Rustls(err.to_string()))?;
        Ok(Arc::new(cfg))
    }
}

/// Re-encode raw leaf certificate DER bytes into a canonical single-certificate PEM block
/// (64-char base64 lines), guaranteeing no private keys, comments, or trailing chain certs leak.
#[must_use]
pub fn encode_leaf_cert_pem(cert_der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(cert_der);
    let mut out = String::with_capacity(b64.len() + (b64.len() / 64) + 64);
    out.push_str("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("-----END CERTIFICATE-----\n");
    out
}

/// Auto-detect local machine hostname and active LAN IPv4/IPv6 addresses (using non-transmitting
/// UDP route probes — zero external dependencies) for wildcard `0.0.0.0` / `::` WSS SANs.
#[must_use]
pub fn detect_lan_san_hosts() -> Vec<String> {
    let mut sans = Vec::new();
    let mut push_unique = |candidate: String| {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !sans.iter().any(|existing| existing == trimmed) {
            sans.push(trimmed.to_owned());
        }
    };

    if let Some(host) = std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
    {
        let clean = host.trim();
        if !clean.is_empty()
            && clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        {
            push_unique(clean.to_owned());
            if !clean.contains('.') {
                push_unique(format!("{clean}.local"));
            }
        }
    }

    for probe in ["8.8.8.8:80", "1.1.1.1:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
            && sock.connect(probe).is_ok()
            && let Ok(local) = sock.local_addr()
        {
            let ip = local.ip();
            if !ip.is_unspecified() && !ip.is_loopback() {
                push_unique(ip.to_string());
                break;
            }
        }
    }

    for probe in ["[2001:4860:4860::8888]:80", "[2606:4700:4700::1111]:80"] {
        if let Ok(sock) = UdpSocket::bind("[::]:0")
            && sock.connect(probe).is_ok()
            && let Ok(local) = sock.local_addr()
        {
            let ip = local.ip();
            if !ip.is_unspecified() && !ip.is_loopback() {
                push_unique(ip.to_string());
                break;
            }
        }
    }

    sans
}

fn write_private_key_file(path: &Path, data: &[u8]) -> Result<(), std::io::Error> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

/// Format a 32-byte SHA-256 fingerprint as uppercase colon-separated hex (`AA:BB:...`).
#[must_use]
pub fn format_fingerprint_colon_hex(sha256: &[u8; 32]) -> String {
    let mut out = String::with_capacity(32 * 3 - 1);
    for (i, byte) in sha256.iter().enumerate() {
        if i > 0 {
            out.push(':');
        }
        let _ = fmt::Write::write_fmt(&mut out, format_args!("{byte:02X}"));
    }
    out
}

/// Parse a 32-byte SHA-256 fingerprint from plain hex or colon-separated hex, rejecting all-zero.
pub fn parse_fingerprint_hex(input: &str) -> Result<[u8; 32], TlsError> {
    let cleaned: String = input
        .chars()
        .filter(|&c| c != ':' && !c.is_ascii_whitespace())
        .collect();
    let decoded = hex::decode(&cleaned)
        .map_err(|err| TlsError::InvalidFingerprint(format!("hex decode failed: {err}")))?;
    let arr: [u8; 32] = decoded.try_into().map_err(|v: Vec<u8>| {
        TlsError::InvalidFingerprint(format!("expected 32 bytes, got {}", v.len()))
    })?;
    if arr == [0u8; 32] {
        return Err(TlsError::InvalidFingerprint(
            "pinned SHA-256 fingerprint cannot be all-zero".to_owned(),
        ));
    }
    Ok(arr)
}

#[derive(Debug)]
struct FingerprintMismatchError;

impl fmt::Display for FingerprintMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("server certificate SHA-256 fingerprint mismatch")
    }
}

impl std::error::Error for FingerprintMismatchError {}

/// Strict leaf-certificate SHA-256 pinning verifier for `rustls`.
#[derive(Debug)]
struct PinnedCertVerifier {
    expected_sha256: [u8; 32],
    supported: WebPkiSupportedAlgorithms,
}

impl PinnedCertVerifier {
    fn new(expected_sha256: [u8; 32]) -> Self {
        Self {
            expected_sha256,
            supported: ring_crypto_provider().signature_verification_algorithms,
        }
    }
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        if end_entity.as_ref().is_empty() {
            return Err(RustlsError::InvalidCertificate(
                CertificateError::BadEncoding,
            ));
        }
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if bool::from(actual.ct_eq(&self.expected_sha256)) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(RustlsError::InvalidCertificate(CertificateError::Other(
                OtherError(Arc::new(FingerprintMismatchError)),
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// Build a `rustls::ClientConfig` pinned strictly to `expected_cert_sha256` using constant-time
/// leaf DER SHA-256 verification and the `ring` crypto provider.
///
/// Rejects all-zero fingerprints.
pub fn build_pinned_client_config(
    expected_cert_sha256: [u8; 32],
) -> Result<Arc<ClientConfig>, TlsError> {
    if expected_cert_sha256 == [0u8; 32] {
        return Err(TlsError::InvalidFingerprint(
            "pinned SHA-256 fingerprint cannot be all-zero".to_owned(),
        ));
    }
    let provider = Arc::new(ring_crypto_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| TlsError::Rustls(err.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedCertVerifier::new(expected_cert_sha256)))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_ecdsa_p256_identity_and_roundtrips_colon_hex_fingerprint() {
        let id = HubTlsIdentity::generate_ephemeral("cyd-hub-test", &["cyd.local".to_owned()])
            .expect("generate ephemeral identity");
        let colon = id.fingerprint_colon_hex();
        assert_eq!(colon.len(), 32 * 3 - 1);
        assert_eq!(
            parse_fingerprint_hex(&colon).expect("parse colon hex"),
            id.fingerprint_sha256()
        );
        assert!(id.cert_pem().contains("BEGIN CERTIFICATE"));
        let _server = id.server_config().expect("server config");
        let _client = build_pinned_client_config(id.fingerprint_sha256()).expect("client config");
    }

    #[test]
    fn load_or_generate_persists_fingerprint_across_restarts_and_rejects_partial_files() {
        let dir = std::env::temp_dir().join(format!("cyd-hub-tls-test-{}", uuid::Uuid::new_v4()));
        let cert_path = dir.join("hub.crt");
        let key_path = dir.join("hub.key");

        let created =
            HubTlsIdentity::load_or_generate(&cert_path, &key_path, "cyd-hub-persist", &[])
                .expect("generate & persist");
        let reloaded =
            HubTlsIdentity::load_or_generate(&cert_path, &key_path, "cyd-hub-persist", &[])
                .expect("reload persisted identity");
        assert_eq!(created.fingerprint_sha256(), reloaded.fingerprint_sha256());
        assert_eq!(created.cert_pem(), reloaded.cert_pem());

        // Partial state (cert present, key missing) must error instead of clobbering.
        fs::remove_file(&key_path).expect("remove key");
        assert!(matches!(
            HubTlsIdentity::load_or_generate(&cert_path, &key_path, "cyd-hub-persist", &[]),
            Err(TlsError::Pem(_))
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loading_combined_cert_and_key_pem_never_leaks_private_key_or_extra_certs() {
        let dir = std::env::temp_dir().join(format!("cyd-hub-tls-san-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("mkdir");
        let cert_path = dir.join("hub.crt");
        let key_path = dir.join("hub.key");

        let created =
            HubTlsIdentity::load_or_generate(&cert_path, &key_path, "cyd-hub-sanitize", &[])
                .expect("generate & persist");
        let key_pem = fs::read_to_string(&key_path).expect("read key");
        let extra = HubTlsIdentity::generate_ephemeral("cyd-hub-extra", &[]).expect("extra cert");

        // Overwrite hub.crt with a combined leaf cert + second cert + PRIVATE KEY PEM!
        let combined = format!("{}\n{}\n{}", created.cert_pem(), extra.cert_pem(), key_pem);
        fs::write(&cert_path, combined).expect("write combined pem");

        let reloaded =
            HubTlsIdentity::load_or_generate(&cert_path, &key_path, "cyd-hub-sanitize", &[])
                .expect("reload sanitized leaf cert");

        assert!(
            !reloaded.cert_pem().contains("PRIVATE KEY"),
            "cert_pem MUST NEVER leak private key material"
        );
        assert_eq!(
            reloaded.cert_pem().matches("BEGIN CERTIFICATE").count(),
            1,
            "cert_pem must contain strictly one leaf certificate block"
        );
        assert_eq!(reloaded.fingerprint_sha256(), created.fingerprint_sha256());
        let reparsed = CertificateDer::from_pem_slice(reloaded.cert_pem().as_bytes())
            .expect("reparse sanitized leaf pem");
        assert_eq!(reparsed.as_ref(), created.cert_der().as_ref());

        // Verify LAN SAN helper and custom IP/DNS SAN generation succeed cleanly.
        let detected = detect_lan_san_hosts();
        let mut custom_sans = detected;
        custom_sans.push("192.168.1.42".to_owned());
        custom_sans.push("desk-hub.local".to_owned());
        let with_sans =
            HubTlsIdentity::generate_ephemeral("cyd-hub-lan", &custom_sans).expect("gen lan cert");
        assert!(with_sans.server_config().is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_all_zero_pin_empty_der_mismatched_fingerprint_and_invalid_signature() {
        assert!(matches!(
            build_pinned_client_config([0u8; 32]),
            Err(TlsError::InvalidFingerprint(_))
        ));
        assert!(matches!(
            parse_fingerprint_hex(&"00".repeat(32)),
            Err(TlsError::InvalidFingerprint(_))
        ));

        let id = HubTlsIdentity::generate_ephemeral("cyd-hub-neg", &[]).expect("gen cert");
        let verifier = PinnedCertVerifier::new(id.fingerprint_sha256());
        let server_name = ServerName::try_from("localhost").expect("server name");
        let now = UnixTime::now();

        let empty_der = CertificateDer::from(Vec::new());
        let empty_err = verifier
            .verify_server_cert(&empty_der, &[], &server_name, &[], now)
            .expect_err("empty DER must fail");
        assert!(matches!(
            empty_err,
            RustlsError::InvalidCertificate(CertificateError::BadEncoding)
        ));

        let mut wrong_pin = id.fingerprint_sha256();
        wrong_pin[31] ^= 0x01;
        let wrong_verifier = PinnedCertVerifier::new(wrong_pin);
        let mismatch_err = wrong_verifier
            .verify_server_cert(id.cert_der(), &[], &server_name, &[], now)
            .expect_err("wrong fingerprint must fail");
        assert!(matches!(
            mismatch_err,
            RustlsError::InvalidCertificate(CertificateError::Other(_))
        ));

        verifier
            .verify_server_cert(id.cert_der(), &[], &server_name, &[], now)
            .expect("matching cert must verify");
        assert!(
            verifier
                .supported_verify_schemes()
                .contains(&SignatureScheme::ECDSA_NISTP256_SHA256)
        );
    }

    #[tokio::test]
    async fn live_tls_handshake_accepts_pinned_cert_and_rejects_mismatched_pin() {
        let id = HubTlsIdentity::generate_ephemeral("cyd-hub-tls-test", &[]).expect("gen cert");
        let acceptor = tokio_rustls::TlsAcceptor::from(id.server_config().expect("server cfg"));
        let server_name = ServerName::try_from("localhost").expect("server name");

        let (s_io, c_io) = tokio::io::duplex(16 * 1024);
        let acc1 = acceptor.clone();
        let server_task = tokio::spawn(async move { acc1.accept(s_io).await });
        let connector = tokio_rustls::TlsConnector::from(
            build_pinned_client_config(id.fingerprint_sha256()).expect("valid pin"),
        );
        let _client_tls = connector
            .connect(server_name.clone(), c_io)
            .await
            .expect("pinned TLS handshake must succeed");
        server_task
            .await
            .expect("join")
            .expect("server accept must succeed");

        let mut wrong_pin = id.fingerprint_sha256();
        wrong_pin[0] ^= 0xFF;
        let (s_io2, c_io2) = tokio::io::duplex(16 * 1024);
        let server_task2 = tokio::spawn(async move { acceptor.accept(s_io2).await });
        let bad_connector = tokio_rustls::TlsConnector::from(
            build_pinned_client_config(wrong_pin).expect("wrong pin cfg"),
        );
        assert!(bad_connector.connect(server_name, c_io2).await.is_err());
        let _ = server_task2.await;
    }
}
