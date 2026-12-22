//! Local TLS / HTTPS certificate generation and configuration.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::ServerConfig;

#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
}

impl TlsConfig {
    pub fn new(cert_path: impl Into<PathBuf>, key_path: impl Into<PathBuf>) -> Self {
        TlsConfig {
            cert_path: cert_path.into(),
            key_path: key_path.into(),
        }
    }
}

/// Generate a local self-signed certificate for the node if it does not already exist.
/// Returns the SHA-256 fingerprint of the certificate.
///
/// On Unix only the owner can read the private key, and a key written by an
/// older version is restricted the same way. On Windows the key inherits the
/// permissions of the data directory.
pub fn ensure_node_certificate(
    node_id: &str,
    cert_path: &Path,
    key_path: &Path,
) -> std::io::Result<String> {
    if cert_path.exists() && key_path.exists() {
        if let Err(error) = restrict_to_owner(&fs::File::open(key_path)?) {
            tracing::warn!(%error, "could not restrict access to the TLS private key");
        }
        return cert_fingerprint(cert_path);
    }

    if let Some(parent) = cert_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Some(parent) = key_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("localgarage-{node_id}"));
    dn.push(DnType::OrganizationName, "LocalGarage");
    params.distinguished_name = dn;

    let mut sans = vec![
        SanType::DnsName(
            "localhost"
                .to_string()
                .try_into()
                .map_err(|e| std::io::Error::other(format!("{e}")))?,
        ),
        SanType::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        SanType::IpAddress(std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)),
        SanType::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)),
        SanType::DnsName(
            format!("{node_id}.local")
                .try_into()
                .map_err(|e| std::io::Error::other(format!("{e}")))?,
        ),
    ];

    if let Some(local_ip) = crate::nat::get_local_ip() {
        sans.push(SanType::IpAddress(local_ip));
    }

    params.subject_alt_names = sans;

    let key_pair = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();

    fs::write(cert_path, cert_pem)?;
    write_private_key(key_path, &key_pem)?;

    let der = cert.der();
    Ok(sha256_hex(der))
}

fn write_private_key(path: &Path, pem: &str) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    // The mode above applies only to a new file, so set it before writing too.
    restrict_to_owner(&file)?;
    file.write_all(pem.as_bytes())
}

#[cfg(unix)]
fn restrict_to_owner(file: &fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_to_owner(_file: &fs::File) -> std::io::Result<()> {
    Ok(())
}

/// Compute the SHA-256 fingerprint of a PEM certificate file.
pub fn cert_fingerprint(cert_path: &Path) -> std::io::Result<String> {
    let pem_str = fs::read_to_string(cert_path)?;
    if let Some(item) = CertificateDer::pem_slice_iter(pem_str.as_bytes()).next() {
        let cert = item.map_err(|e| std::io::Error::other(e.to_string()))?;
        return Ok(sha256_hex(&cert));
    }
    Err(std::io::Error::other(
        "no valid certificate found in PEM file",
    ))
}

/// Load rustls ServerConfig from certificate and private key files.
pub fn load_server_config(cert_path: &Path, key_path: &Path) -> std::io::Result<Arc<ServerConfig>> {
    let cert_pem = fs::read_to_string(cert_path)?;
    let mut certs = Vec::new();
    for item in CertificateDer::pem_slice_iter(cert_pem.as_bytes()) {
        let cert = item.map_err(|e| std::io::Error::other(e.to_string()))?;
        certs.push(cert);
    }
    if certs.is_empty() {
        return Err(std::io::Error::other("no certificates found in cert file"));
    }

    let key_pem = fs::read_to_string(key_path)?;
    let key = PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();

    let mut server_config = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| std::io::Error::other(e.to_string()))?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(|e| std::io::Error::other(e.to_string()))?;
    server_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    Ok(Arc::new(server_config))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let hash = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in hash.as_ref() {
        let _ = write!(out, "{byte:02x}");
    }
    out
}
