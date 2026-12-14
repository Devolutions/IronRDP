//! The crypto provider `rustls_client_config` uses when this crate's features name one.
//!
//! The provider is passed to rustls explicitly and must not become the process-level default.
//! The process-level default is global and set only once: this file holds a single test so that it owns its process.

#![allow(unused_crate_dependencies)]
#![cfg(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring"))]

use std::sync::Arc;

use ironrdp_tls::CertificateValidation;
use tokio_rustls::rustls::crypto::CryptoProvider;

/// Providers cannot be compared, but each has its own random source:
/// rustls' ring and aws-lc-rs providers use distinct unit structs, `Ring` and `AwsLcRs`, whose `Debug` output differs.
fn random_source(provider: &CryptoProvider) -> String {
    format!("{:?}", provider.secure_random)
}

fn client_config() -> tokio_rustls::rustls::ClientConfig {
    ironrdp_tls::rustls_client_config(
        CertificateValidation::DangerouslyAcceptInvalidCertificate,
        "localhost",
        None,
    )
    .expect("build the client configuration")
}

// oracle: mutants installing the feature-named provider as the process-level default, or leaving the choice to
// rustls' own crate features, or preferring the features over an installed process-level default.
#[test]
fn client_config_takes_the_provider_the_features_name_without_installing_it() {
    assert!(CryptoProvider::get_default().is_none());

    #[cfg(feature = "rustls-aws-lc-rs")]
    let expected = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
    #[cfg(all(feature = "rustls-ring", not(feature = "rustls-aws-lc-rs")))]
    #[expect(deprecated, reason = "the provider `rustls-ring` names")]
    let expected = tokio_rustls::rustls::crypto::ring::default_provider();

    let config = client_config();
    assert_eq!(random_source(config.crypto_provider()), random_source(&expected));
    assert!(
        CryptoProvider::get_default().is_none(),
        "the feature-named provider must not become the process-level default"
    );

    // An installed default wins over the features.
    expected.install_default().expect("install the process-level default");
    let config = client_config();
    assert!(Arc::ptr_eq(
        config.crypto_provider(),
        CryptoProvider::get_default().expect("installed above")
    ));
}
