//! Certificates, fingerprints and the trust store.
//!
//! KDE Connect uses TLS for encryption, not for authentication: the peer's
//! certificate is self-signed and its fingerprint is what the user compares
//! during pairing. Braid therefore accepts any server certificate at the TLS
//! layer and enforces trust afterwards, by comparing the certificate presented
//! in the handshake against the one recorded when the peer was paired. A
//! mismatch is fatal even though the handshake succeeded: the connection is
//! encrypted, but not to the device that was paired.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use aws_lc_rs::digest;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::config::Config;

/// This device's TLS identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Certificate {
    /// PEM encoded self-signed certificate.
    pub cert_pem: String,
    /// PEM encoded PKCS#8 private key.
    pub key_pem: String,
}

impl Certificate {
    /// Generate a self-signed ECDSA P-256 certificate.
    ///
    /// rcgen's defaults give a validity window from 1975 to 4096, which is well
    /// beyond the "ten years" the protocol's long-lived pairings need.
    pub fn generate(device_id: &str) -> Result<Self> {
        let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
            .context("generating an ECDSA P-256 key")?;

        let mut params = rcgen::CertificateParams::new(vec!["braid".to_string()])
            .context("building certificate parameters")?;
        params.distinguished_name = {
            let mut name = rcgen::DistinguishedName::new();
            name.push(rcgen::DnType::CommonName, format!("braid-{device_id}"));
            name
        };

        let certificate = params.self_signed(&key_pair).context("self-signing the certificate")?;

        Ok(Self { cert_pem: certificate.pem(), key_pem: key_pair.serialize_pem() })
    }

    /// Load this device's certificate, generating and persisting it on first run.
    pub async fn load_or_generate(config: &Config) -> Result<Self> {
        let cert_path = config.certificate_path();
        let key_path = config.private_key_path();

        match (
            tokio::fs::read_to_string(&cert_path).await,
            tokio::fs::read_to_string(&key_path).await,
        ) {
            (Ok(cert_pem), Ok(key_pem)) if !cert_pem.trim().is_empty() => {
                let certificate = Self { cert_pem, key_pem };
                // A half-written or hand-edited pair would fail the handshake
                // much later and much less clearly, so check it now.
                if certificate.certificate_der().is_ok() && certificate.private_key().is_ok() {
                    return Ok(certificate);
                }
                tracing::warn!("regenerating an unusable certificate pair");
            }
            _ => {}
        }

        let certificate = Self::generate(config.device_id())?;
        certificate.save(config).await?;
        Ok(certificate)
    }

    /// Write both halves to disk, with the key readable only by its owner.
    pub async fn save(&self, config: &Config) -> Result<()> {
        tokio::fs::create_dir_all(&config.config_dir).await?;
        tokio::fs::write(config.certificate_path(), &self.cert_pem).await?;
        tokio::fs::write(config.private_key_path(), &self.key_pem).await?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(
                config.private_key_path(),
                std::fs::Permissions::from_mode(0o600),
            )
            .await?;
        }
        Ok(())
    }

    /// The DER encoding of our own certificate.
    pub fn certificate_der(&self) -> Result<Vec<u8>> {
        der_from_pem(&self.cert_pem)
    }

    /// The parsed private key.
    pub fn private_key(&self) -> Result<rustls::pki_types::PrivateKeyDer<'static>> {
        private_key_from_pem(&self.key_pem)
    }

    /// The fingerprint shown to the user and compared between devices.
    pub fn fingerprint(&self) -> Result<String> {
        fingerprint_of_pem(&self.cert_pem)
    }

    /// The DER of this certificate's `SubjectPublicKeyInfo`.
    ///
    /// The pairing verification key is computed over public keys rather than
    /// whole certificates, so reissuing a certificate keeps the same key.
    pub fn public_key_der(&self) -> Result<Vec<u8>> {
        spki_der(&self.certificate_der()?)
    }

    /// TLS configuration for accepting a connection.
    ///
    /// Both sides of a KDE Connect channel present certificates, because the
    /// certificate is not carried in the identity packet: the side that dialled
    /// learns the acceptor's certificate from the TLS client certificate, so the
    /// server half must demand one.
    pub fn server_config(&self) -> Result<Arc<rustls::ServerConfig>> {
        let certificate = rustls::pki_types::CertificateDer::from(self.certificate_der()?);
        let config = rustls::ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(Arc::new(AcceptAnyClientCertificate::new(provider())))
            .with_single_cert(vec![certificate], self.private_key()?)?;
        Ok(Arc::new(config))
    }

    /// TLS configuration for opening a connection.
    ///
    /// Certificate verification is deliberately permissive; see the module
    /// documentation for why.
    pub fn client_config(&self) -> Result<Arc<rustls::ClientConfig>> {
        let certificate = rustls::pki_types::CertificateDer::from(self.certificate_der()?);
        let verifier = Arc::new(AcceptAnyCertificate::new(provider()));
        let config = rustls::ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(vec![certificate], self.private_key()?)?;
        Ok(Arc::new(config))
    }
}

/// The crypto provider rustls is configured with.
///
/// The workspace enables the `aws_lc_rs` backend only, so there is exactly one
/// choice and no need to defer provider selection to the application.
pub fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    static PROVIDER: std::sync::OnceLock<Arc<rustls::crypto::CryptoProvider>> =
        std::sync::OnceLock::new();

    PROVIDER.get_or_init(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider())).clone()
}

/// Decode the first certificate in a PEM document.
pub fn der_from_pem(pem: &str) -> Result<Vec<u8>> {
    let mut reader = std::io::BufReader::new(pem.as_bytes());
    let certificate =
        rustls_pemfile::certs(&mut reader).next().context("no certificate in PEM document")??;
    Ok(certificate.to_vec())
}

/// Decode a PEM private key.
pub fn private_key_from_pem(pem: &str) -> Result<rustls::pki_types::PrivateKeyDer<'static>> {
    let mut reader = std::io::BufReader::new(pem.as_bytes());
    rustls_pemfile::private_key(&mut reader)?.context("no private key in PEM document")
}

/// The SHA-256 fingerprint of a PEM certificate, lowercase hex.
pub fn fingerprint_of_pem(pem: &str) -> Result<String> {
    Ok(hex::encode(sha256(&der_from_pem(pem)?)))
}

/// The SHA-256 fingerprint of a DER certificate, lowercase hex.
pub fn fingerprint_of_der(der: &[u8]) -> String {
    hex::encode(sha256(der))
}

/// Encode a DER certificate as PEM.
///
/// The peer's certificate only ever reaches us through the TLS handshake, so
/// this is how it gets a form that can be stored and compared later.
pub fn pem_from_der(der: &[u8]) -> String {
    use base64::Engine as _;

    let body = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in body.as_bytes().chunks(64) {
        pem.push_str(&String::from_utf8_lossy(chunk));
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

/// Extract the DER `SubjectPublicKeyInfo` from a DER certificate.
pub fn spki_der(certificate_der: &[u8]) -> Result<Vec<u8>> {
    let (_, certificate) = x509_parser::prelude::parse_x509_certificate(certificate_der)
        .map_err(|error| anyhow::anyhow!("parsing certificate: {error}"))?;
    Ok(certificate.tbs_certificate.subject_pki.raw.to_vec())
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = digest::digest(&digest::SHA256, bytes);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(digest.as_ref());
    hash
}

/// A certificate verifier that accepts anything.
///
/// Handshake signatures are still checked, so a peer cannot claim a key it does
/// not hold; only the trust-chain check is skipped. That check is not
/// meaningful here because every KDE Connect certificate is self-signed.
#[derive(Debug)]
struct AcceptAnyCertificate {
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl AcceptAnyCertificate {
    fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Self {
        Self { algorithms: provider.signature_verification_algorithms }
    }
}

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// A client-certificate verifier that accepts anything but still asks for a
/// certificate.
///
/// The request is optional: a peer that does not present a certificate still
/// completes the handshake, in which case braid cannot pin it and falls back to
/// trusting the pairing alone. A peer that sends a certificate does so because
/// it was asked, which is exactly what this enables.
#[derive(Debug)]
struct AcceptAnyClientCertificate {
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
    hints: Vec<rustls::DistinguishedName>,
}

impl AcceptAnyClientCertificate {
    fn new(provider: Arc<rustls::crypto::CryptoProvider>) -> Self {
        // An empty hint list means "no CA is trusted", which some clients read
        // as "do not send anything". One neutral name keeps the request
        // well-formed; the subject is never matched against anything.
        let hints = vec![rustls::DistinguishedName::in_sequence(&cn_braid_der())];

        Self { algorithms: provider.signature_verification_algorithms, hints }
    }
}

/// DER for the RDN `CN=braid`, without the outer `SEQUENCE`.
fn cn_braid_der() -> Vec<u8> {
    // RelativeDistinguishedName ::= SET { AttributeTypeAndValue }
    // AttributeTypeAndValue ::= SEQUENCE { OID 2.5.4.3, UTF8String "braid" }
    const OID_CN: [u8; 5] = [0x06, 0x03, 0x55, 0x04, 0x03];
    const VALUE: [u8; 7] = [0x0c, 0x05, b'b', b'r', b'a', b'i', b'd'];

    let mut attribute = Vec::with_capacity(OID_CN.len() + VALUE.len() + 2);
    attribute.push(0x30);
    attribute.push((OID_CN.len() + VALUE.len()) as u8);
    attribute.extend_from_slice(&OID_CN);
    attribute.extend_from_slice(&VALUE);

    let mut set = Vec::with_capacity(attribute.len() + 2);
    set.push(0x31);
    set.push(attribute.len() as u8);
    set.extend_from_slice(&attribute);
    set
}

impl rustls::server::danger::ClientCertVerifier for AcceptAnyClientCertificate {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &self.hints
    }

    fn verify_client_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        Ok(rustls::server::danger::ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }

    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        false
    }
}

/// A device braid remembers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedDevice {
    /// The peer's device id.
    pub id: String,
    /// The peer's name as of the last connection.
    #[serde(default)]
    pub name: String,
    /// The peer's certificate, PEM encoded.
    ///
    /// This is captured from the TLS handshake rather than from the identity
    /// packet, because KDE Connect's identity body carries no certificate.
    #[serde(default)]
    pub certificate: String,
    /// Whether the peer completed pairing.
    #[serde(default)]
    pub paired: bool,
    /// Unix milliseconds of the last completed connection.
    #[serde(default)]
    pub last_seen: i64,
}

impl TrustedDevice {
    /// Whether the stored certificate matches the one a peer just presented.
    pub fn certificate_matches(&self, certificate_pem: &str) -> bool {
        if self.certificate.trim().is_empty() {
            // Never seen before: the first connection records it.
            return true;
        }
        match (fingerprint_of_pem(&self.certificate), fingerprint_of_pem(certificate_pem)) {
            (Ok(known), Ok(presented)) => known == presented,
            _ => false,
        }
    }

    /// The fingerprint to show the user when pairing.
    pub fn fingerprint(&self) -> Option<String> {
        fingerprint_of_pem(&self.certificate).ok()
    }
}

/// Keeps temporary file names distinct when two writes to the same device
/// overlap; sharing one temporary path lets one writer rename the file while
/// another has truncated it, leaving a zero-length record behind.
static WRITE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// One TOML file per remembered device, under `devices/`.
#[derive(Debug, Clone)]
pub struct TrustStore {
    dir: PathBuf,
    /// Serialises read-modify-write updates so concurrent mutations of one
    /// device cannot lose each other's changes.
    writes: Arc<tokio::sync::Mutex<()>>,
}

impl TrustStore {
    /// Store devices under `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into(), writes: Arc::new(tokio::sync::Mutex::new(())) }
    }

    /// Store devices under the configuration directory.
    pub fn from_config(config: &Config) -> Self {
        Self::new(config.devices_dir())
    }

    /// The directory holding the device files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path_for(&self, device_id: &str) -> PathBuf {
        // The id is validated when it is first seen, but the store is also
        // reachable from the CLI and D-Bus, so refuse anything path-like.
        let safe: String = device_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        self.dir.join(format!("{safe}.toml"))
    }

    /// Every remembered device.
    pub async fn all(&self) -> Result<Vec<TrustedDevice>> {
        let mut devices = Vec::new();
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(devices),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", self.dir.display()));
            }
        };

        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
                continue;
            }
            match tokio::fs::read_to_string(&path).await {
                Ok(contents) => match toml::from_str::<TrustedDevice>(&contents) {
                    Ok(device) => devices.push(device),
                    Err(error) => {
                        tracing::warn!(%error, path = %path.display(), "skipping unreadable device file")
                    }
                },
                Err(error) => {
                    tracing::warn!(%error, path = %path.display(), "skipping unreadable device file")
                }
            }
        }

        devices.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(devices)
    }

    /// Look up one device.
    ///
    /// An unreadable record is treated as absent rather than fatal: otherwise
    /// one truncated file would permanently reject every connection from that
    /// device, and the next connection's `remember` could never repair it.
    pub async fn get(&self, device_id: &str) -> Result<Option<TrustedDevice>> {
        let path = self.path_for(device_id);
        let contents = match tokio::fs::read_to_string(&path).await {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        match toml::from_str::<TrustedDevice>(&contents) {
            Ok(device) => Ok(Some(device)),
            Err(error) => {
                tracing::warn!(%error, path = %path.display(), "ignoring unreadable device file");
                Ok(None)
            }
        }
    }

    /// Whether a device has completed pairing.
    pub async fn is_paired(&self, device_id: &str) -> bool {
        matches!(self.get(device_id).await, Ok(Some(device)) if device.paired)
    }

    /// Record a device and its certificate.
    ///
    /// Returns `true` when this is the first time the certificate was seen,
    /// which is what the pairing prompt keys off.
    pub async fn remember(
        &self,
        device_id: &str,
        name: &str,
        certificate_pem: &str,
    ) -> Result<bool> {
        let _writing = self.writes.lock().await;
        let existing = self.get(device_id).await?;
        let is_new =
            existing.as_ref().map(|device| device.certificate.trim().is_empty()).unwrap_or(true);

        let device = TrustedDevice {
            id: device_id.to_owned(),
            name: name.to_owned(),
            certificate: certificate_pem.to_owned(),
            paired: existing.as_ref().map(|device| device.paired).unwrap_or(false),
            last_seen: existing.as_ref().map(|device| device.last_seen).unwrap_or_default(),
        };
        self.write(&device).await?;
        Ok(is_new)
    }

    /// Record that a device just connected.
    pub async fn touch(&self, device_id: &str, timestamp_ms: i64) -> Result<()> {
        let _writing = self.writes.lock().await;
        let Some(mut device) = self.get(device_id).await? else {
            return Ok(());
        };
        device.last_seen = timestamp_ms;
        self.write(&device).await
    }

    /// Mark a device as paired or unpaired.
    pub async fn set_paired(&self, device_id: &str, paired: bool) -> Result<()> {
        let _writing = self.writes.lock().await;
        let Some(mut device) = self.get(device_id).await? else {
            anyhow::bail!("device {device_id} is not known");
        };
        device.paired = paired;
        self.write(&device).await
    }

    /// Forget a device entirely, dropping its certificate with it.
    pub async fn forget(&self, device_id: &str) -> Result<()> {
        let _writing = self.writes.lock().await;
        match tokio::fs::remove_file(self.path_for(device_id)).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    async fn write(&self, device: &TrustedDevice) -> Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        let path = self.path_for(&device.id);
        let contents = toml::to_string_pretty(device)?;
        let sequence = WRITE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = path.with_extension(format!("toml.{}.{sequence}.tmp", std::process::id()));

        let result = async {
            let mut file = tokio::fs::File::create(&temporary).await?;
            file.write_all(contents.as_bytes()).await?;
            // Make the contents durable before the rename publishes them: on
            // a crash an unflushed rename can leave an empty file at `path`.
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&temporary, &path).await?;
            if let Some(parent) = path.parent() {
                tokio::fs::File::open(parent).await?.sync_all().await?;
            }
            Ok::<(), std::io::Error>(())
        }
        .await;

        if let Err(error) = result {
            let _ = tokio::fs::remove_file(&temporary).await;
            return Err(error.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const DEVICE_ID: &str = "9d5b2f1338c94a95ac5eefc0ad2b9d91";

    #[test]
    fn the_crypto_provider_is_aws_lc_rs() {
        // The workspace enables one rustls backend, but a dependency that
        // enables `ring` by default could quietly change which one is linked.
        // rustls names its provider after the implementation, so this pins it.
        let provider = provider();
        assert_eq!(format!("{:?}", provider.key_provider), "AwsLcRs");
        assert!(!provider.key_provider.fips(), "the default aws-lc-rs provider is not FIPS");
    }

    #[test]
    fn generated_certificates_are_p256_and_pem_encoded() {
        let certificate = Certificate::generate(DEVICE_ID).unwrap();
        assert!(certificate.cert_pem.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(certificate.key_pem.starts_with("-----BEGIN PRIVATE KEY-----"));
        assert!(certificate.certificate_der().unwrap().len() > 100);
        assert!(certificate.private_key().is_ok());

        let fingerprint = certificate.fingerprint().unwrap();
        assert_eq!(fingerprint.len(), 64);
        assert!(fingerprint.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn fingerprints_are_sha256_of_the_der() {
        // A known answer pins the digest implementation: the fingerprint is the
        // plain SHA-256 of the DER bytes, as every KDE Connect peer computes it.
        assert_eq!(
            fingerprint_of_der(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn fingerprints_are_stable_and_distinct() {
        let first = Certificate::generate(DEVICE_ID).unwrap();
        let second = Certificate::generate(DEVICE_ID).unwrap();
        assert_eq!(first.fingerprint().unwrap(), first.fingerprint().unwrap());
        assert_ne!(first.fingerprint().unwrap(), second.fingerprint().unwrap());
        assert_eq!(
            fingerprint_of_der(&first.certificate_der().unwrap()),
            first.fingerprint().unwrap()
        );
    }

    #[test]
    fn certificates_build_usable_tls_configs() {
        let certificate = Certificate::generate(DEVICE_ID).unwrap();
        assert!(certificate.server_config().is_ok());
        assert!(certificate.client_config().is_ok());
    }

    #[test]
    fn pem_round_trips_through_der() {
        let certificate = Certificate::generate(DEVICE_ID).unwrap();
        let der = certificate.certificate_der().unwrap();
        let pem = pem_from_der(&der);
        assert_eq!(fingerprint_of_pem(&pem).unwrap(), fingerprint_of_der(&der));
        assert_eq!(der_from_pem(&pem).unwrap(), der);
    }

    #[test]
    fn public_key_der_is_the_subject_public_key_info() {
        let certificate = Certificate::generate(DEVICE_ID).unwrap();
        let spki = certificate.public_key_der().unwrap();
        // An ECDSA P-256 SPKI starts with the id-ecPublicKey algorithm
        // identifier; the length is fixed by the curve.
        assert!(spki.len() >= 64);
        assert!(spki.starts_with(&[0x30]));

        let other = Certificate::generate(DEVICE_ID).unwrap().public_key_der().unwrap();
        assert_ne!(spki, other);
    }

    #[tokio::test]
    async fn certificate_is_generated_once_and_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load_or_create_in(dir.path()).await.unwrap();

        let first = Certificate::load_or_generate(&config).await.unwrap();
        let second = Certificate::load_or_generate(&config).await.unwrap();
        assert_eq!(first.cert_pem, second.cert_pem);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(config.private_key_path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn regenerates_a_corrupt_certificate_pair() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::load_or_create_in(dir.path()).await.unwrap();
        let generated = Certificate::load_or_generate(&config).await.unwrap();

        tokio::fs::write(config.certificate_path(), "not a certificate").await.unwrap();
        let recovered = Certificate::load_or_generate(&config).await.unwrap();
        assert_ne!(recovered.cert_pem, generated.cert_pem);
        assert!(recovered.certificate_der().is_ok());
    }

    #[tokio::test]
    async fn trust_store_remembers_pairs_and_forgets() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path());
        let certificate = Certificate::generate(DEVICE_ID).unwrap();

        assert!(store.all().await.unwrap().is_empty());
        assert!(!store.is_paired(DEVICE_ID).await);
        assert_eq!(store.get(DEVICE_ID).await.unwrap(), None);

        assert!(store.remember(DEVICE_ID, "Pixel", &certificate.cert_pem).await.unwrap());
        assert!(!store.get(DEVICE_ID).await.unwrap().unwrap().paired);

        store.set_paired(DEVICE_ID, true).await.unwrap();
        assert!(store.is_paired(DEVICE_ID).await);

        store.touch(DEVICE_ID, 1234).await.unwrap();
        let device = store.get(DEVICE_ID).await.unwrap().unwrap();
        assert_eq!(device.last_seen, 1234);
        assert_eq!(device.name, "Pixel");
        assert!(device.certificate_matches(&certificate.cert_pem));

        // Re-remembering an existing device keeps its paired flag.
        assert!(!store.remember(DEVICE_ID, "Pixel 7", &certificate.cert_pem).await.unwrap());
        assert!(store.is_paired(DEVICE_ID).await);

        store.forget(DEVICE_ID).await.unwrap();
        assert!(store.all().await.unwrap().is_empty());
        store.forget(DEVICE_ID).await.unwrap();
    }

    #[tokio::test]
    async fn a_corrupt_device_file_is_treated_as_absent_and_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path());
        let certificate = Certificate::generate(DEVICE_ID).unwrap();
        let path = dir.path().join(format!("{DEVICE_ID}.toml"));

        // A truncated record, such as the one an interrupted write leaves.
        tokio::fs::write(&path, "").await.unwrap();

        assert_eq!(store.get(DEVICE_ID).await.unwrap(), None);
        assert!(!store.is_paired(DEVICE_ID).await);
        assert!(store.all().await.unwrap().is_empty());

        // Reconnecting replaces the broken file with a readable record.
        assert!(store.remember(DEVICE_ID, "Test Phone", &certificate.cert_pem).await.unwrap());
        let recovered = store.get(DEVICE_ID).await.unwrap().unwrap();
        assert_eq!(recovered.name, "Test Phone");
        assert!(recovered.certificate_matches(&certificate.cert_pem));
    }

    #[tokio::test]
    async fn overlapping_writes_leave_one_readable_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path());
        let certificate = Certificate::generate(DEVICE_ID).unwrap();

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            let certificate = certificate.cert_pem.clone();
            tasks.push(tokio::spawn(async move {
                for _ in 0..8 {
                    store.remember(DEVICE_ID, "Test Phone", &certificate).await.unwrap();
                    store.touch(DEVICE_ID, 42).await.unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        let device = store.get(DEVICE_ID).await.unwrap().unwrap();
        assert_eq!(device.id, DEVICE_ID);
        assert_eq!(device.name, "Test Phone");
        assert_eq!(device.last_seen, 42);

        let mut entries = tokio::fs::read_dir(dir.path()).await.unwrap();
        let mut names = Vec::new();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name());
        }
        assert_eq!(names, vec![std::ffi::OsString::from(format!("{DEVICE_ID}.toml"))]);
    }

    #[test]
    fn certificates_are_compared_by_fingerprint() {
        let first = TrustedDevice {
            id: DEVICE_ID.into(),
            name: "Pixel".into(),
            certificate: Certificate::generate(DEVICE_ID).unwrap().cert_pem,
            paired: true,
            last_seen: 0,
        };

        assert!(first.certificate_matches(&first.certificate.clone()));
        assert!(!first.certificate_matches(&Certificate::generate(DEVICE_ID).unwrap().cert_pem));
        assert!(!first.certificate_matches("garbage"));

        // A device with no recorded certificate accepts whatever it is shown,
        // which is how an unpaired peer's certificate is first learned.
        let fresh = TrustedDevice { certificate: String::new(), ..first };
        assert!(fresh.certificate_matches("anything"));
    }

    #[test]
    fn device_files_cannot_escape_the_store() {
        let store = TrustStore::new("/tmp/braid-devices");
        assert_eq!(
            store.path_for("../../etc/passwd"),
            PathBuf::from("/tmp/braid-devices/etcpasswd.toml")
        );
    }

    #[tokio::test]
    async fn set_paired_rejects_unknown_devices() {
        let dir = tempfile::tempdir().unwrap();
        let store = TrustStore::new(dir.path());
        assert!(store.set_paired(DEVICE_ID, true).await.is_err());
    }
}
