//! Integration tests for Hybrid Post-Quantum TLS 1.3 (`X25519MLKEM768`) handshake
//! negotiation and SPIFFE X.509-SVID client certificate verification.

use std::sync::Arc;

use nest_objects::tls::{
    build_pq_tls_client_config, build_pq_tls_server_config, generate_self_signed_p256_cert,
    EphemeralCa, SpiffeClientCertVerifier, DEFAULT_SPIFFE_PREFIX,
};
use rustls::{NamedGroup, RootCertStore};
use rustls_pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

#[tokio::test]
async fn negotiates_x25519mlkem768_hybrid_pq_tls13_over_loopback() {
    let bundle = generate_self_signed_p256_cert(
        "localhost",
        Some("spiffe://penguintech.io/alpha/nest-objects"),
    )
    .expect("generate server cert");

    let mut roots = RootCertStore::empty();
    roots.add(bundle.ca_cert_der).expect("add server root");

    let server_cfg =
        build_pq_tls_server_config(vec![bundle.leaf_cert_der], bundle.leaf_key_der, None)
            .expect("build server config");
    let client_cfg = build_pq_tls_client_config(roots, None).expect("build client config");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
    let server_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut tls = acceptor.accept(tcp).await.expect("server handshake");
        let kx = tls
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .expect("kx group negotiated");
        assert_eq!(kx.name(), NamedGroup::X25519MLKEM768);
        assert_eq!(
            tls.get_ref().1.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf).await.expect("read ping");
        assert_eq!(&buf, b"ping");
        tls.write_all(b"pong").await.expect("write pong");
        tls.shutdown().await.expect("shutdown");
    });

    let connector = TlsConnector::from(Arc::new(client_cfg));
    let tcp = TcpStream::connect(addr).await.expect("connect");
    let server_name = ServerName::try_from("localhost").expect("server name");
    let mut tls = connector
        .connect(server_name, tcp)
        .await
        .expect("client handshake");

    let client_kx = tls
        .get_ref()
        .1
        .negotiated_key_exchange_group()
        .expect("client kx group");
    assert_eq!(client_kx.name(), NamedGroup::X25519MLKEM768);
    assert_eq!(format!("{:?}", client_kx.name()), "X25519MLKEM768");

    tls.write_all(b"ping").await.expect("write ping");
    let mut resp = [0u8; 4];
    tls.read_exact(&mut resp).await.expect("read pong");
    assert_eq!(&resp, b"pong");

    server_task.await.expect("server task clean");
}

#[tokio::test]
async fn spiffe_mtls_accepts_valid_svid_and_rejects_missing_spiffe_san() {
    let ca = EphemeralCa::generate("nest-spiffe-test-ca").expect("ca");
    let server_leaf = ca
        .issue_leaf(
            "localhost",
            Some("spiffe://penguintech.io/alpha/nest-objects"),
        )
        .expect("server leaf");
    let valid_client = ca
        .issue_leaf(
            "client-ok",
            Some("spiffe://penguintech.io/alpha/nest-db-proxy"),
        )
        .expect("valid client cert");
    let bad_client = ca.issue_leaf("client-no-spiffe", None).expect("bad client");

    let mut roots = RootCertStore::empty();
    roots.add(ca.ca_cert_der).expect("add ca root");

    let spiffe_verifier = Arc::new(
        SpiffeClientCertVerifier::new(Arc::new(roots.clone()), DEFAULT_SPIFFE_PREFIX)
            .expect("spiffe verifier"),
    );

    let server_cfg = Arc::new(
        build_pq_tls_server_config(
            vec![server_leaf.cert_der],
            server_leaf.key_der,
            Some(spiffe_verifier),
        )
        .expect("server cfg"),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let acceptor = TlsAcceptor::from(server_cfg);

    // 1. Valid SPIFFE SVID succeeds with X25519MLKEM768.
    let acc1 = acceptor.clone();
    let t1 = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept 1");
        let tls = acc1.accept(tcp).await.expect("valid SVID accepted");
        assert_eq!(
            tls.get_ref()
                .1
                .negotiated_key_exchange_group()
                .expect("kx")
                .name(),
            NamedGroup::X25519MLKEM768
        );
        listener
    });

    let valid_client_cfg = build_pq_tls_client_config(
        roots.clone(),
        Some((vec![valid_client.cert_der], valid_client.key_der)),
    )
    .expect("valid client cfg");
    let tcp1 = TcpStream::connect(addr).await.expect("connect 1");
    let conn1 = TlsConnector::from(Arc::new(valid_client_cfg))
        .connect(ServerName::try_from("localhost").expect("sn"), tcp1)
        .await
        .expect("mTLS handshake ok");
    drop(conn1);
    let listener = t1.await.expect("t1");

    // 2. Client cert lacking SPIFFE URI SAN is rejected by server verifier.
    let acc2 = acceptor;
    let t2 = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept 2");
        let res = acc2.accept(tcp).await;
        assert!(res.is_err(), "cert without SPIFFE URI must be rejected");
    });

    let bad_client_cfg =
        build_pq_tls_client_config(roots, Some((vec![bad_client.cert_der], bad_client.key_der)))
            .expect("bad client cfg");
    let tcp2 = TcpStream::connect(addr).await.expect("connect 2");
    if let Ok(mut stream) = TlsConnector::from(Arc::new(bad_client_cfg))
        .connect(ServerName::try_from("localhost").expect("sn"), tcp2)
        .await
    {
        // Under TLS 1.3, client may finish before reading server's Certificate alert.
        let mut buf = [0u8; 1];
        assert!(stream.read(&mut buf).await.is_err());
    }
    t2.await.expect("t2");
}
