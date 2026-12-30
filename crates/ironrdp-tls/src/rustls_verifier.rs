use std::io;
use std::sync::Arc;

use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::{CertificateValidation, CertificateValidationCallback};

/// Builds the rustls client configuration used by an RDP transport.
///
/// A callback augments strict platform-root and server-name validation.
/// Combining a callback with the dangerous policy is rejected because the callback would never observe a validation failure.
///
/// The crypto provider is the process-level default if one is installed, otherwise the one this crate's features name:
/// aws-lc-rs with `rustls-aws-lc-rs` (including when both provider features are on), ring with `rustls-ring` alone.
/// That provider is passed to rustls explicitly and is not installed as the process-level default.
/// Without either feature, rustls selects the provider from its own enabled provider features
/// and installs it as the process-level default.
///
/// # Panics
///
/// Panics if no process-level crypto provider is installed, neither the `rustls-aws-lc-rs` nor the `rustls-ring`
/// feature of this crate is enabled, and rustls cannot unambiguously select a provider from its enabled features.
pub fn rustls_client_config(
    certificate_validation: CertificateValidation,
    endpoint: &str,
    callback: Option<CertificateValidationCallback>,
) -> io::Result<rustls::ClientConfig> {
    let provider = crypto_provider();
    let verifier = server_cert_verifier(&provider, certificate_validation, endpoint, callback)?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.key_log = Arc::new(rustls::KeyLogFile::new());
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}

/// Returns the process-level default provider if one is installed,
/// otherwise the provider named by this crate's features.
fn crypto_provider() -> Arc<CryptoProvider> {
    if let Some(provider) = CryptoProvider::get_default() {
        return Arc::clone(provider);
    }

    feature_crypto_provider()
}

/// Passed to rustls explicitly, so providers compiled in by other dependencies do not affect it.
#[cfg(feature = "rustls-aws-lc-rs")]
fn feature_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Passed to rustls explicitly, so providers compiled in by other dependencies do not affect it.
#[cfg(all(feature = "rustls-ring", not(feature = "rustls-aws-lc-rs")))]
#[expect(
    deprecated,
    reason = "rustls deprecates its ring provider, which `rustls-ring` selects on purpose"
)]
fn feature_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Without a provider feature (`rustls-no-provider`, or `rustls-verifier` alone),
/// rustls picks the provider from its own crate features and installs it as the process default,
/// as `ClientConfig::builder()` always did for this crate.
/// rustls offers no other public API for that choice:
/// `CryptoProvider::get_default_or_install_from_crate_features` is crate-private.
/// If a rustls release removes `ClientConfig::builder` without a public replacement,
/// this branch must instead fail with an error asking for a provider feature or a process-level default,
/// and `ironrdp-rdpeudp-tokio` must forward its provider features to this crate.
#[cfg(not(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring")))]
#[expect(
    deprecated,
    reason = "`ClientConfig::builder` is the only public API that selects a provider from rustls' crate features"
)]
fn feature_crypto_provider() -> Arc<CryptoProvider> {
    Arc::clone(rustls::ClientConfig::builder().crypto_provider())
}

fn server_cert_verifier(
    provider: &Arc<CryptoProvider>,
    certificate_validation: CertificateValidation,
    endpoint: &str,
    callback: Option<CertificateValidationCallback>,
) -> io::Result<Arc<dyn ServerCertVerifier>> {
    if callback.is_some() && certificate_validation != CertificateValidation::Strict {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a certificate-validation callback requires strict validation",
        ));
    }

    let verifier: Arc<dyn ServerCertVerifier> = match certificate_validation {
        CertificateValidation::Strict => rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(platform_root_certificates()?),
            Arc::clone(provider),
        )
        .build()
        .map_err(io::Error::other)?,
        CertificateValidation::DangerouslyAcceptInvalidCertificate => Arc::new(NoCertificateVerification),
    };

    Ok(match callback {
        Some(callback) => Arc::new(CallbackVerifier {
            verifier,
            endpoint: endpoint.to_owned(),
            callback,
        }),
        None => verifier,
    })
}

fn platform_root_certificates() -> io::Result<rustls::RootCertStore> {
    let native_certificates = load_platform_certificates();
    let mut roots = rustls::RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(native_certificates.certs);
    if added == 0 {
        return Err(io::Error::other(
            "the platform certificate store contains no usable roots",
        ));
    }

    Ok(roots)
}

#[cfg(not(target_os = "android"))]
fn load_platform_certificates() -> rustls_native_certs::CertificateResult {
    rustls_native_certs::load_native_certs()
}

/// `rustls-native-certs` looks for the certificates of Termux on Android, but not for those of the system.
///
/// The system's directories hold the authorities Android ships with.
/// They do not reflect authorities the user added or turned off in the settings, or the app's network security
/// configuration.
// UNTESTED: strict validation finds roots on Android, which needs a device or an emulator.
// When changing the directories, check on Android that `rustls_client_config` with strict validation succeeds.
#[cfg(target_os = "android")]
fn load_platform_certificates() -> rustls_native_certs::CertificateResult {
    // Since Android 14, the authorities come from an updatable module, and the older directory may lag behind.
    const SYSTEM_DIRECTORIES: [&str; 2] = ["/apex/com.android.conscrypt/cacerts", "/system/etc/security/cacerts"];

    let mut certificates = rustls_native_certs::load_native_certs();
    for directory in SYSTEM_DIRECTORIES {
        if !certificates.certs.is_empty() {
            break;
        }
        certificates = rustls_native_certs::load_certs_from_paths(None, Some(std::path::Path::new(directory)));
    }
    certificates
}

struct CallbackVerifier {
    verifier: Arc<dyn ServerCertVerifier>,
    endpoint: String,
    callback: CertificateValidationCallback,
}

impl core::fmt::Debug for CallbackVerifier {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("CallbackVerifier")
    }
}

impl ServerCertVerifier for CallbackVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self
            .verifier
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Ok(verified) => Ok(verified),
            Err(error) if (self.callback)(end_entity.as_ref(), &self.endpoint, &error.to_string()) => {
                Ok(ServerCertVerified::assertion())
            }
            Err(error) => Err(error),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verifier.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verifier.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.verifier.supported_verify_schemes()
    }
}

#[derive(Debug)]
struct NoCertificateVerification;

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA1,
            rustls::SignatureScheme::ECDSA_SHA1_Legacy,
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::ED448,
        ]
    }
}
