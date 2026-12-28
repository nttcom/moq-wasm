use anyhow::Context;
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::Arc,
};

use quinn::rustls::{
    self,
    pki_types::{CertificateDer, pem::PemObject},
};

use crate::modules::{
    moqt::domains::endpoint::CertificateVerification,
    transport::{
        MAX_CONCURRENT_UNI_STREAMS, crypto_provider::default_crypto_provider,
        dual_stack_bind::bind_dual_stack, quic::skip_certd_validation::SkipVerification,
    },
};

pub(crate) fn client_crypto(
    verification: &CertificateVerification,
) -> anyhow::Result<rustls::ClientConfig> {
    let builder = rustls::ClientConfig::builder_with_provider(default_crypto_provider())
        .with_safe_default_protocol_versions()
        .context("failed to configure the TLS client protocol versions")?;
    let roots = match verification {
        CertificateVerification::NativeRoots => {
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_native_certs::load_native_certs().certs {
                roots.add(cert)?;
            }
            roots
        }
        CertificateVerification::TrustedCertificates(path) => trusted_certificates(path)?,
        CertificateVerification::Disabled => {
            return Ok(builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(SkipVerification))
                .with_no_client_auth());
        }
    };
    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

fn trusted_certificates(path: &Path) -> anyhow::Result<rustls::RootCertStore> {
    let certs = CertificateDer::pem_file_iter(path)
        .with_context(|| format!("failed to open the certificate file {}", path.display()))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse the certificate file {}", path.display()))?;
    anyhow::ensure!(
        !certs.is_empty(),
        "the certificate file {} holds no certificate",
        path.display()
    );
    let mut roots = rustls::RootCertStore::empty();
    for cert in certs {
        roots.add(cert)?;
    }
    Ok(roots)
}

pub(crate) fn quic_client_config(
    mut crypto: rustls::ClientConfig,
    alpn_protocols: Vec<Vec<u8>>,
    max_concurrent_bidi_streams: u32,
) -> anyhow::Result<quinn::ClientConfig> {
    crypto.alpn_protocols = alpn_protocols;
    crypto.key_log = Arc::new(rustls::KeyLogFile::new());
    let mut config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(crypto)?,
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_uni_streams(MAX_CONCURRENT_UNI_STREAMS.into());
    transport.max_concurrent_bidi_streams(max_concurrent_bidi_streams.into());
    config.transport_config(Arc::new(transport));
    Ok(config)
}

pub(crate) fn client_endpoint() -> anyhow::Result<quinn::Endpoint> {
    bind_client_endpoint(
        |address| quinn::Endpoint::client(address).map_err(anyhow::Error::from),
        || {
            quinn::Endpoint::client(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
                .map_err(anyhow::Error::from)
        },
    )
}

fn bind_client_endpoint(
    bind_ipv6: impl FnMut(SocketAddr) -> anyhow::Result<quinn::Endpoint>,
    bind_ipv4: impl FnOnce() -> anyhow::Result<quinn::Endpoint>,
) -> anyhow::Result<quinn::Endpoint> {
    match bind_dual_stack(0, bind_ipv6) {
        Ok(endpoint) => Ok(endpoint),
        Err(error) if is_ipv6_unavailable(&error) => {
            tracing::debug!(%error, "host has no IPv6; binding the client endpoint to IPv4");
            bind_ipv4()
        }
        Err(error) => Err(error),
    }
}

fn is_ipv6_unavailable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            .is_some_and(|code| ADDRESS_FAMILY_NOT_SUPPORTED == Some(code))
    })
}

/// `EAFNOSUPPORT`, which `io::ErrorKind` maps to `Uncategorized`.
#[cfg(any(target_os = "linux", target_os = "android"))]
const ADDRESS_FAMILY_NOT_SUPPORTED: Option<i32> = Some(97);
#[cfg(any(target_os = "macos", target_os = "ios"))]
const ADDRESS_FAMILY_NOT_SUPPORTED: Option<i32> = Some(47);
#[cfg(windows)]
const ADDRESS_FAMILY_NOT_SUPPORTED: Option<i32> = Some(10047);
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    windows
)))]
const ADDRESS_FAMILY_NOT_SUPPORTED: Option<i32> = None;

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use super::{ADDRESS_FAMILY_NOT_SUPPORTED, bind_client_endpoint};

    #[test]
    fn a_host_without_ipv6_falls_back_to_the_ipv4_bind() {
        let Some(code) = ADDRESS_FAMILY_NOT_SUPPORTED else {
            return;
        };
        // Arrange
        let mut ipv4_attempted = false;

        // Act
        let result = bind_client_endpoint(
            |_| Err(Error::from_raw_os_error(code).into()),
            || {
                ipv4_attempted = true;
                anyhow::bail!("IPv4 bind reached")
            },
        );

        // Assert
        assert!(result.is_err());
        assert!(ipv4_attempted);
    }

    #[test]
    fn another_ipv6_bind_error_does_not_fall_back_to_ipv4() {
        // Arrange
        let mut ipv4_attempted = false;

        // Act
        let result = bind_client_endpoint(
            |_| Err(Error::from(ErrorKind::PermissionDenied).into()),
            || {
                ipv4_attempted = true;
                anyhow::bail!("IPv4 bind reached")
            },
        );

        // Assert
        assert!(result.is_err());
        assert!(!ipv4_attempted);
    }
}
