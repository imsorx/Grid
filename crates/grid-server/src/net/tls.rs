use axum_server::tls_rustls::RustlsConfig;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, Ia5String, IsCa,
    KeyPair, KeyUsagePurpose, SanType,
};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use thiserror::Error;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const CA_VALIDITY_DAYS: i64 = 3650;
const LEAF_VALIDITY_DAYS: i64 = 397;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsMaterialPaths {
    pub ca_cert: PathBuf,
    pub ca_key: PathBuf,
    pub server_cert: PathBuf,
    pub server_key: PathBuf,
}

#[derive(Debug, Error)]
pub enum TlsError {
    #[error("TLS I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("certificate generation failed: {0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("invalid SAN entry '{value}': {reason}")]
    InvalidSan { value: String, reason: String },
    #[error("invalid PEM certificate at {path}: {reason}")]
    InvalidPem { path: PathBuf, reason: String },
    #[error("failed to load rustls TLS configuration: {0}")]
    RustlsLoad(std::io::Error),
}

/// Installs the `ring` crypto provider as the process default if none is installed yet.
pub fn ensure_crypto_provider() {
    // Intentionally stay on `ring` rather than `aws-lc-rs` to keep ARM64 builds free of C/CMake deps.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let _ = provider.install_default();
}

/// Generates a local CA (`ca.crt`, `ca.key`) and signed server leaf certificate
/// (`server.crt`, `server.key`) inside `tls_dir`.
///
/// Idempotent: if all four files already exist, their existing paths are returned unchanged.
pub fn generate_local_ca_and_leaf(
    tls_dir: &Path,
    san_names: &[String],
    san_ips: &[IpAddr],
) -> Result<TlsMaterialPaths, TlsError> {
    generate_local_ca_and_leaf_with_options(tls_dir, san_names, san_ips, false)
}

/// Same as [`generate_local_ca_and_leaf`], but regenerates all material when `force_rotate` is true.
pub fn generate_local_ca_and_leaf_with_options(
    tls_dir: &Path,
    san_names: &[String],
    san_ips: &[IpAddr],
    force_rotate: bool,
) -> Result<TlsMaterialPaths, TlsError> {
    let paths = TlsMaterialPaths {
        ca_cert: tls_dir.join("ca.crt"),
        ca_key: tls_dir.join("ca.key"),
        server_cert: tls_dir.join("server.crt"),
        server_key: tls_dir.join("server.key"),
    };

    if !force_rotate
        && paths.ca_cert.exists()
        && paths.ca_key.exists()
        && paths.server_cert.exists()
        && paths.server_key.exists()
    {
        return Ok(paths);
    }

    fs::create_dir_all(tls_dir).map_err(|source| TlsError::Io {
        path: tls_dir.to_path_buf(),
        source,
    })?;

    let mut effective_names: Vec<String> = Vec::new();
    for raw in san_names {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(TlsError::InvalidSan {
                value: raw.clone(),
                reason: "DNS SAN must not be empty".to_string(),
            });
        }
        if !effective_names.iter().any(|n| n == trimmed) {
            effective_names.push(trimmed.to_string());
        }
    }
    if effective_names.is_empty() {
        effective_names.push("localhost".to_string());
    }

    let mut effective_ips: Vec<IpAddr> = Vec::new();
    for ip in san_ips {
        if !effective_ips.contains(ip) {
            effective_ips.push(*ip);
        }
    }
    if effective_ips.is_empty() {
        effective_ips.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
        effective_ips.push(IpAddr::V6(Ipv6Addr::LOCALHOST));
    }

    let mut sans = Vec::with_capacity(effective_names.len() + effective_ips.len());
    for name in &effective_names {
        let dns = Ia5String::try_from(name.as_str()).map_err(|err| TlsError::InvalidSan {
            value: name.clone(),
            reason: err.to_string(),
        })?;
        sans.push(SanType::DnsName(dns));
    }
    for ip in &effective_ips {
        sans.push(SanType::IpAddress(*ip));
    }

    let now = OffsetDateTime::now_utc();

    let ca_key = KeyPair::generate()?;
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Grid Local CA");
    ca_params.not_before = now - Duration::days(1);
    ca_params.not_after = now + Duration::days(CA_VALIDITY_DAYS);
    let ca_cert = ca_params.self_signed(&ca_key)?;

    let leaf_key = KeyPair::generate()?;
    let mut leaf_params = CertificateParams::default();
    leaf_params.is_ca = IsCa::NoCa;
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, effective_names[0].clone());
    leaf_params.subject_alt_names = sans;
    leaf_params.not_before = now - Duration::days(1);
    leaf_params.not_after = now + Duration::days(LEAF_VALIDITY_DAYS);
    let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_cert, &ca_key)?;

    write_file_atomic(&paths.ca_key, ca_key.serialize_pem().as_bytes(), true)?;
    write_file_atomic(&paths.ca_cert, ca_cert.pem().as_bytes(), false)?;
    write_file_atomic(&paths.server_key, leaf_key.serialize_pem().as_bytes(), true)?;
    write_file_atomic(&paths.server_cert, leaf_cert.pem().as_bytes(), false)?;

    Ok(paths)
}

/// Parses the first (leaf) certificate DER block from a PEM file and returns its
/// lowercase, colon-free 64-character hex SHA-256 fingerprint.
pub fn cert_sha256_fingerprint(cert_pem_path: &Path) -> Result<String, TlsError> {
    let pem = fs::read_to_string(cert_pem_path).map_err(|source| TlsError::Io {
        path: cert_pem_path.to_path_buf(),
        source,
    })?;

    let mut in_cert = false;
    let mut ended = false;
    let mut b64 = String::new();
    for line in pem.lines() {
        let trimmed = line.trim();
        if !in_cert {
            if trimmed == "-----BEGIN CERTIFICATE-----" {
                in_cert = true;
            }
            continue;
        }
        if trimmed == "-----END CERTIFICATE-----" {
            ended = true;
            break;
        }
        if !trimmed.is_empty() {
            b64.push_str(trimmed);
        }
    }

    if !in_cert || !ended || b64.is_empty() {
        return Err(TlsError::InvalidPem {
            path: cert_pem_path.to_path_buf(),
            reason: "missing complete CERTIFICATE PEM block".to_string(),
        });
    }

    let der = BASE64_STANDARD
        .decode(b64)
        .map_err(|err| TlsError::InvalidPem {
            path: cert_pem_path.to_path_buf(),
            reason: format!("invalid base64 payload: {err}"),
        })?;
    if der.is_empty() {
        return Err(TlsError::InvalidPem {
            path: cert_pem_path.to_path_buf(),
            reason: "decoded DER certificate is empty".to_string(),
        });
    }

    Ok(hex::encode(Sha256::digest(&der)))
}

/// Loads a [`RustlsConfig`] from PEM certificate and private key files using the `ring` provider.
pub async fn load_rustls_config(cert_path: &Path, key_path: &Path) -> Result<RustlsConfig, TlsError> {
    ensure_crypto_provider();
    RustlsConfig::from_pem_file(cert_path, key_path)
        .await
        .map_err(TlsError::RustlsLoad)
}

fn write_file_atomic(path: &Path, contents: &[u8], secret: bool) -> Result<(), TlsError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tls-file");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", Uuid::now_v7().simple()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(if secret { 0o600 } else { 0o644 });
    }
    let _ = secret;

    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp_path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if secret { 0o600 } else { 0o644 };
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    })();

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(TlsError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}
