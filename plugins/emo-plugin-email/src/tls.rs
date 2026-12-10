//! Mandatory rustls TLS client configuration shared by IMAP and SMTP.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::discovery::MailEndpoint;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const IO_TIMEOUT: Duration = Duration::from_secs(20);

pub fn build_client_config(test_ca_pem: Option<&str>) -> Result<Arc<ClientConfig>, String> {
    let mut roots = RootCertStore::empty();
    if let Some(pem) = test_ca_pem {
        let mut cursor = Cursor::new(pem.as_bytes());
        for cert_res in rustls_pemfile::certs(&mut cursor) {
            let cert = cert_res.map_err(|_| "invalid test_ca_pem certificate".to_owned())?;
            roots
                .add(cert)
                .map_err(|_| "cannot add test_ca_pem certificate to trust store".to_owned())?;
        }
        if roots.is_empty() {
            return Err("test_ca_pem contained no certificates".to_owned());
        }
    } else {
        let native = rustls_native_certs::load_native_certs();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }

    let config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| "failed to configure TLS protocol versions".to_owned())?
    .with_root_certificates(roots)
    .with_no_client_auth();

    Ok(Arc::new(config))
}

pub async fn connect_tcp(endpoint: &MailEndpoint) -> Result<TcpStream, String> {
    endpoint.validate()?;
    let tcp = tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((endpoint.host.as_str(), endpoint.port)),
    )
    .await
    .map_err(|_| "email TCP connection timed out".to_owned())?
    .map_err(|_| "email TCP connection failed".to_owned())?;
    let _ = tcp.set_nodelay(true);
    Ok(tcp)
}

pub async fn upgrade_tls(
    tcp: TcpStream,
    host: &str,
    config: Arc<ClientConfig>,
) -> Result<TlsStream<TcpStream>, String> {
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|_| "email TLS server name is invalid".to_owned())?;
    tokio::time::timeout(
        CONNECT_TIMEOUT,
        TlsConnector::from(config).connect(server_name, tcp),
    )
    .await
    .map_err(|_| "email TLS handshake timed out".to_owned())?
    .map_err(|_| "email TLS handshake failed".to_owned())
}

pub async fn connect_implicit_tls(
    endpoint: &MailEndpoint,
    config: Arc<ClientConfig>,
) -> Result<TlsStream<TcpStream>, String> {
    let tcp = connect_tcp(endpoint).await?;
    upgrade_tls(tcp, &endpoint.host, config).await
}
