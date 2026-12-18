//! The crypto provider `ironrdp_tls::rustls_client_config` uses for this crate.
//!
//! This crate depends on `ironrdp-tls` with `rustls-verifier` alone, so `ironrdp-tls` names no provider:
//! with no process-level default, rustls must pick the one its own features enable, here ring through `rustls-ring`.
//!
//! The process-level default is global and set only once: this file holds a single test so that it owns its process.

#![allow(unused_crate_dependencies)]

use std::sync::Arc;

use ironrdp_tls::CertificateValidation;
use tokio_rustls::rustls::crypto::{CryptoProvider, ring};

/// Providers cannot be compared, but each has its own random source:
/// rustls' ring and aws-lc-rs providers use distinct unit structs, `Ring` and `AwsLcRs`, whose `Debug` output differs.
fn random_source(provider: &CryptoProvider) -> String {
    format!("{:?}", provider.secure_random)
}

// oracle: mutant dropping the fallback to rustls' crate features, which fails or panics when `ironrdp-tls` names no
// provider and no process-level default is installed.
#[test]
fn client_config_takes_the_provider_rustls_features_enable() {
    assert!(CryptoProvider::get_default().is_none());

    let config = ironrdp_tls::rustls_client_config(
        CertificateValidation::DangerouslyAcceptInvalidCertificate,
        "localhost",
        None,
    )
    .expect("build the client configuration with the provider rustls' features enable");

    #[expect(deprecated, reason = "the provider `rustls-ring` enables on rustls")]
    let ring = ring::default_provider();
    assert_eq!(random_source(config.crypto_provider()), random_source(&ring));
    // oracle: reference rustls/rustls@b2228364e2f5:rustls/src/crypto/mod.rs (v/0.23.49,
    // `CryptoProvider::get_default_or_install_from_crate_features`, which `ClientConfig::builder` calls):
    // the provider rustls picks from its crate features is installed as the process-level default.
    assert!(
        Arc::ptr_eq(
            config.crypto_provider(),
            CryptoProvider::get_default().expect("rustls installs the provider it picks as the process-level default")
        ),
        "the configuration uses the installed process-level default"
    );
}
