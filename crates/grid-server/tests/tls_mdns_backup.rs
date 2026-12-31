mod common;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use common::TestDb;
use grid_proto::ServerInfoResponse;
use grid_server::net::mdns::{build_service_properties, normalize_dns_hostname, SERVICE_TYPE};
use grid_server::net::tls::{
    cert_sha256_fingerprint, ensure_crypto_provider, generate_local_ca_and_leaf,
    generate_local_ca_and_leaf_with_options, load_rustls_config,
};
use grid_server::{bootstrap_workspace, build_router, AppState, BootstrapAdmin, Config};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme, StreamOwned};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn test_config(data_dir: &Path) -> Config {
    let env = HashMap::from([
        (
            "GRID_DATABASE_URL".to_string(),
            "postgres://grid:pass@127.0.0.1:5432/grid".to_string(),
        ),
        ("GRID_JWT_SECRET".to_string(), "test-jwt-secret".to_string()),
        ("GRID_MASTER_KEY".to_string(), "ab".repeat(32)),
        (
            "GRID_DATA_DIR".to_string(),
            data_dir.to_string_lossy().into_owned(),
        ),
        ("GRID_TLS_ENABLED".to_string(), "true".to_string()),
    ]);
    Config::from_env_and_file_with(None, |k| env.get(k).cloned()).unwrap()
}

fn parse_first_cert_der(path: &Path) -> CertificateDer<'static> {
    let pem = fs::read_to_string(path).expect("read cert pem");
    let mut in_cert = false;
    let mut b64 = String::new();
    for line in pem.lines() {
        let trimmed = line.trim();
        if trimmed == "-----BEGIN CERTIFICATE-----" {
            in_cert = true;
            continue;
        }
        if trimmed == "-----END CERTIFICATE-----" {
            break;
        }
        if in_cert && !trimmed.is_empty() {
            b64.push_str(trimmed);
        }
    }
    let der = BASE64_STANDARD.decode(b64).expect("decode cert base64");
    CertificateDer::from(der)
}

#[derive(Debug)]
struct FingerprintCapturingVerifier {
    seen_sha256: Arc<Mutex<Option<String>>>,
    inner: Arc<dyn ServerCertVerifier>,
}

impl ServerCertVerifier for FingerprintCapturingVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let fp = hex::encode(Sha256::digest(end_entity.as_ref()));
        *self.seen_sha256.lock().unwrap() = Some(fp);
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

fn https_get(
    addr: SocketAddr,
    server_name: ServerName<'static>,
    ca_cert_path: &Path,
    path: &str,
    host_header: &str,
) -> (String, String) {
    ensure_crypto_provider();
    let mut roots = RootCertStore::empty();
    roots
        .add(parse_first_cert_der(ca_cert_path))
        .expect("add local CA cert");
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(
        Arc::new(roots),
        Arc::clone(&provider),
    )
    .build()
    .expect("build webpki verifier");
    let seen = Arc::new(Mutex::new(None));
    let verifier = Arc::new(FingerprintCapturingVerifier {
        seen_sha256: Arc::clone(&seen),
        inner,
    });

    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("default protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    let conn = ClientConnection::new(Arc::new(cfg), server_name).expect("tls client conn");
    let sock = TcpStream::connect(addr).expect("tcp connect");
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    sock.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut stream = StreamOwned::new(conn, sock);
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    let fp = seen.lock().unwrap().clone().expect("captured leaf fingerprint");
    (response, fp)
}

#[test]
fn generate_local_ca_and_leaf_writes_valid_certs_and_0600_keys_with_sans() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tls_dir = dir.path().join("tls");
    let san_names = vec!["grid.local".to_string(), "lab.internal".to_string()];
    let san_ips: Vec<IpAddr> = vec![
        "127.0.0.1".parse().unwrap(),
        "192.168.1.42".parse().unwrap(),
    ];

    let paths = generate_local_ca_and_leaf(&tls_dir, &san_names, &san_ips).expect("generate tls");
    assert_eq!(paths.ca_cert, tls_dir.join("ca.crt"));
    assert_eq!(paths.ca_key, tls_dir.join("ca.key"));
    assert_eq!(paths.server_cert, tls_dir.join("server.crt"));
    assert_eq!(paths.server_key, tls_dir.join("server.key"));

    let ca_cert_pem = fs::read_to_string(&paths.ca_cert).expect("read ca.crt");
    let ca_key_pem = fs::read_to_string(&paths.ca_key).expect("read ca.key");
    let server_cert_pem = fs::read_to_string(&paths.server_cert).expect("read server.crt");
    let server_key_pem = fs::read_to_string(&paths.server_key).expect("read server.key");

    assert!(ca_cert_pem.contains("BEGIN CERTIFICATE"));
    assert!(ca_key_pem.contains("BEGIN PRIVATE KEY"));
    assert!(server_cert_pem.contains("BEGIN CERTIFICATE"));
    assert!(server_key_pem.contains("BEGIN PRIVATE KEY"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ca_mode = fs::metadata(&paths.ca_key).unwrap().permissions().mode() & 0o777;
        let server_mode = fs::metadata(&paths.server_key).unwrap().permissions().mode() & 0o777;
        assert_eq!(ca_mode, 0o600, "ca.key must be 0600");
        assert_eq!(server_mode, 0o600, "server.key must be 0600");
    }

    // Verify SANs are encoded in the leaf certificate DER.
    let leaf_der = parse_first_cert_der(&paths.server_cert);
    let leaf_bytes = leaf_der.as_ref();
    assert!(
        leaf_bytes
            .windows(b"grid.local".len())
            .any(|w| w == b"grid.local"),
        "missing grid.local DNS SAN"
    );
    assert!(
        leaf_bytes
            .windows(b"lab.internal".len())
            .any(|w| w == b"lab.internal"),
        "missing lab.internal DNS SAN"
    );
    assert!(
        leaf_bytes.windows(4).any(|w| w == [127, 0, 0, 1]),
        "missing 127.0.0.1 IP SAN"
    );
    assert!(
        leaf_bytes.windows(4).any(|w| w == [192, 168, 1, 42]),
        "missing 192.168.1.42 IP SAN"
    );

    // Calling again without rotate must be idempotent.
    let paths_again =
        generate_local_ca_and_leaf(&tls_dir, &san_names, &san_ips).expect("idempotent generate");
    assert_eq!(paths_again, paths);
    assert_eq!(fs::read_to_string(&paths.ca_cert).unwrap(), ca_cert_pem);
    assert_eq!(
        fs::read_to_string(&paths.server_cert).unwrap(),
        server_cert_pem
    );

    // Calling with force_rotate=true must replace certs and preserve 0600 mode on keys.
    let old_fp = cert_sha256_fingerprint(&paths.server_cert).expect("old fp");
    generate_local_ca_and_leaf_with_options(&tls_dir, &san_names, &san_ips, true)
        .expect("rotate tls");
    let new_fp = cert_sha256_fingerprint(&paths.server_cert).expect("new fp");
    assert_ne!(old_fp, new_fp, "rotation must generate a new leaf cert");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&paths.ca_key).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&paths.server_key).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Empty SAN inputs default to localhost + loopback IPs.
    let default_dir = dir.path().join("tls-defaults");
    let default_paths =
        generate_local_ca_and_leaf(&default_dir, &[], &[]).expect("generate defaults");
    let default_der = parse_first_cert_der(&default_paths.server_cert);
    let default_bytes = default_der.as_ref();
    assert!(default_bytes
        .windows(b"localhost".len())
        .any(|w| w == b"localhost"));
    assert!(default_bytes.windows(4).any(|w| w == [127, 0, 0, 1]));
    let v6_loopback: [u8; 16] = "::1".parse::<std::net::Ipv6Addr>().unwrap().octets();
    assert!(default_bytes.windows(16).any(|w| w == v6_loopback));
}

#[tokio::test]
async fn load_rustls_config_serves_https_healthz_and_matches_fingerprint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let tls_dir = dir.path().join("tls");
    let paths = generate_local_ca_and_leaf(
        &tls_dir,
        &["grid.local".to_string()],
        &["127.0.0.1".parse().unwrap()],
    )
    .expect("generate tls");

    let expected_fp = cert_sha256_fingerprint(&paths.server_cert).expect("cert fingerprint");
    assert_eq!(expected_fp.len(), 64);
    assert!(expected_fp
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

    let rustls_config = load_rustls_config(&paths.server_cert, &paths.server_key)
        .await
        .expect("load rustls config");

    let db = TestDb::new().await;
    let pool = db.pool.clone();
    let cfg = test_config(dir.path());
    let fp_for_task = expected_fp.clone();

    let result = tokio::spawn(async move {
        bootstrap_workspace(
            &pool,
            "TLS Lab",
            Some(BootstrapAdmin {
                username: "admin".to_string(),
                password: "correct-horse-battery-staple".to_string(),
                display_name: Some("Admin".to_string()),
            }),
        )
        .await
        .expect("bootstrap");

        let state = AppState::new(pool, cfg).with_tls_fingerprint(Some(fp_for_task.clone()));
        let app = build_router(state);
        let handle = axum_server::Handle::new();
        let server_handle = handle.clone();
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().unwrap();

        let server_task = tokio::spawn(async move {
            axum_server::bind_rustls(bind_addr, rustls_config)
                .handle(server_handle)
                .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                .await
        });

        let bound_addr = tokio::time::timeout(Duration::from_secs(5), handle.listening())
            .await
            .expect("server listen timeout")
            .expect("server failed to bind");

        let ca_path = paths.ca_cert.clone();
        let (health_resp, health_fp) = tokio::task::spawn_blocking(move || {
            https_get(
                bound_addr,
                ServerName::try_from("127.0.0.1").unwrap(),
                &ca_path,
                "/healthz",
                "127.0.0.1",
            )
        })
        .await
        .expect("healthz task");
        assert!(
            health_resp.starts_with("HTTP/1.1 200 OK"),
            "unexpected healthz response: {health_resp}"
        );
        assert!(health_resp.contains("\"status\":\"ok\""));
        assert_eq!(health_fp, fp_for_task);

        let ca_path = paths.ca_cert.clone();
        let (info_resp, info_fp) = tokio::task::spawn_blocking(move || {
            https_get(
                bound_addr,
                ServerName::try_from("grid.local").unwrap(),
                &ca_path,
                "/api/v1/server/info",
                "grid.local",
            )
        })
        .await
        .expect("server info task");
        assert!(
            info_resp.starts_with("HTTP/1.1 200 OK"),
            "unexpected server info response: {info_resp}"
        );
        assert_eq!(info_fp, fp_for_task);
        let body = info_resp
            .split_once("\r\n\r\n")
            .expect("http header/body separator")
            .1;
        let info: ServerInfoResponse = serde_json::from_str(body).expect("parse ServerInfoResponse");
        assert_eq!(info.tls_fingerprint.as_deref(), Some(fp_for_task.as_str()));

        // Backwards compatibility: ServerInfoResponse without tls_fingerprint deserializes as None
        // and omits tls_fingerprint when serialized as None.
        let legacy_json = r#"{
            "workspace_name": "Legacy",
            "registration_mode": "invite_only",
            "protocol_version": 1,
            "max_upload_bytes": 1024,
            "capabilities": { "e2ee_v1": false, "voice_calls": false, "uploads": true }
        }"#;
        let legacy: ServerInfoResponse = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.tls_fingerprint, None);
        let reserialized = serde_json::to_value(&legacy).unwrap();
        assert!(reserialized.get("tls_fingerprint").is_none());

        handle.graceful_shutdown(Some(Duration::from_secs(5)));
        let res = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("shutdown timeout")
            .expect("server join");
        res.expect("server exit ok");
    })
    .await;

    db.cleanup().await;
    result.expect("load_rustls_config_serves_https_healthz_and_matches_fingerprint failed");
}

#[test]
fn mdns_service_properties_format_correctly() {
    assert_eq!(SERVICE_TYPE, "_grid._tcp.local.");
    assert_eq!(
        build_service_properties(None),
        vec![
            ("v".to_string(), "1".to_string()),
            ("tls".to_string(), "none".to_string()),
        ]
    );
    assert_eq!(
        build_service_properties(Some("")),
        vec![
            ("v".to_string(), "1".to_string()),
            ("tls".to_string(), "none".to_string()),
        ]
    );
    assert_eq!(
        build_service_properties(Some("0123abcd")),
        vec![
            ("v".to_string(), "1".to_string()),
            ("tls".to_string(), "0123abcd".to_string()),
        ]
    );
}

#[test]
fn normalized_mdns_hostname_matches_generated_tls_san() {
    let dir = tempfile::tempdir().expect("tempdir");
    let bare = normalize_dns_hostname("mybox").expect("normalize bare");
    let dotted = normalize_dns_hostname("grid.local.").expect("normalize trailing dot");
    let local = normalize_dns_hostname("lab.local").expect("normalize .local");
    assert_eq!(bare, "mybox.local");
    assert_eq!(dotted, "grid.local");
    assert_eq!(local, "lab.local");

    let paths =
        generate_local_ca_and_leaf(&dir.path().join("tls"), &[bare, dotted, local], &[])
            .expect("generate tls");
    let der = parse_first_cert_der(&paths.server_cert);
    let bytes = der.as_ref();
    for expected in [b"mybox.local".as_slice(), b"grid.local", b"lab.local"] {
        assert!(
            bytes.windows(expected.len()).any(|w| w == expected),
            "missing normalized SAN {:?}",
            std::str::from_utf8(expected).unwrap()
        );
    }
    assert!(
        !bytes
            .windows(b"grid.local.".len())
            .any(|w| w == b"grid.local."),
        "SAN must not contain trailing dot"
    );
}
