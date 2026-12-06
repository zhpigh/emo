//! Mandatory rustls client configuration shared by IMAP and SMTP.

use std::sync::Arc;
use std::time::Duration;

use emo_core::{EmoError, EmoResult};
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;

use super::wire::IO_TIMEOUT;
use crate::transport::Endpoint;

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Use both the operating system trust store and Mozilla's webpki roots. An
/// unavailable native store is harmless because webpki is always present.
pub(super) fn production_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for certificate in native.certs {
        if roots.add(certificate).is_err() {
            // rustls rejects malformed individual certificates. Remaining roots
            // still enforce certificate-chain and hostname validation.
        }
    }
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    roots
}

pub(super) fn client_config(roots: RootCertStore) -> Arc<ClientConfig> {
    let config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("rustls safe default protocol versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    Arc::new(config)
}

pub(super) async fn connect(
    endpoint: &Endpoint,
    config: Arc<ClientConfig>,
) -> EmoResult<TlsStream<TcpStream>> {
    endpoint.validate()?;
    connect_endpoint(endpoint, config).await
}

/// Loopback tests use OS-assigned high ports so they work without root and
/// cannot collide with a developer's mail daemon. Production policy is not
/// relaxed outside `cfg(test)`.
#[cfg(test)]
pub(super) async fn connect_for_test(
    endpoint: &Endpoint,
    config: Arc<ClientConfig>,
) -> EmoResult<TlsStream<TcpStream>> {
    if !endpoint.implicit_tls || endpoint.port == 0 {
        return Err(EmoError::InvalidInput(
            "mail test endpoint is invalid".into(),
        ));
    }
    connect_endpoint(endpoint, config).await
}

async fn connect_endpoint(
    endpoint: &Endpoint,
    config: Arc<ClientConfig>,
) -> EmoResult<TlsStream<TcpStream>> {
    if endpoint.host.len() > 253 || endpoint.host.contains(['\0', '\r', '\n', ' ', '/', '@']) {
        return Err(EmoError::InvalidInput(
            "mail endpoint host is invalid".into(),
        ));
    }
    let name = ServerName::try_from(endpoint.host.clone())
        .map_err(|_| EmoError::InvalidInput("mail endpoint host is invalid".into()))?;
    let connect = async {
        let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
            .await
            .map_err(|_| EmoError::Channel("email TLS connection failed".into()))?;
        tcp.set_nodelay(true)
            .map_err(|_| EmoError::Channel("email TLS connection failed".into()))?;
        TlsConnector::from(config)
            .connect(name, tcp)
            .await
            .map_err(|_| EmoError::Channel("email TLS handshake failed".into()))
    };
    tokio::time::timeout(CONNECT_TIMEOUT, connect)
        .await
        .map_err(|_| EmoError::Channel("email TLS connection timed out".into()))?
}

pub(super) fn map_io_timeout<T>(result: Result<T, tokio::time::error::Elapsed>) -> EmoResult<T> {
    result.map_err(|_| EmoError::Channel("email protocol operation timed out".into()))
}

pub(super) async fn command_timeout<T>(
    future: impl std::future::Future<Output = EmoResult<T>>,
) -> EmoResult<T> {
    map_io_timeout(tokio::time::timeout(IO_TIMEOUT, future).await)?
}
