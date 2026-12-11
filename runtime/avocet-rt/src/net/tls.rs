use std::io;
use std::sync::Arc;

use tokio::net::TcpStream;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::protocol_error;

pub(super) async fn client(ca_file: &str, alpn: &[&[u8]]) -> io::Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if !ca_file.is_empty() {
        for cert in certificates(ca_file).await? {
            roots.add(cert).map_err(protocol_error)?;
        }
    }
    let mut config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(Arc::new(config))
}

pub(super) async fn connect(
    config: Arc<ClientConfig>,
    socket: TcpStream,
    name: String,
) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let name = ServerName::try_from(name).map_err(protocol_error)?;
    TlsConnector::from(config).connect(name, socket).await
}

async fn certificates(path: &str) -> io::Result<Vec<CertificateDer<'static>>> {
    let pem = read_pem(path).await?;
    let certificates = CertificateDer::pem_slice_iter(&pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(protocol_error)?;
    if certificates.is_empty() {
        return Err(protocol_error("no PEM certificates found"));
    }
    Ok(certificates)
}

pub(super) async fn server(cert: &str, key: &str, alpn: &[&[u8]]) -> io::Result<TlsAcceptor> {
    let certificates = certificates(cert).await?;
    let key = PrivateKeyDer::from_pem_slice(&read_pem(key).await?).map_err(protocol_error)?;
    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .map_err(protocol_error)?;
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(TlsAcceptor::from(Arc::new(config)))
}

async fn read_pem(path: &str) -> io::Result<Vec<u8>> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || std::fs::read(path))
        .await
        .map_err(io::Error::other)?
}
