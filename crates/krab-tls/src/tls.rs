use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring::default_provider;
use rustls::server::{ServerSessionMemoryCache, WebPkiClientVerifier};
use rustls::version::{TLS12, TLS13};
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, ServerConfig, ServerConnection,
    SignatureScheme,
};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::{Error, Identity, Pki, der};

pub(crate) fn certs(pem: &str) -> Result<Vec<CertificateDer<'static>>, Error> {
    CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| Error::Cert(e.to_string()))
}

pub(crate) fn key(pem: &str) -> Result<PrivateKeyDer<'static>, Error> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).map_err(|e| Error::Cert(e.to_string()))
}

#[derive(Debug)]
struct AnyServer;

impl ServerCertVerifier for AnyServer {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub async fn connect_probe(tcp: TcpStream) -> std::io::Result<TlsStream<TcpStream>> {
    let ip = tcp.peer_addr()?.ip();
    let cfg = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(&[&TLS13, &TLS12])
        .map_err(std::io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServer))
        .with_no_client_auth();
    TlsConnector::from(Arc::new(cfg))
        .connect(ServerName::IpAddress(ip.into()), tcp)
        .await
}

pub fn server_config(pki: &Pki) -> Result<Arc<ServerConfig>, Error> {
    server_config_with_client_ca(pki, &pki.ca_cert_pem)
}

pub fn server_config_with_client_ca(
    pki: &Pki,
    client_ca_pem: &str,
) -> Result<Arc<ServerConfig>, Error> {
    server_config_for(
        &pki.server_cert_pem,
        &pki.server_key_pem,
        client_ca_pem,
        vec![b"h2".to_vec(), b"http/1.1".to_vec()],
    )
}

pub fn acceptor_for(
    cert_pem: &str,
    key_pem: &str,
    client_ca_pem: &str,
) -> Result<TlsAcceptor, Error> {
    Ok(TlsAcceptor::from(server_config_for(
        cert_pem,
        key_pem,
        client_ca_pem,
        vec![b"http/1.1".to_vec()],
    )?))
}

fn server_config_for(
    cert_pem: &str,
    key_pem: &str,
    client_ca_pem: &str,
    alpn: Vec<Vec<u8>>,
) -> Result<Arc<ServerConfig>, Error> {
    let provider = Arc::new(default_provider());
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&TLS13, &TLS12])?;
    let chain = certs(cert_pem)?;
    let mut cfg = if client_ca_pem.trim().is_empty() {
        builder
            .with_no_client_auth()
            .with_single_cert(chain, key(key_pem)?)?
    } else {
        let mut roots = RootCertStore::empty();
        for c in certs(client_ca_pem)? {
            roots.add(c)?;
        }
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
                .allow_unauthenticated()
                .build()
                .map_err(|e| Error::Cert(e.to_string()))?;
        builder
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain, key(key_pem)?)?
    };
    cfg.alpn_protocols = alpn;
    cfg.session_storage = ServerSessionMemoryCache::new(32);
    Ok(Arc::new(cfg))
}

pub fn acceptor(pki: &Pki) -> Result<TlsAcceptor, Error> {
    Ok(TlsAcceptor::from(server_config(pki)?))
}

pub fn identity_from_peer(conn: &ServerConnection) -> Option<Identity> {
    let leaf = conn.peer_certificates()?.first()?;
    let (user, groups) = der::subject_cn_o(leaf.as_ref())?;
    Some(Identity { user, groups })
}
