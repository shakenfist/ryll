//! A TLS connection with no process-wide rustls crypto provider
//! installed must fail with an error naming the remedy, on every
//! verifier path, never panic.
//!
//! Its own test binary, so that it runs in a process where nothing has
//! installed a provider: the unit tests in `src/client.rs` install one,
//! and an install is process-global and permanent. Nothing here may
//! install one either.

use shakenfist_spice_protocol::{ConnectionConfig, SpiceClient};

const REMEDY: &str = "no rustls CryptoProvider installed";

fn tls_config() -> ConnectionConfig {
    ConnectionConfig {
        host: "spice.example.com".into(),
        port: 5900,
        tls_port: Some(5901),
        ..Default::default()
    }
}

fn expect_remedy(config: ConnectionConfig) {
    let Err(e) = SpiceClient::new(config) else {
        panic!("SpiceClient::new succeeded with no rustls CryptoProvider installed");
    };
    let message = format!("{e:#}");
    assert!(message.contains(REMEDY), "unexpected error: {message}");
}

/// Public roots, no pin: the stock webpki verifier path.
#[test]
fn public_roots_without_provider_is_an_error() {
    expect_remedy(tls_config());
}

/// A pinned subject: the `SpiceCaVerifier` path.
#[test]
fn pinned_subject_without_provider_is_an_error() {
    expect_remedy(ConnectionConfig {
        host_subject: Some("C=US,O=Acme,CN=hv1".into()),
        ..tls_config()
    });
}
