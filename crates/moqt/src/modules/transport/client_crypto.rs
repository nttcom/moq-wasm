use anyhow::Context;
use std::{path::Path, sync::Arc};

use quinn::rustls::{
    self,
    pki_types::{CertificateDer, pem::PemObject},
};

use crate::modules::{
    moqt::domains::endpoint::CertificateVerification,
    transport::{
        MAX_CONCURRENT_UNI_STREAMS, crypto_provider::default_crypto_provider,
        quic::skip_certd_validation::SkipVerification,
    },
};

pub(crate) fn client_crypto(
    verification: &CertificateVerification,
) -> anyhow::Result<rustls::ClientConfig> {
    let builder = rustls::ClientConfig::builder_with_provider(default_crypto_provider())
        .with_safe_default_protocol_versions()
        .context("failed to configure the TLS client protocol versions")?;
    match verification {
        CertificateVerification::NativeRoots => native_roots(builder),
        CertificateVerification::TrustedCertificates(path) => {
            let roots = trusted_certificates(path)?;
            Ok(builder.with_root_certificates(roots).with_no_client_auth())
        }
        CertificateVerification::Disabled => Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SkipVerification))
            .with_no_client_auth()),
    }
}

#[cfg(any(target_os = "ios", target_os = "android"))]
fn native_roots(
    builder: rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>,
) -> anyhow::Result<rustls::ClientConfig> {
    use rustls_platform_verifier::BuilderVerifierExt;
    Ok(builder
        .with_platform_verifier()
        .context("failed to configure the platform certificate verifier")?
        .with_no_client_auth())
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn native_roots(
    builder: rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier>,
) -> anyhow::Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        roots.add(cert)?;
    }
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
