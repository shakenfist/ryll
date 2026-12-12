//! Pure-Rust SPICE protocol primitives extracted from the
//! [ryll](https://github.com/shakenfist/ryll) SPICE client.
//!
//! This crate provides the wire-format types and helpers
//! needed to implement a SPICE client, server, or proxy in
//! Rust:
//!
//! - [`constants`] — protocol magic, version, capability
//!   flags, and message-type opcode constants for every
//!   channel direction.
//! - [`messages`] — wire-format struct definitions with
//!   `read` and `write` methods, including the input message
//!   types (`KeyEvent`, `MousePosition`, etc.).
//! - [`link`] — SPICE link handshake for both roles.
//!   Client: `SpiceLinkMess`, `SpiceLinkReply`, `perform_link`,
//!   `perform_link_with_caps` (caller-chosen capabilities),
//!   `perform_auth`, `encrypt_password`. Server/proxy:
//!   `read_link_mess`, `send_link_reply`/`send_need_secured`,
//!   `read_auth_ticket`, `send_auth_result`, plus
//!   `generate_ticket_keypair` and `decrypt_password` — the
//!   composable drivers for building a SPICE proxy or server.
//!   Also `SpiceStream` (a Plain/TLS wrapper), and `LinkRefusal`,
//!   the typed error a refused link returns (built by
//!   `LinkRefusal::from_reply_error`), which a caller downcasts to
//!   tell `NeedSecured` from the other refusals.
//! - [`logging`] — protocol-traffic logging helpers and
//!   message-name lookup tables for every channel direction.
//! - [`reader`] — generic, SPICE-agnostic infrastructure for
//!   safely parsing untrusted wire input (`BoundedReader`,
//!   `LinkError`). Panic-free bounds- and overflow-checked
//!   reads for use by handshake and message parsers.
//! - [`host_subject`] — expected-certificate-subject parsing
//!   and matching (`parse_host_subject`, `ExpectedSubject`),
//!   replicating spice-common's `ssl_verify.c` semantics for
//!   `host-subject` pinning. A refused pin reaches the caller as
//!   `PinnedSubjectRejected` inside rustls'
//!   `CertificateError::Other`.
//! - [`text`] — making server-supplied text safe to log or show
//!   (`sanitise_untrusted`), which [`messages::Notify`] applies to
//!   its own message.
//! - [`proxy`] — HTTP CONNECT proxy support: proxy URI parsing
//!   (`parse_proxy_uri`, `HttpProxy`) with spice-gtk's
//!   semantics, and the CONNECT exchange
//!   (`write_connect_request`, `read_connect_response`,
//!   `parse_connect_response`) that tunnels a SPICE
//!   connection through a proxy such as Proxmox VE's
//!   `spiceproxy`.
//!
//! - [`ConnectionConfig`] — SPICE server connection
//!   parameters (host, port, TLS, credentials, HTTP proxy).
//!   This is the
//!   narrow configuration type that [`SpiceClient`] accepts.
//! - [`client`] — `SpiceClient` for managing SPICE channel
//!   connections (TLS/TCP, keepalive, link handshake, auth),
//!   including `connect_channel_with_caps` for forwarding a
//!   client's capabilities and reading back the server's.
//!
//! # Crypto provider
//!
//! TLS signature verification is delegated to the process-wide
//! rustls [`CryptoProvider`](tokio_rustls::rustls::crypto::CryptoProvider).
//! An embedding process that opens TLS SPICE connections must
//! install a default provider before connecting, e.g.
//! `rustls::crypto::aws_lc_rs::default_provider().install_default()`.
//! This crate does not pick a provider on the embedder's behalf.

pub mod client;
pub mod constants;
pub mod host_subject;
pub mod link;
pub mod logging;
pub mod messages;
pub mod parse;
pub mod proxy;
pub mod reader;
pub mod text;

use std::fmt;

pub use client::{SpiceClient, CA_ALONE_WARNING};

// Re-export the most commonly used items at the crate root
// for convenience.
pub use constants::{
    audio_data_mode, audio_fmt, capabilities, cursor_client, cursor_server, display_client,
    display_server, inputs_client, inputs_server, keyboard_modifiers, main_client, main_server,
    mouse_buttons, playback_server, port_client, port_server, spicevmc_client, spicevmc_server,
    video_codec_type, ChannelType, ImageType, NotifySeverity, SpiceError, SpiceVisibility,
    IMAGE_FLAGS_CACHE_ME, IMAGE_FLAGS_CACHE_REPLACE_ME, MOUSE_MODE_CLIENT, MOUSE_MODE_SERVER,
    SPICE_MAGIC, SPICE_VERSION_MAJOR, SPICE_VERSION_MINOR,
};

/// SPICE server connection parameters.
///
/// This is the narrow type that [`SpiceClient`] needs to
/// establish a connection; it deliberately excludes
/// application-level concerns like CLI parsing, .vv file
/// handling, and session settings.
///
/// Construct via struct literal syntax:
/// ```
/// # use shakenfist_spice_protocol::ConnectionConfig;
/// let config = ConnectionConfig {
///     host: "spice.example.com".into(),
///     port: 5900,
///     ..Default::default()
/// };
/// ```
#[derive(Clone, Default)]
pub struct ConnectionConfig {
    pub host: String,
    pub port: u16,
    pub tls_port: Option<u16>,
    pub password: Option<String>,
    /// PEM-encoded CA certificate for TLS. When present it
    /// is the *only* trust anchor for the connection: the
    /// public CA roots are not consulted, because a `ca=`
    /// field asserts a private PKI and nothing outside it
    /// should be able to answer for the backend. Hostname
    /// verification is relaxed in that case (SPICE servers
    /// commonly use self-signed certs without SAN
    /// extensions); pin `host_subject` to verify the
    /// server's identity instead. When absent, the public
    /// roots apply, and hostname verification is enforced
    /// as usual unless `host_subject` is pinned — a pin
    /// substitutes for it either way.
    pub ca_cert: Option<String>,
    /// Expected certificate subject, e.g.
    /// `C=US,O=Acme,CN=hv1`. When set, the TLS handshake
    /// fails unless the server's end-entity certificate
    /// subject matches it under spice-common's rules (see
    /// the [`host_subject`] module) — subject pinning
    /// substitutes for hostname verification, exactly as
    /// spice-gtk treats `cert-subject`, and does so whether
    /// or not a `ca_cert` is also configured. A malformed value
    /// fails [`SpiceClient::new`] rather than silently
    /// downgrading to an unpinned connection. `None`
    /// preserves the relaxed behaviour described on
    /// `ca_cert`.
    pub host_subject: Option<String>,
    /// HTTP proxy to tunnel the connection through with
    /// `CONNECT`, as a Proxmox VE `.vv` file's `proxy=` key
    /// requires. Build it with [`proxy::parse_proxy_uri`]
    /// where the address arrives as a string, so a malformed
    /// value fails there rather than at a dial. When set,
    /// every channel dials the proxy instead of `host`, asks
    /// it to `CONNECT` to `host:tls_port`, and runs TLS and
    /// the SPICE handshake through the tunnel. `host` is then
    /// never resolved locally: it is handed to the proxy
    /// verbatim and may be an opaque name only the proxy
    /// understands (Proxmox's is a signed ticket, which is
    /// why [`display_target`](Self::display_target) keeps it
    /// out of logs).
    ///
    /// A tunnel requires both `tls_port` and `host_subject`,
    /// and [`SpiceClient::new`] refuses a config that sets
    /// `proxy` without either. It is TLS-only because a
    /// plaintext session through a third-party proxy would
    /// have no identity check at all. It must be pinned
    /// because the TLS server name is then the proxy's host,
    /// used for SNI only: the name the certificate is checked
    /// against cannot identify the backend, so the pinned
    /// subject has to. `None` dials `host` directly, exactly
    /// as before this field existed.
    pub proxy: Option<proxy::HttpProxy>,
}

impl ConnectionConfig {
    /// A description of where this connection goes, safe to
    /// log, record in capture metadata, or put in a bug
    /// report.
    ///
    /// Without a proxy this is `host:port`, where the port is
    /// the one a connection dials: `tls_port` if set,
    /// otherwise `port`. With a proxy it is
    /// `<proxy host>:<proxy port> (tunnelled, target
    /// redacted)`, because `host` is then whatever the proxy
    /// was asked to connect to, and for Proxmox that is a
    /// signed ticket. The crate treats `host` as opaque and
    /// does not try to extract a friendlier name from it.
    pub fn display_target(&self) -> String {
        match &self.proxy {
            Some(proxy) => format!("{}:{} (tunnelled, target redacted)", proxy.host, proxy.port),
            None => format!("{}:{}", self.host, self.tls_port.unwrap_or(self.port)),
        }
    }
}

/// Redacting, so that `{:?}` on a config -- or on anything that
/// contains one -- cannot put a credential in a log.
///
/// A derived `Debug` would print `password`, and with a tunnel it
/// would print `host`, which for Proxmox is a signed ticket that
/// grants the connection. Either is a credential, and
/// [`display_target`](ConnectionConfig::display_target) exists
/// precisely to keep the second out of logs and bug reports; a
/// derive beside it would hand back what it withholds. Nothing
/// formatted a config when this impl was written, which is the
/// cheapest moment to make sure nothing can.
///
/// What a reader still gets: every field a connection's behaviour
/// turns on, and for the two redacted ones, whether they are set.
/// `password: None` and `password: Some("<redacted>")` are
/// distinguishable, because "is a password configured at all" is
/// usually the question being asked.
///
/// `ca_cert` is not a secret -- it is a public certificate -- but a
/// PEM blob is several lines of noise in a log line, so it prints as
/// its length. `host_subject` is a certificate subject, `proxy`
/// holds no credentials ([`proxy::ProxyError::CredentialsUnsupported`]),
/// and both print in full.
impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        /// `Some("<redacted>")` or `None`, never the value.
        fn presence<T>(value: &Option<T>) -> Option<&'static str> {
            value.as_ref().map(|_| "<redacted>")
        }

        f.debug_struct("ConnectionConfig")
            // Opaque, and credential-bearing, whenever it is the
            // target of a tunnel rather than a name we resolve.
            .field(
                "host",
                match &self.proxy {
                    Some(_) => &"<redacted: tunnel target>" as &dyn fmt::Debug,
                    None => &self.host,
                },
            )
            .field("port", &self.port)
            .field("tls_port", &self.tls_port)
            .field("password", &presence(&self.password))
            .field(
                "ca_cert",
                &self
                    .ca_cert
                    .as_ref()
                    .map(|pem| format!("<{} byte PEM>", pem.len())),
            )
            .field("host_subject", &self.host_subject)
            .field("proxy", &self.proxy)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxy::HttpProxy;

    /// A Proxmox `spiceproxy` pseudo-host: a signed ticket in the
    /// `host` field, which is why a tunnelled `host` is a credential.
    const PSEUDO_HOST: &str = "pvespiceproxy:6aaf3e30:100:pve1:61000::0ce0beef";

    fn tunnelled() -> ConnectionConfig {
        ConnectionConfig {
            host: PSEUDO_HOST.into(),
            port: 0,
            tls_port: Some(61000),
            password: Some("s3cret".into()),
            ca_cert: Some("-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n".into()),
            host_subject: Some("CN=hv1".into()),
            proxy: Some(HttpProxy {
                host: "pve1.example".into(),
                port: 3128,
            }),
        }
    }

    #[test]
    fn debug_redacts_the_password_but_keeps_its_presence() {
        let config = ConnectionConfig {
            host: "hv1.example".into(),
            port: 5900,
            password: Some("s3cret".into()),
            ..Default::default()
        };
        let shown = format!("{config:?}");
        assert!(!shown.contains("s3cret"), "password printed: {shown}");
        assert!(
            shown.contains(r#"password: Some("<redacted>")"#),
            "does not show that a password is set: {shown}"
        );

        // A reader can still tell "no password" from "redacted".
        let shown = format!(
            "{:?}",
            ConnectionConfig {
                password: None,
                ..config
            }
        );
        assert!(
            shown.contains("password: None"),
            "an absent password should say so: {shown}"
        );
    }

    #[test]
    fn debug_redacts_a_tunnelled_host_because_it_is_a_ticket() {
        let shown = format!("{:?}", tunnelled());

        // `host` is a signed Proxmox ticket here, which is why
        // `display_target` withholds it; `Debug` must not undo that.
        assert!(
            !shown.contains("pvespiceproxy"),
            "tunnel target printed: {shown}"
        );
        assert!(!shown.contains("0ce0beef"), "ticket printed: {shown}");
        assert!(!shown.contains("s3cret"), "password printed: {shown}");

        // The proxy itself is not a secret, and is what an operator
        // reading a log needs to see.
        assert!(
            shown.contains("pve1.example"),
            "the proxy should still be shown: {shown}"
        );
        // The PEM is public, but prints as its length rather than
        // several lines of base64.
        assert!(
            !shown.contains("BEGIN CERTIFICATE"),
            "ca_cert PEM printed in full: {shown}"
        );
        assert!(shown.contains("byte PEM"), "ca_cert elided oddly: {shown}");
    }

    #[test]
    fn debug_shows_an_untunnelled_host_in_full() {
        // Without a proxy the host is a name we resolve ourselves, not
        // a credential, and eliding it would make the impl useless for
        // the debugging it exists to serve.
        let config = ConnectionConfig {
            host: "hv1.example".into(),
            port: 5900,
            tls_port: Some(5901),
            host_subject: Some("C=US,O=Acme,CN=hv1".into()),
            ..Default::default()
        };
        let shown = format!("{config:?}");
        assert!(shown.contains("hv1.example"), "host elided: {shown}");
        assert!(shown.contains("5901"), "tls_port elided: {shown}");
        assert!(
            shown.contains("C=US,O=Acme,CN=hv1"),
            "host_subject elided: {shown}"
        );
    }
}
