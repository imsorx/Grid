use crate::error::{ClientError, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};
use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;
use time::{Date, Month, OffsetDateTime, Time};

/// Trust policy used when verifying a Grid server's TLS certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsTrustPolicy {
    /// Trust only a leaf certificate whose DER SHA-256 fingerprint matches this hex string.
    PinnedSha256(String),
    /// Reject any certificate with [`ClientError::TlsUntrusted`] so the UI can prompt the user.
    PromptOnFirstUse,
    /// Trust leaf certificates signed by the given PEM-encoded local CA certificate(s).
    LocalCaPem(String),
}

/// Computes the lowercase, colon-free 64-character hex SHA-256 fingerprint of DER certificate bytes.
pub fn cert_sha256_fingerprint(der: &[u8]) -> String {
    hex::encode(Sha256::digest(der))
}

/// Formats a 64-character hex SHA-256 fingerprint as colon-separated uppercase byte pairs.
pub fn format_fingerprint_colon(hex_fp: &str) -> String {
    let cleaned: String = hex_fp
        .trim()
        .chars()
        .filter(|c| *c != ':')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    cleaned
        .as_bytes()
        .chunks(2)
        .filter_map(|pair| std::str::from_utf8(pair).ok())
        .collect::<Vec<_>>()
        .join(":")
}

/// Extracts a [`ClientError`] embedded in a TLS/IO error chain, if present.
pub fn extract_tls_client_error(err: &(dyn StdError + 'static)) -> Option<ClientError> {
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(e) = current {
        if let Some(client_err) = e.downcast_ref::<ClientError>() {
            return Some(client_err.clone());
        }
        if let Some(RustlsError::Other(other)) = e.downcast_ref::<RustlsError>() {
            if let Some(client_err) = other.0.downcast_ref::<ClientError>() {
                return Some(client_err.clone());
            }
        }
        if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
            if let Some(inner) = io_err.get_ref() {
                if let Some(found) = extract_tls_client_error(inner) {
                    return Some(found);
                }
            }
        }
        current = e.source();
    }
    None
}

enum VerifierMode {
    Pinned { expected_sha256: String },
    PromptOnFirstUse,
    LocalCa { inner: Arc<WebPkiServerVerifier> },
}

/// `rustls` certificate verifier implementing TOFU fingerprint pinning and local CA validation.
pub struct TofuCertVerifier {
    mode: VerifierMode,
    provider: Arc<CryptoProvider>,
}

impl fmt::Debug for TofuCertVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TofuCertVerifier").finish_non_exhaustive()
    }
}

impl TofuCertVerifier {
    /// Creates a new [`TofuCertVerifier`] for the given [`TlsTrustPolicy`] using `ring`.
    pub fn new(policy: TlsTrustPolicy) -> Result<Self> {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mode = match policy {
            TlsTrustPolicy::PinnedSha256(raw) => {
                let expected_sha256 = normalize_sha256_hex(&raw)?;
                VerifierMode::Pinned { expected_sha256 }
            }
            TlsTrustPolicy::PromptOnFirstUse => VerifierMode::PromptOnFirstUse,
            TlsTrustPolicy::LocalCaPem(pem) => {
                let mut roots = RootCertStore::empty();
                let mut reader = pem.as_bytes();
                let mut loaded = 0usize;
                for cert_res in rustls_pemfile::certs(&mut reader) {
                    let cert = cert_res.map_err(|e| {
                        ClientError::Protocol(format!("invalid local CA PEM: {e}"))
                    })?;
                    roots.add(cert).map_err(|e| {
                        ClientError::Protocol(format!("failed to add local CA cert: {e}"))
                    })?;
                    loaded += 1;
                }
                if loaded == 0 {
                    return Err(ClientError::Protocol(
                        "local CA PEM contains no certificates".into(),
                    ));
                }
                let inner = WebPkiServerVerifier::builder_with_provider(
                    Arc::new(roots),
                    Arc::clone(&provider),
                )
                .build()
                .map_err(|e| ClientError::Protocol(format!("failed to build CA verifier: {e}")))?;
                VerifierMode::LocalCa { inner }
            }
        };

        Ok(Self { mode, provider })
    }
}

impl ServerCertVerifier for TofuCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        match &self.mode {
            VerifierMode::LocalCa { inner } => inner.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            ),
            VerifierMode::PromptOnFirstUse => {
                let fp = cert_sha256_fingerprint(end_entity.as_ref());
                let host = server_name.to_str().into_owned();
                Err(RustlsError::Other(rustls::OtherError(Arc::new(
                    ClientError::TlsUntrusted {
                        host,
                        fingerprint_sha256: fp,
                    },
                ))))
            }
            VerifierMode::Pinned { expected_sha256 } => {
                let actual = cert_sha256_fingerprint(end_entity.as_ref());
                if &actual != expected_sha256 {
                    return Err(RustlsError::Other(rustls::OtherError(Arc::new(
                        ClientError::TlsFingerprintMismatch {
                            expected: expected_sha256.clone(),
                            actual,
                        },
                    ))));
                }
                let (not_before, not_after) = parse_x509_validity_unix(end_entity.as_ref())
                    .map_err(|_| RustlsError::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
                let now_secs = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
                if now_secs < not_before {
                    return Err(RustlsError::InvalidCertificate(
                        rustls::CertificateError::NotValidYet,
                    ));
                }
                if now_secs > not_after {
                    return Err(RustlsError::InvalidCertificate(
                        rustls::CertificateError::Expired,
                    ));
                }
                let parsed = webpki::EndEntityCert::try_from(end_entity)
                    .map_err(|_| RustlsError::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
                parsed
                    .verify_is_valid_for_subject_name(server_name)
                    .map_err(|_| {
                        RustlsError::InvalidCertificate(
                            rustls::CertificateError::NotValidForName,
                        )
                    })?;
                Ok(ServerCertVerified::assertion())
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        match &self.mode {
            VerifierMode::LocalCa { inner } => inner.verify_tls12_signature(message, cert, dss),
            _ => verify_tls12_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            ),
        }
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        match &self.mode {
            VerifierMode::LocalCa { inner } => inner.verify_tls13_signature(message, cert, dss),
            _ => verify_tls13_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            ),
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        match &self.mode {
            VerifierMode::LocalCa { inner } => inner.supported_verify_schemes(),
            _ => self
                .provider
                .signature_verification_algorithms
                .supported_schemes(),
        }
    }
}

/// Builds a `rustls::ClientConfig` using the `ring` crypto provider and [`TofuCertVerifier`].
pub fn build_tls_config(policy: TlsTrustPolicy) -> Result<ClientConfig> {
    let verifier = Arc::new(TofuCertVerifier::new(policy)?);
    let provider = Arc::clone(&verifier.provider);
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ClientError::Network(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(cfg)
}

fn normalize_sha256_hex(raw: &str) -> Result<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| *c != ':')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if cleaned.len() != 64 || !cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ClientError::Protocol(
            "SHA-256 fingerprint must be 64 hex characters".into(),
        ));
    }
    Ok(cleaned)
}

fn parse_x509_validity_unix(der: &[u8]) -> std::result::Result<(i64, i64), ()> {
    let (tag, cert_body, _) = read_tlv(der)?;
    if tag != 0x30 {
        return Err(());
    }
    let (tbs_tag, tbs_body, _) = read_tlv(cert_body)?;
    if tbs_tag != 0x30 {
        return Err(());
    }
    let mut rest = tbs_body;
    // Optional explicit [0] version
    if rest.first().copied() == Some(0xA0) {
        let (_, _, after) = read_tlv(rest)?;
        rest = after;
    }
    // serialNumber (INTEGER 0x02), signature (SEQUENCE 0x30), issuer (SEQUENCE 0x30)
    for expected_tag in [0x02, 0x30, 0x30] {
        let (t, _, after) = read_tlv(rest)?;
        if t != expected_tag {
            return Err(());
        }
        rest = after;
    }
    // validity (SEQUENCE 0x30)
    let (val_tag, val_body, _) = read_tlv(rest)?;
    if val_tag != 0x30 {
        return Err(());
    }
    let (nb_tag, nb_bytes, after_nb) = read_tlv(val_body)?;
    let (na_tag, na_bytes, _) = read_tlv(after_nb)?;
    let not_before = parse_asn1_time(nb_tag, nb_bytes)?;
    let not_after = parse_asn1_time(na_tag, na_bytes)?;
    Ok((not_before, not_after))
}

fn read_tlv(input: &[u8]) -> std::result::Result<(u8, &[u8], &[u8]), ()> {
    let &tag = input.first().ok_or(())?;
    let &len_byte = input.get(1).ok_or(())?;
    let (len, header_len) = if len_byte & 0x80 == 0 {
        (len_byte as usize, 2usize)
    } else {
        let num_bytes = (len_byte & 0x7F) as usize;
        if num_bytes == 0 || num_bytes > 4 || input.len() < 2 + num_bytes {
            return Err(());
        }
        let mut len = 0usize;
        for &b in &input[2..2 + num_bytes] {
            len = (len << 8) | (b as usize);
        }
        (len, 2 + num_bytes)
    };
    let end = header_len.checked_add(len).ok_or(())?;
    if input.len() < end {
        return Err(());
    }
    Ok((tag, &input[header_len..end], &input[end..]))
}

fn parse_asn1_time(tag: u8, bytes: &[u8]) -> std::result::Result<i64, ()> {
    let s = std::str::from_utf8(bytes).map_err(|_| ())?;
    let (year, rest) = match tag {
        0x17 => {
            // UTCTime: YYMMDDHHMMSSZ
            if s.len() != 13 || !s.ends_with('Z') {
                return Err(());
            }
            let yy: i32 = s[0..2].parse().map_err(|_| ())?;
            let year = if yy >= 50 { 1900 + yy } else { 2000 + yy };
            (year, &s[2..12])
        }
        0x18 => {
            // GeneralizedTime: YYYYMMDDHHMMSSZ
            if s.len() != 15 || !s.ends_with('Z') {
                return Err(());
            }
            let year: i32 = s[0..4].parse().map_err(|_| ())?;
            (year, &s[4..14])
        }
        _ => return Err(()),
    };
    let month_num: u8 = rest[0..2].parse().map_err(|_| ())?;
    let day: u8 = rest[2..4].parse().map_err(|_| ())?;
    let hour: u8 = rest[4..6].parse().map_err(|_| ())?;
    let min: u8 = rest[6..8].parse().map_err(|_| ())?;
    let sec: u8 = rest[8..10].parse().map_err(|_| ())?;
    let month = Month::try_from(month_num).map_err(|_| ())?;
    let date = Date::from_calendar_date(year, month, day).map_err(|_| ())?;
    let time = Time::from_hms(hour, min, sec).map_err(|_| ())?;
    Ok(OffsetDateTime::new_utc(date, time).unix_timestamp())
}
