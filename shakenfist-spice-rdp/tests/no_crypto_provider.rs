//! Building the RDP TLS acceptor with no process-wide rustls crypto
//! provider installed must fail with an error naming the remedy.
//!
//! Its own test binary, so that it runs in a process where nothing has
//! installed a provider: other tests install one, and an install is
//! process-global and permanent. Nothing here may install one either.

use shakenfist_spice_rdp::TlsIdentity;

#[test]
fn acceptor_without_provider_is_an_error() {
    let identity =
        TlsIdentity::self_signed(&["localhost".to_string()]).expect("self-signed identity");
    let Err(e) = identity.acceptor() else {
        panic!("TlsIdentity::acceptor succeeded with no rustls crypto provider installed");
    };
    let message = format!("{e:#}");
    assert!(
        message.contains("no rustls crypto provider is installed"),
        "unexpected error: {message}"
    );
}
