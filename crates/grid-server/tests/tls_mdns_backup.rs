mod common;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use common::TestDb;
use flate2::write::GzEncoder;
use flate2::Compression;
use grid_proto::ServerInfoResponse;
use grid_server::backup::{
    create_backup, pack_directory_archive, redact_database_url, restore_backup,
    restore_backup_with_options, unpack_and_verify_archive, BackupFileEntry, BackupManifest,
    BACKUP_MANIFEST_VERSION, DB_DUMP_ARCHIVE_PATH, MANIFEST_FILE_NAME, MAX_MANIFEST_BYTES,
};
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
use tar::{Builder, EntryType, Header};
use time::OffsetDateTime;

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

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn append_regular_file(
    builder: &mut Builder<GzEncoder<fs::File>>,
    path: &str,
    contents: &[u8],
    mode: u32,
) {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_size(contents.len() as u64);
    header.set_mode(mode);
    header.set_cksum();
    // Write the path bytes directly into the tar header so tests can craft
    // adversarial paths (`../../escape`, `/etc/evil`, backslashes) rejected by `set_path`.
    if path.len() <= 100 {
        let gnu = header.as_gnu_mut().expect("gnu header");
        gnu.name.fill(0);
        gnu.name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_cksum();
        builder.append(&header, contents).expect("append raw entry");
    } else {
        builder
            .append_data(&mut header, path, contents)
            .expect("append entry");
    }
}

fn write_custom_tar_gz(archive_path: &Path, build_fn: impl FnOnce(&mut Builder<GzEncoder<fs::File>>)) {
    let file = fs::File::create(archive_path).expect("create tar.gz");
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = Builder::new(encoder);
    build_fn(&mut builder);
    let encoder = builder.into_inner().expect("finish tar");
    encoder.finish().expect("finish gzip");
}

fn append_manifest(
    builder: &mut Builder<GzEncoder<fs::File>>,
    files: Vec<(&str, &[u8])>,
) {
    let manifest = BackupManifest {
        version: BACKUP_MANIFEST_VERSION,
        created_at: OffsetDateTime::now_utc(),
        files: files
            .into_iter()
            .map(|(path, bytes)| BackupFileEntry {
                path: path.to_string(),
                size_bytes: bytes.len() as u64,
                sha256: sha256_hex(bytes),
            })
            .collect(),
    };
    let json = serde_json::to_vec_pretty(&manifest).expect("serialize manifest");
    append_regular_file(builder, MANIFEST_FILE_NAME, &json, 0o644);
}

fn tool_available(name: &str) -> bool {
    std::process::Command::new(name)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn backup_manifest_verification_rejects_tampered_checksum_and_path_traversal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dest_data = dir.path().join("dest_data");
    let dest_uploads = dest_data.join("uploads");
    fs::create_dir_all(&dest_uploads).expect("create dest uploads");
    let sentinel = dest_uploads.join("sentinel.txt");
    fs::write(&sentinel, b"do-not-touch").expect("write sentinel");

    // 1. Tampered file byte with mismatched SHA-256 in manifest.json
    let tampered_archive = dir.path().join("tampered.tar.gz");
    let dump_bytes = b"PGDMP-fake-dump";
    let original_upload = b"hello world";
    let tampered_upload = b"hello Xorld";
    write_custom_tar_gz(&tampered_archive, |b| {
        append_manifest(
            b,
            vec![
                (DB_DUMP_ARCHIVE_PATH, dump_bytes),
                ("uploads/aa/bb/file.bin", original_upload),
            ],
        );
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        append_regular_file(b, "uploads/aa/bb/file.bin", tampered_upload, 0o644);
    });
    let stage = tempfile::tempdir().expect("stage");
    assert!(
        unpack_and_verify_archive(&tampered_archive, stage.path()).is_err(),
        "tampered checksum must fail verification"
    );
    assert!(
        restore_backup("postgres://grid:pass@127.0.0.1:5432/grid", &dest_data, &tampered_archive)
            .is_err(),
        "restore_backup must reject tampered archive"
    );
    assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");

    // 2. Path traversal entry `../../escape`
    let traversal_archive = dir.path().join("traversal.tar.gz");
    let escape_target = dir.path().join("escaped.txt");
    write_custom_tar_gz(&traversal_archive, |b| {
        append_manifest(b, vec![(DB_DUMP_ARCHIVE_PATH, dump_bytes)]);
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        append_regular_file(b, "../../escaped.txt", b"pwned", 0o644);
    });
    let nested_stage_parent = dir.path().join("a").join("b");
    fs::create_dir_all(&nested_stage_parent).unwrap();
    let nested_stage = nested_stage_parent.join("stage");
    assert!(
        unpack_and_verify_archive(&traversal_archive, &nested_stage).is_err(),
        "path traversal entry must be rejected"
    );
    assert!(!escape_target.exists(), "escaped file must not be written");
    assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");

    // 3. Absolute path entry `/etc/evil`
    let abs_archive = dir.path().join("abs.tar.gz");
    write_custom_tar_gz(&abs_archive, |b| {
        append_manifest(b, vec![(DB_DUMP_ARCHIVE_PATH, dump_bytes)]);
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        append_regular_file(b, "/tmp/grid_should_never_exist", b"pwned", 0o644);
    });
    let stage = tempfile::tempdir().expect("stage");
    assert!(
        unpack_and_verify_archive(&abs_archive, stage.path()).is_err(),
        "absolute path entry must be rejected"
    );
    assert!(!Path::new("/tmp/grid_should_never_exist").exists());

    // 4. Backslash traversal entry
    let backslash_archive = dir.path().join("backslash.tar.gz");
    write_custom_tar_gz(&backslash_archive, |b| {
        append_manifest(b, vec![(DB_DUMP_ARCHIVE_PATH, dump_bytes)]);
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        append_regular_file(b, r"uploads\..\..\evil", b"pwned", 0o644);
    });
    let stage = tempfile::tempdir().expect("stage");
    assert!(
        unpack_and_verify_archive(&backslash_archive, stage.path()).is_err(),
        "backslash path entry must be rejected"
    );

    // 5. Symlink entry
    let symlink_archive = dir.path().join("symlink.tar.gz");
    write_custom_tar_gz(&symlink_archive, |b| {
        append_manifest(b, vec![(DB_DUMP_ARCHIVE_PATH, dump_bytes)]);
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_link_name("/etc/passwd").unwrap();
        header.set_cksum();
        b.append_data(&mut header, "uploads/evil_link", std::io::empty())
            .expect("append symlink");
    });
    let stage = tempfile::tempdir().expect("stage");
    assert!(
        unpack_and_verify_archive(&symlink_archive, stage.path()).is_err(),
        "symlink entry must be rejected"
    );

    // 6. Hardlink entry
    let hardlink_archive = dir.path().join("hardlink.tar.gz");
    write_custom_tar_gz(&hardlink_archive, |b| {
        append_manifest(b, vec![(DB_DUMP_ARCHIVE_PATH, dump_bytes)]);
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Link);
        header.set_size(0);
        header.set_mode(0o644);
        header.set_link_name(DB_DUMP_ARCHIVE_PATH).unwrap();
        header.set_cksum();
        b.append_data(&mut header, "uploads/evil_hardlink", std::io::empty())
            .expect("append hardlink");
    });
    let stage = tempfile::tempdir().expect("stage");
    assert!(
        unpack_and_verify_archive(&hardlink_archive, stage.path()).is_err(),
        "hardlink entry must be rejected"
    );

    // 7. Unexpected regular file not listed in manifest.json
    let extra_file_archive = dir.path().join("extra.tar.gz");
    write_custom_tar_gz(&extra_file_archive, |b| {
        append_manifest(b, vec![(DB_DUMP_ARCHIVE_PATH, dump_bytes)]);
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        append_regular_file(b, "uploads/unlisted.bin", b"sneaky", 0o644);
    });
    let stage = tempfile::tempdir().expect("stage");
    assert!(
        unpack_and_verify_archive(&extra_file_archive, stage.path()).is_err(),
        "unexpected file not in manifest must be rejected"
    );

    // 8. Duplicate tar entry
    let dup_archive = dir.path().join("dup.tar.gz");
    write_custom_tar_gz(&dup_archive, |b| {
        append_manifest(
            b,
            vec![
                (DB_DUMP_ARCHIVE_PATH, dump_bytes),
                ("uploads/aa/bb/dup.bin", b"first"),
            ],
        );
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        append_regular_file(b, "uploads/aa/bb/dup.bin", b"first", 0o644);
        append_regular_file(b, "uploads/aa/bb/dup.bin", b"second", 0o644);
    });
    let stage = tempfile::tempdir().expect("stage");
    assert!(
        unpack_and_verify_archive(&dup_archive, stage.path()).is_err(),
        "duplicate tar entry must be rejected"
    );

    // 9. Missing manifest.json
    let missing_manifest_archive = dir.path().join("no_manifest.tar.gz");
    write_custom_tar_gz(&missing_manifest_archive, |b| {
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
    });
    let stage = tempfile::tempdir().expect("stage");
    assert!(
        unpack_and_verify_archive(&missing_manifest_archive, stage.path()).is_err(),
        "archive missing manifest.json must be rejected"
    );

    // 10. Oversized manifest.json declared in tar header is rejected BEFORE extraction.
    let oversized_manifest_archive = dir.path().join("oversized_manifest.tar.gz");
    write_custom_tar_gz(&oversized_manifest_archive, |b| {
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(MAX_MANIFEST_BYTES + 1);
        header.set_mode(0o644);
        header.set_cksum();
        let gnu = header.as_gnu_mut().expect("gnu header");
        gnu.name.fill(0);
        gnu.name[..MANIFEST_FILE_NAME.len()].copy_from_slice(MANIFEST_FILE_NAME.as_bytes());
        header.set_cksum();
        // Write only the header without needing to allocate 64 MiB+ on disk.
        b.get_mut().write_all(header.as_bytes()).expect("write header");
    });
    let stage = tempfile::tempdir().expect("stage");
    let err = unpack_and_verify_archive(&oversized_manifest_archive, stage.path())
        .expect_err("oversized manifest.json must be rejected before extraction");
    assert!(
        err.to_string().contains("maximum allowed size"),
        "unexpected oversized manifest error: {err}"
    );
    assert!(
        !stage.path().join(MANIFEST_FILE_NAME).exists(),
        "oversized manifest.json must not be created on disk"
    );

    // 11. Non-force restore refuses overwriting non-empty destination uploads/
    let valid_archive = dir.path().join("valid.tar.gz");
    write_custom_tar_gz(&valid_archive, |b| {
        append_manifest(
            b,
            vec![
                (DB_DUMP_ARCHIVE_PATH, dump_bytes),
                ("uploads/aa/bb/new.bin", b"new-data"),
            ],
        );
        append_regular_file(b, DB_DUMP_ARCHIVE_PATH, dump_bytes, 0o644);
        append_regular_file(b, "uploads/aa/bb/new.bin", b"new-data", 0o644);
    });
    let err = restore_backup_with_options(
        "postgres://grid:supersecret@127.0.0.1:5432/grid",
        &dest_data,
        &valid_archive,
        false,
    )
    .expect_err("non-force restore into non-empty uploads must refuse");
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("--force"),
        "refusal message should mention --force, got: {err_msg}"
    );
    assert!(
        !err_msg.contains("supersecret"),
        "error message must never leak DB password"
    );
    assert_eq!(fs::read(&sentinel).unwrap(), b"do-not-touch");
}

#[tokio::test]
async fn backup_and_restore_roundtrip_uploads_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source_dir = dir.path().join("source");
    fs::create_dir_all(source_dir.join("db")).unwrap();
    fs::create_dir_all(source_dir.join("uploads/01/23")).unwrap();
    fs::create_dir_all(source_dir.join("uploads/ab/cd")).unwrap();
    fs::create_dir_all(source_dir.join("tls")).unwrap();

    fs::write(source_dir.join("db/grid.dump"), b"dummy-custom-dump").unwrap();
    fs::write(source_dir.join("uploads/01/23/sample.bin"), b"\x00\x01\x02grid-upload").unwrap();
    fs::write(source_dir.join("uploads/ab/cd/nested.txt"), b"nested attachment").unwrap();
    fs::write(source_dir.join("tls/ca.crt"), b"ca-cert-pem").unwrap();
    fs::write(source_dir.join("tls/server.crt"), b"server-cert-pem").unwrap();
    let key_path = source_dir.join("tls/server.key");
    fs::write(&key_path, b"server-key-pem").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    let archive_path = dir.path().join("backups/grid-backup.tar.gz");
    let manifest = pack_directory_archive(&source_dir, &archive_path).expect("pack archive");
    assert_eq!(manifest.version, BACKUP_MANIFEST_VERSION);
    assert!(archive_path.exists());
    let backup_entries: Vec<String> = fs::read_dir(archive_path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        backup_entries,
        vec!["grid-backup.tar.gz".to_string()],
        "no temp archive files should remain after persist"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let archive_mode = fs::metadata(&archive_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(archive_mode, 0o600, "backup archive must be mode 0600");
    }

    let paths: Vec<&str> = manifest.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        vec![
            "db/grid.dump",
            "tls/ca.crt",
            "tls/server.crt",
            "tls/server.key",
            "uploads/01/23/sample.bin",
            "uploads/ab/cd/nested.txt",
        ]
    );
    for entry in &manifest.files {
        assert_eq!(entry.sha256.len(), 64);
        assert!(entry
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    }

    let restored_stage = tempfile::tempdir().expect("restored stage");
    let verified = unpack_and_verify_archive(&archive_path, restored_stage.path())
        .expect("unpack and verify");
    assert_eq!(verified.version, manifest.version);
    assert_eq!(verified.files, manifest.files);

    assert_eq!(
        fs::read(restored_stage.path().join("uploads/01/23/sample.bin")).unwrap(),
        b"\x00\x01\x02grid-upload"
    );
    assert_eq!(
        fs::read(restored_stage.path().join("uploads/ab/cd/nested.txt")).unwrap(),
        b"nested attachment"
    );
    assert_eq!(
        fs::read(restored_stage.path().join("tls/server.key")).unwrap(),
        b"server-key-pem"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(restored_stage.path().join("tls/server.key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "restored TLS private key must remain 0600");
    }

    // URL redaction sanity check
    let redacted = redact_database_url("postgres://grid:s3cr3t!@127.0.0.1:5432/grid");
    assert!(!redacted.contains("s3cr3t!"));
    assert!(redacted.contains("127.0.0.1:5432/grid"));

    // Verify failing pg_restore leaves live uploads/ untouched and cleans up .new staging dirs.
    let fail_data = dir.path().join("fail_restore_data");
    fs::create_dir_all(fail_data.join("uploads")).unwrap();
    fs::write(fail_data.join("uploads/keep.txt"), b"keep-me").unwrap();
    let fail_err = restore_backup(
        "postgres://grid:do_not_leak@127.0.0.1:1/grid",
        &fail_data,
        &archive_path,
    )
    .expect_err("restore against unreachable db or missing pg_restore must fail");
    assert!(!fail_err.to_string().contains("do_not_leak"));
    assert_eq!(fs::read(fail_data.join("uploads/keep.txt")).unwrap(), b"keep-me");
    let remaining: Vec<String> = fs::read_dir(&fail_data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        remaining,
        vec!["uploads".to_string()],
        "failed restore must clean up all .new staging directories"
    );

    // If pg_dump and pg_restore are installed in this container, run a full DB + uploads roundtrip.
    if tool_available("pg_dump") && tool_available("pg_restore") {
        let db = TestDb::new().await;
        let db_url = db.url();
        let pool = db.pool.clone();

        let src_data = dir.path().join("full_src_data");
        fs::create_dir_all(src_data.join("uploads/ff/ee")).unwrap();
        fs::write(src_data.join("uploads/ff/ee/doc.txt"), b"persisted-file").unwrap();
        generate_local_ca_and_leaf(&src_data.join("tls"), &["grid.local".to_string()], &[])
            .expect("generate tls");

        bootstrap_workspace(
            &pool,
            "Backup Test WS",
            Some(BootstrapAdmin {
                username: "admin".to_string(),
                password: "correct-horse-battery-staple".to_string(),
                display_name: Some("Admin".to_string()),
            }),
        )
        .await
        .expect("bootstrap");

        let full_archive = dir.path().join("full.tar.gz");
        let db_url_for_backup = db_url.clone();
        let src_data_for_backup = src_data.clone();
        let archive_for_backup = full_archive.clone();
        tokio::task::spawn_blocking(move || {
            create_backup(&db_url_for_backup, &src_data_for_backup, &archive_for_backup)
        })
        .await
        .unwrap()
        .expect("create_backup");

        // Mutate workspace name and uploads before restore.
        sqlx::query("UPDATE workspace_settings SET name = 'Corrupted WS' WHERE id = 1")
            .execute(&pool)
            .await
            .expect("mutate ws");
        let dst_data = dir.path().join("full_dst_data");
        fs::create_dir_all(dst_data.join("uploads")).unwrap();
        fs::write(dst_data.join("uploads/stale.txt"), b"stale").unwrap();

        let db_url_for_restore = db_url.clone();
        let dst_data_for_restore = dst_data.clone();
        tokio::task::spawn_blocking(move || {
            restore_backup(&db_url_for_restore, &dst_data_for_restore, &full_archive)
        })
        .await
        .unwrap()
        .expect("restore_backup");

        let restored_name: String =
            sqlx::query_scalar("SELECT name FROM workspace_settings WHERE id = 1")
                .fetch_one(&pool)
                .await
                .expect("fetch restored name");
        assert_eq!(restored_name, "Backup Test WS");
        assert!(!dst_data.join("uploads/stale.txt").exists());
        assert_eq!(
            fs::read(dst_data.join("uploads/ff/ee/doc.txt")).unwrap(),
            b"persisted-file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dst_data.join("tls/server.key"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }

        db.cleanup().await;
    }
}
