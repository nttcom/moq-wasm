use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::Context;
use quinn::rustls::{
    crypto::aws_lc_rs::default_provider,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};

use crate::modules::executor::{self, AbortOnDrop};

const CHECK_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(60)
};

/// A TLS server's certificate, read again from its files once a minute. Later
/// handshakes get the new certificate; open connections keep running.
///
/// Files that cannot be read, do not parse, or do not belong together leave the
/// current certificate in place.
pub struct ReloadingCertificate {
    current: Arc<RwLock<Arc<CertifiedKey>>>,
    _reload_task: AbortOnDrop,
}

impl ReloadingCertificate {
    /// Fails when the PEM files are not a certificate chain and its private key.
    /// Panics outside of a tokio runtime.
    pub fn load(cert_path: &Path, key_path: &Path) -> anyhow::Result<Arc<Self>> {
        let files = PemFiles {
            cert_path: cert_path.to_path_buf(),
            key_path: key_path.to_path_buf(),
        };
        let pem = Pem {
            cert: std::fs::read(&files.cert_path).with_context(|| unreadable(&files.cert_path))?,
            key: std::fs::read(&files.key_path).with_context(|| unreadable(&files.key_path))?,
        };
        let current = Arc::new(RwLock::new(Arc::new(pem.certified_key()?)));
        let reload_task = executor::spawn(
            "TLS Certificate Reload",
            follow_files(files, pem, current.clone()),
        )
        .abort_on_drop();
        Ok(Arc::new(Self {
            current,
            _reload_task: reload_task,
        }))
    }
}

impl ResolvesServerCert for ReloadingCertificate {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.read().unwrap().clone())
    }
}

impl fmt::Debug for ReloadingCertificate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReloadingCertificate")
            .finish_non_exhaustive()
    }
}

struct PemFiles {
    cert_path: PathBuf,
    key_path: PathBuf,
}

impl PemFiles {
    async fn read(&self) -> anyhow::Result<Pem> {
        Ok(Pem {
            cert: tokio::fs::read(&self.cert_path)
                .await
                .with_context(|| unreadable(&self.cert_path))?,
            key: tokio::fs::read(&self.key_path)
                .await
                .with_context(|| unreadable(&self.key_path))?,
        })
    }
}

fn unreadable(path: &Path) -> String {
    format!("failed to read {}", path.display())
}

#[derive(PartialEq)]
struct Pem {
    cert: Vec<u8>,
    key: Vec<u8>,
}

impl Pem {
    fn certified_key(&self) -> anyhow::Result<CertifiedKey> {
        let chain = CertificateDer::pem_slice_iter(&self.cert)
            .collect::<Result<Vec<_>, _>>()
            .context("failed to parse the certificate file")?;
        let key = PrivateKeyDer::from_pem_slice(&self.key)
            .context("failed to parse the private key file")?;
        CertifiedKey::from_der(chain, key, &default_provider())
            .context("the certificate and the private key do not make a pair")
    }
}

async fn follow_files(
    files: PemFiles,
    mut last_read: Pem,
    current: Arc<RwLock<Arc<CertifiedKey>>>,
) {
    let file_path = files.cert_path.display().to_string();
    loop {
        executor::sleep(CHECK_INTERVAL).await;
        let reloaded = match files.read().await {
            Ok(pem) if pem == last_read => continue,
            Ok(pem) => {
                last_read = pem;
                last_read.certified_key()
            }
            Err(error) => Err(error),
        };
        match reloaded {
            Ok(certified_key) => {
                *current.write().unwrap() = Arc::new(certified_key);
                tracing::info!(file_path, "TLS certificate reloaded");
            }
            Err(error) => tracing::warn!(
                file_path,
                error = format!("{error:#}"),
                "TLS certificate not reloaded; the previous one stays in use"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use super::{CHECK_INTERVAL, ReloadingCertificate};
    use crate::{
        modules::test_support::{self_signed_server_config, within},
        server::ServerConfig,
    };

    fn load(config: &ServerConfig) -> anyhow::Result<Arc<ReloadingCertificate>> {
        ReloadingCertificate::load(Path::new(&config.cert_path), Path::new(&config.key_path))
    }

    fn presented(certificate: &ReloadingCertificate) -> Vec<u8> {
        certificate.current.read().unwrap().cert[0].to_vec()
    }

    #[tokio::test]
    async fn a_certificate_without_its_own_key_is_refused_at_startup() {
        // Arrange
        let mut config = self_signed_server_config("certificate-startup-mismatch");
        config.key_path = self_signed_server_config("certificate-startup-other").key_path;

        // Act
        let result = load(&config);

        // Assert
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_at_startup_is_named_in_the_error() {
        // Arrange
        let mut config = self_signed_server_config("certificate-startup-unreadable");
        config.cert_path = format!("{}.missing", config.cert_path);

        // Act
        let error = load(&config).unwrap_err();

        // Assert
        assert_eq!(
            error.to_string(),
            format!("failed to read {}", config.cert_path)
        );
    }

    #[tokio::test]
    async fn unchanged_files_are_not_reloaded() {
        // Arrange
        let config = self_signed_server_config("certificate-unchanged");
        let certificate = load(&config).unwrap();
        let loaded = certificate.current.read().unwrap().clone();

        // Act: watch for a replacement over several checks
        let replaced = tokio::time::timeout(CHECK_INTERVAL * 10, async {
            while Arc::ptr_eq(&loaded, &certificate.current.read().unwrap()) {
                tokio::time::sleep(CHECK_INTERVAL / 2).await;
            }
        })
        .await;

        // Assert
        assert!(replaced.is_err());
    }

    #[tokio::test]
    async fn files_that_are_no_pair_keep_the_old_certificate_until_they_are_one() {
        // Arrange
        let config = self_signed_server_config("certificate-current");
        let next = self_signed_server_config("certificate-next");
        let certificate = load(&config).unwrap();
        let expected = presented(&load(&next).unwrap());
        let original = presented(&certificate);

        // Act
        std::fs::copy(&next.cert_path, &config.cert_path).unwrap();
        tokio::time::sleep(CHECK_INTERVAL * 4).await;
        let with_the_old_key = presented(&certificate);
        std::fs::write(&config.cert_path, "-----BEGIN CERTIFICATE-----\nMIIB").unwrap();
        tokio::time::sleep(CHECK_INTERVAL * 4).await;
        let with_a_broken_file = presented(&certificate);
        std::fs::remove_file(&config.key_path).unwrap();
        tokio::time::sleep(CHECK_INTERVAL * 4).await;
        let without_a_key = presented(&certificate);
        std::fs::copy(&next.cert_path, &config.cert_path).unwrap();
        std::fs::copy(&next.key_path, &config.key_path).unwrap();

        // Assert
        assert_eq!(with_the_old_key, original);
        assert_eq!(with_a_broken_file, original);
        assert_eq!(without_a_key, original);
        within(async {
            while presented(&certificate) != expected {
                tokio::time::sleep(CHECK_INTERVAL).await;
            }
        })
        .await;
    }
}
