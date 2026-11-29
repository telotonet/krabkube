use std::sync::Arc;

use krab_tls::{Identity, identity_from_peer, pki, tls};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::pem::PemObject;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

fn client_config(ca: &str, client: Option<(&str, &str)>, alpn: bool) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(ca.as_bytes()) {
        roots.add(c.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let b = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
    let mut cfg = match client {
        Some((cert, key)) => b
            .with_client_auth_cert(
                CertificateDer::pem_slice_iter(cert.as_bytes())
                    .collect::<Result<_, _>>()
                    .unwrap(),
                PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap(),
            )
            .unwrap(),
        None => b.with_no_client_auth(),
    };
    if alpn {
        cfg.alpn_protocols = vec![b"h2".to_vec()];
    }
    Arc::new(cfg)
}

struct Outcome {
    identity: Option<Identity>,
    alpn: Option<Vec<u8>>,
}

async fn handshake(
    server: &krab_tls::Pki,
    cfg: Arc<ClientConfig>,
    name: &str,
) -> (Option<Outcome>, bool) {
    let acceptor = tls::acceptor(server).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut s = acceptor.accept(tcp).await.ok()?;
        let identity = identity_from_peer(s.get_ref().1);
        let alpn = s.get_ref().1.alpn_protocol().map(|a| a.to_vec());
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await.ok()?;
        s.write_all(b"pong").await.ok()?;
        s.flush().await.ok()?;
        Some(Outcome { identity, alpn })
    });
    let tcp = TcpStream::connect(addr).await.unwrap();
    let name = ServerName::try_from(name.to_string()).unwrap();
    let client_ok = async {
        let mut c = TlsConnector::from(cfg).connect(name, tcp).await.ok()?;
        c.write_all(b"ping").await.ok()?;
        let mut buf = [0u8; 4];
        c.read_exact(&mut buf).await.ok()?;
        Some(())
    }
    .await
    .is_some();
    (srv.await.unwrap(), client_ok)
}

#[tokio::test]
async fn client_cert_gives_identity() {
    let d = tempfile::tempdir().unwrap();
    let p = pki::ensure(d.path(), "node1", &[]).unwrap();
    let cfg = client_config(
        &p.ca_cert_pem,
        Some((&p.admin_cert_pem, &p.admin_key_pem)),
        true,
    );
    let (out, client_ok) = handshake(&p, cfg, "localhost").await;
    let out = out.unwrap();
    assert!(client_ok);
    assert_eq!(
        out.identity,
        Some(Identity {
            user: "kubernetes-admin".into(),
            groups: vec!["system:masters".into()]
        })
    );
    assert_eq!(out.alpn.as_deref(), Some(&b"h2"[..]));
}

#[tokio::test]
async fn anonymous_client_is_allowed_without_identity() {
    let d = tempfile::tempdir().unwrap();
    let p = pki::ensure(d.path(), "node1", &[]).unwrap();
    let cfg = client_config(&p.ca_cert_pem, None, false);
    let (out, client_ok) = handshake(&p, cfg, "kubernetes.default.svc").await;
    let out = out.unwrap();
    assert!(client_ok);
    assert_eq!(out.identity, None);
    assert_eq!(out.alpn, None);
}

#[tokio::test]
async fn foreign_ca_client_cert_is_rejected() {
    let d1 = tempfile::tempdir().unwrap();
    let d2 = tempfile::tempdir().unwrap();
    let server = pki::ensure(d1.path(), "node1", &[]).unwrap();
    let other = pki::ensure(d2.path(), "node1", &[]).unwrap();
    let cfg = client_config(
        &server.ca_cert_pem,
        Some((&other.admin_cert_pem, &other.admin_key_pem)),
        false,
    );
    let (out, client_ok) = handshake(&server, cfg, "localhost").await;
    assert!(out.is_none());
    assert!(!client_ok);
}

#[tokio::test]
async fn client_not_trusting_server_ca_fails() {
    let d1 = tempfile::tempdir().unwrap();
    let d2 = tempfile::tempdir().unwrap();
    let server = pki::ensure(d1.path(), "node1", &[]).unwrap();
    let other = pki::ensure(d2.path(), "node1", &[]).unwrap();
    let cfg = client_config(&other.ca_cert_pem, None, false);
    let (out, client_ok) = handshake(&server, cfg, "localhost").await;
    assert!(out.is_none());
    assert!(!client_ok);
}

#[tokio::test]
async fn unknown_hostname_fails_until_added_as_san() {
    let d = tempfile::tempdir().unwrap();
    let p = pki::ensure(d.path(), "node1", &[]).unwrap();
    let cfg = client_config(&p.ca_cert_pem, None, false);
    let (_, ok) = handshake(&p, cfg, "api.example.org").await;
    assert!(!ok);
    let p = pki::ensure(d.path(), "node1", &["api.example.org".to_string()]).unwrap();
    let cfg = client_config(&p.ca_cert_pem, None, false);
    let (_, ok) = handshake(&p, cfg, "api.example.org").await;
    assert!(ok);
}
