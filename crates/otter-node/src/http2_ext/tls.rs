//! TLS configuration for HTTP/2's protocol-driver sockets.
//!
//! # Contents
//! - Server PEM identity and client trust-store construction.
//! - Required HTTP/2 ALPN negotiation on both sides.
//!
//! # Invariants
//! - The client always verifies the peer certificate and server name.
//! - A negotiated protocol other than `h2` is refused before frame parsing.

use std::sync::Arc;

use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::transport::Outcome;

pub(super) fn server(cert: &str, key: &str) -> Outcome<TlsAcceptor> {
    let certificates = certificates(cert)?;
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes())?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certificates, key)?;
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

pub(super) fn client(custom_roots: Option<&str>) -> Outcome<TlsConnector> {
    let mut roots = RootCertStore::empty();
    if let Some(pem) = custom_roots {
        for certificate in certificates(pem)? {
            roots.add(certificate)?;
        }
    } else {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

fn certificates(pem: &str) -> Outcome<Vec<CertificateDer<'static>>> {
    let certificates =
        CertificateDer::pem_slice_iter(pem.as_bytes()).collect::<Result<Vec<_>, _>>()?;
    if certificates.is_empty() {
        return Err("No PEM certificate was supplied".into());
    }
    Ok(certificates)
}

pub(super) fn check_protocol(protocol: Option<&[u8]>) -> Outcome {
    if protocol != Some(b"h2") {
        return Err("The peer did not negotiate HTTP/2 (h2 ALPN)".into());
    }
    Ok(())
}
