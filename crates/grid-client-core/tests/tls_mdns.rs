use grid_client_core::error::ClientError;
use grid_client_core::net::mdns::{parse_mdns_service_info, SERVICE_TYPE};
use grid_client_core::net::tls::{
    build_tls_config, cert_sha256_fingerprint, extract_tls_client_error, format_fingerprint_colon,
    TlsTrustPolicy,
};
use mdns_sd::ServiceInfo;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, SanType,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use std::net::IpAddr;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::{TlsAcceptor, TlsConnector};

fn generate_self_signed(san: &str) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let cert = rcgen::generate_simple_self_signed(vec![san.to_string()]).expect("rcgen self-signed");
    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
    (cert_der, key_der)
}

async fn spawn_tls_echo_server(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> std::net::SocketAddr {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");

    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            if let Ok(mut tls_stream) = acceptor.accept(stream).await {
                let mut buf = [0u8; 4];
                if tls_stream.read_exact(&mut buf).await.is_ok() {
                    let _ = tls_stream.write_all(&buf).await;
                    let _ = tls_stream.shutdown().await;
                }
            }
        }
    });

    addr
}

async fn connect_and_ping(
    addr: std::net::SocketAddr,
    host: &str,
    policy: TlsTrustPolicy,
) -> std::result::Result<(), ClientError> {
    let client_cfg = build_tls_config(policy)?;
    let connector = TlsConnector::from(Arc::new(client_cfg));
    let tcp = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|e| ClientError::Network(e.to_string()))?;
    let server_name = ServerName::try_from(host.to_string())
        .map_err(|e| ClientError::Network(e.to_string()))?;

    let mut tls = connector.connect(server_name, tcp).await.map_err(|err| {
        extract_tls_client_error(&err).unwrap_or_else(|| ClientError::Network(err.to_string()))
    })?;

    tls.write_all(b"ping")
        .await
        .map_err(|e| ClientError::Network(e.to_string()))?;
    let mut reply = [0u8; 4];
    tls.read_exact(&mut reply)
        .await
        .map_err(|e| ClientError::Network(e.to_string()))?;
    assert_eq!(&reply, b"ping");
    Ok(())
}

#[tokio::test]
async fn tofu_verifier_accepts_pinned_fingerprint_and_rejects_mismatch() {
    let (cert_a, key_a) = generate_self_signed("localhost");
    let (cert_b, key_b) = generate_self_signed("localhost");
    let fp_a = cert_sha256_fingerprint(cert_a.as_ref());
    let fp_b = cert_sha256_fingerprint(cert_b.as_ref());
    assert_ne!(fp_a, fp_b);
    assert_eq!(fp_a.len(), 64);
    assert_eq!(
        format_fingerprint_colon(&fp_a).split(':').count(),
        32
    );

    let addr_a = spawn_tls_echo_server(vec![cert_a], key_a).await;
    connect_and_ping(
        addr_a,
        "localhost",
        TlsTrustPolicy::PinnedSha256(fp_a.clone()),
    )
    .await
    .expect("pinned cert A should succeed");

    let addr_b = spawn_tls_echo_server(vec![cert_b], key_b).await;
    let err = connect_and_ping(addr_b, "localhost", TlsTrustPolicy::PinnedSha256(fp_a.clone()))
        .await
        .expect_err("cert B must be rejected");
    assert_eq!(
        err,
        ClientError::TlsFingerprintMismatch {
            expected: fp_a,
            actual: fp_b,
        }
    );
}

#[tokio::test]
async fn tofu_verifier_surfaces_untrusted_fingerprint_when_unpinned() {
    let (cert, key) = generate_self_signed("localhost");
    let expected_fp = cert_sha256_fingerprint(cert.as_ref());
    let addr = spawn_tls_echo_server(vec![cert], key).await;

    let err = connect_and_ping(addr, "localhost", TlsTrustPolicy::PromptOnFirstUse)
        .await
        .expect_err("unpinned cert must surface TlsUntrusted");
    assert_eq!(
        err,
        ClientError::TlsUntrusted {
            host: "localhost".to_string(),
            fingerprint_sha256: expected_fp,
        }
    );
}

#[tokio::test]
async fn local_ca_policy_accepts_leaf_signed_by_ca() {
    let ca_key = KeyPair::generate().expect("ca key");
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Grid Test Local CA");
    let ca_cert = ca_params.self_signed(&ca_key).expect("self-signed ca");

    let leaf_key = KeyPair::generate().expect("leaf key");
    let mut leaf_params = CertificateParams::default();
    leaf_params.is_ca = IsCa::NoCa;
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.subject_alt_names = vec![
        SanType::DnsName("localhost".try_into().unwrap()),
        SanType::IpAddress("127.0.0.1".parse::<IpAddr>().unwrap()),
    ];
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, &ca_cert, &ca_key)
        .expect("signed leaf");

    let ca_pem = ca_cert.pem();
    let leaf_der = CertificateDer::from(leaf_cert.der().to_vec());
    let leaf_key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));

    let addr = spawn_tls_echo_server(vec![leaf_der], leaf_key_der).await;
    connect_and_ping(addr, "localhost", TlsTrustPolicy::LocalCaPem(ca_pem))
        .await
        .expect("leaf signed by local CA should be accepted");
}

#[test]
fn parse_mdns_service_info_extracts_txt_and_host_port() {
    let fp = "a".repeat(64);
    let props_v1 = [
        ("v", "1"),
        ("name", "Lab Server"),
        ("fp", fp.as_str()),
    ];
    let info_v1 = ServiceInfo::new(
        SERVICE_TYPE,
        "lab-server",
        "lab-server.local.",
        "192.168.1.50",
        8443,
        &props_v1[..],
    )
    .expect("service info v1");

    let parsed = parse_mdns_service_info(&info_v1).expect("v1 should parse");
    assert_eq!(parsed.name, "Lab Server");
    assert_eq!(parsed.host, "lab-server.local");
    assert_eq!(parsed.port, 8443);
    assert_eq!(parsed.tls_fingerprint.as_deref(), Some(fp.as_str()));
    assert_eq!(parsed.protocol_version, "1");
    assert_eq!(
        parsed.addresses,
        vec!["192.168.1.50".parse::<IpAddr>().unwrap()]
    );

    // Server's `tls` key and `none` value are also supported.
    let props_server = [("v", "1"), ("tls", "none")];
    let info_server = ServiceInfo::new(
        SERVICE_TYPE,
        "Grid",
        "grid.local.",
        "192.168.1.51",
        8080,
        &props_server[..],
    )
    .expect("service info server");
    let parsed_server = parse_mdns_service_info(&info_server).expect("server format should parse");
    assert_eq!(parsed_server.name, "Grid");
    assert_eq!(parsed_server.tls_fingerprint, None);

    // Non-matching protocol versions are filtered out.
    let props_v2 = [("v", "2"), ("name", "Future"), ("fp", fp.as_str())];
    let info_v2 = ServiceInfo::new(
        SERVICE_TYPE,
        "future",
        "future.local.",
        "192.168.1.52",
        8443,
        &props_v2[..],
    )
    .expect("service info v2");
    assert!(parse_mdns_service_info(&info_v2).is_none());
}

#[tokio::test]
async fn tofu_verifier_rejects_expired_pinned_cert() {
    let key = KeyPair::generate().expect("key");
    let mut params = CertificateParams::new(vec!["localhost".to_string()]).expect("params");
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(10);
    params.not_after = now - time::Duration::days(1);
    let cert = params.self_signed(&key).expect("expired self-signed");

    let cert_der = CertificateDer::from(cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let fp = cert_sha256_fingerprint(cert_der.as_ref());

    let addr = spawn_tls_echo_server(vec![cert_der], key_der).await;
    let err = connect_and_ping(addr, "localhost", TlsTrustPolicy::PinnedSha256(fp))
        .await
        .expect_err("expired pinned cert must be rejected");
    assert!(
        matches!(err, ClientError::Network(_)),
        "expected expired TLS error, got {err:?}"
    );
}
