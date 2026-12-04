//! The crypto provider `TlsIdentityCtx::make_acceptor` uses under each provider feature.
//!
//! The `tokio-rustls` dev-dependency always compiles `aws-lc-rs` into rustls, so with `rustls-ring` and no
//! process-level default, rustls has two providers and `ServerConfig::builder()` would panic.
//!
//! The process-level default is global and set only once: this file holds a single test so that it owns its process.

#![allow(unused_crate_dependencies)]

use std::path::Path;
use std::sync::Arc;

use ironrdp_server::TlsIdentityCtx;
use tokio_rustls::rustls::crypto::{CryptoProvider, aws_lc_rs};

/// Providers cannot be compared, but each has its own random source.
fn random_source(provider: &CryptoProvider) -> String {
    format!("{:?}", provider.secure_random)
}

// oracle: mutant building the configuration with `ServerConfig::builder()`, which panics when rustls
// has two providers compiled in and no process-level default.
#[test]
fn make_acceptor_picks_its_provider_without_relying_on_rustls() {
    let certs = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/certs");
    let identity = TlsIdentityCtx::init_from_paths(&certs.join("server-cert.pem"), &certs.join("server-key.pem"))
        .expect("load TLS identity");

    assert!(CryptoProvider::get_default().is_none());

    #[cfg(feature = "rustls-aws-lc-rs")]
    let expected = Some(aws_lc_rs::default_provider());
    #[cfg(all(feature = "rustls-ring", not(feature = "rustls-aws-lc-rs")))]
    let expected = Some(tokio_rustls::rustls::crypto::ring::default_provider());
    #[cfg(not(any(feature = "rustls-aws-lc-rs", feature = "rustls-ring")))]
    let expected: Option<CryptoProvider> = None;

    let without_default = identity.make_acceptor();
    match expected {
        Some(expected) => {
            let acceptor = without_default.expect("build acceptor with the provider the features name");
            assert_eq!(
                random_source(acceptor.config().crypto_provider()),
                random_source(&expected)
            );
        }
        None => assert!(without_default.is_err(), "no provider to use"),
    }

    assert!(
        CryptoProvider::get_default().is_none(),
        "make_acceptor must not install a process-level default"
    );

    // An installed default wins over the features.
    aws_lc_rs::default_provider()
        .install_default()
        .expect("install the process-level default");
    let acceptor = identity
        .make_acceptor()
        .expect("build acceptor with the process-level default");
    assert!(Arc::ptr_eq(
        acceptor.config().crypto_provider(),
        CryptoProvider::get_default().expect("installed above")
    ));
}
