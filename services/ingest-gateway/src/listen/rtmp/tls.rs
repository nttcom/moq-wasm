use std::{path::Path, sync::Arc};

use anyhow::{Context, Result};
use moqt::server::ReloadingCertificate;
use tokio_rustls::{TlsAcceptor, rustls::ServerConfig};

pub fn tls_acceptor(cert_path: &Path, key_path: &Path) -> Result<TlsAcceptor> {
    let certificate = ReloadingCertificate::load(cert_path, key_path)
        .with_context(|| format!("load TLS certificate {}", cert_path.display()))?;
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(certificate);
    Ok(TlsAcceptor::from(Arc::new(config)))
}
