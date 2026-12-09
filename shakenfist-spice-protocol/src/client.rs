/// SPICE client connection management
use anyhow::{anyhow, Context, Result};
use socket2::SockRef;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error, OtherError, RootCertStore,
    SignatureScheme,
};
use tokio_rustls::TlsConnector;
use tracing::{debug, info, warn};

use crate::constants::capabilities;
use crate::host_subject::{parse_host_subject, ExpectedSubject, PinnedSubjectRejected};
use crate::link::{
    check_advertised_caps, default_channel_caps, perform_auth, perform_link_with_caps, LinkRefusal,
    SpiceLinkReply, SpiceStream,
};
use crate::proxy::{establish_tunnel, CONNECT_EXCHANGE_TIMEOUT};
use crate::{ChannelType, ConnectionConfig};

/// TLS certificate verifier that trusts a caller-supplied CA and, for
/// that CA alone, tolerates a hostname mismatch. SPICE self-signed
/// certificates typically lack SAN extensions, so standard hostname
/// checking always fails against a backend reached by IP. The CA
/// trust itself validates the server identity — optionally strengthened
/// by pinning the certificate subject: when an expected subject is
/// configured, the end-entity certificate must match it or the
/// handshake fails (subject pinning substitutes for hostname
/// verification, exactly as in spice-gtk).
///
/// What keeps that tolerance honest is where this verifier is
/// installed: [`needs_spice_verifier`] admits it only for a connection
/// that identifies the server by something other than its hostname.
/// A connection with neither a private CA nor a pin gets the stock
/// webpki verifier and its name check, because against the public
/// roots — which will vouch for any domain a presenter controls — the
/// name is the only thing tying a certificate to this backend.
/// [`build_root_store`] explains why the two root sets are never mixed.
///
/// Signature verification is delegated to the process-wide rustls
/// [`CryptoProvider`], captured at construction. The embedding process
/// must install a default provider (e.g. `ring` or `aws-lc-rs`) before a
/// TLS connection is made; ryll and the kerbside proxy both install
/// `ring`. Capturing it here rather than hardcoding one provider keeps
/// this crate agnostic to the embedder's choice.
#[derive(Debug)]
struct SpiceCaVerifier {
    webpki: Arc<WebPkiServerVerifier>,
    provider: Arc<CryptoProvider>,
    expected_subject: Option<ExpectedSubject>,
    /// Set the first time a certificate is accepted on the CA alone:
    /// its name did not match and no subject is pinned. Shared with
    /// the owning [`SpiceClient`], which reports it through
    /// [`SpiceClient::trusted_by_ca_alone`].
    ca_alone: Arc<AtomicBool>,
}

impl SpiceCaVerifier {
    fn new(
        roots: Arc<RootCertStore>,
        provider: Arc<CryptoProvider>,
        expected_subject: Option<ExpectedSubject>,
        ca_alone: Arc<AtomicBool>,
    ) -> Result<Self> {
        let webpki =
            WebPkiServerVerifier::builder_with_provider(roots, provider.clone()).build()?;
        Ok(SpiceCaVerifier {
            webpki,
            provider,
            expected_subject,
            ca_alone,
        })
    }

    /// Record a certificate accepted despite its name. With a pinned
    /// subject that is the designed path and worth only `info!`. With
    /// none, any certificate the CA issued -- to any host in the
    /// cluster PKI -- would have been accepted here, so warn, naming
    /// the remedy. A SPICE session runs this once per channel, so the
    /// warning is logged once per verifier, which is once per
    /// [`SpiceClient`], and later channels log at `debug!`.
    fn note_name_mismatch_accepted(&self) {
        if self.expected_subject.is_some() {
            info!("TLS: accepting certificate despite hostname mismatch: pinned subject matches");
        } else if !self.ca_alone.swap(true, Ordering::Relaxed) {
            warn!("TLS: {CA_ALONE_WARNING}");
        } else {
            debug!("TLS: accepting certificate on the CA alone (already warned)");
        }
    }

    /// Enforce the pinned subject, if one is configured, against the
    /// end-entity certificate. Runs only after the chain has validated;
    /// any failure (mismatch, undecodable subject) rejects the
    /// handshake — fail closed, never a skip.
    fn check_subject(&self, end_entity: &CertificateDer<'_>) -> std::result::Result<(), Error> {
        let Some(expected) = &self.expected_subject else {
            return Ok(());
        };
        match expected.matches_cert_der(end_entity.as_ref()) {
            Ok(()) => {
                debug!("TLS: certificate subject matches pinned host_subject {expected}");
                Ok(())
            }
            Err(e) => {
                warn!("TLS: rejecting certificate: pinned host_subject {expected}: {e}");
                // `Other` carrying the reason, not `NotValidForName`:
                // that variant is what an ordinary hostname mismatch
                // gives, so a caller could not tell a pin refusal from
                // one, and the reason reached the log alone (#684).
                // It costs a different TLS alert -- certificate_unknown
                // rather than bad_certificate -- which is the alert RFC
                // 5246 defines for "some other unspecified issue arose
                // in processing the certificate".
                Err(Error::InvalidCertificate(CertificateError::Other(
                    OtherError(Arc::new(PinnedSubjectRejected::new(e))),
                )))
            }
        }
    }
}

impl ServerCertVerifier for SpiceCaVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, Error> {
        // Verify the certificate chain against our CA roots, but
        // skip hostname checking (SPICE certs lack SAN extensions).
        // The pinned-subject check (if configured) runs on every
        // accept path, so it cannot be bypassed by a certificate
        // that happens to carry a matching SAN.
        match self.webpki.verify_server_cert(
            end_entity,
            intermediates,
            _server_name,
            _ocsp_response,
            now,
        ) {
            Ok(v) => {
                self.check_subject(end_entity)?;
                Ok(v)
            }
            // webpki only checks the name after the chain has validated,
            // so a hostname mismatch means "valid chain, wrong name".
            // Forgivable here, and only here: this verifier runs for a
            // connection that identifies the server some other way (see
            // `needs_spice_verifier`), and such a backend is routinely
            // dialled by IP while its certificate carries a hostname CN
            // and no SAN. A connection with no other identity never
            // reaches this code — it gets the stock webpki verifier, so
            // forgiving the name is not something this arm can do to it.
            Err(Error::InvalidCertificate(
                CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
            )) => {
                self.check_subject(end_entity)?;
                self.note_name_mismatch_accepted();
                Ok(ServerCertVerified::assertion())
            }
            // Other errors (expired, unknown CA, bad signature) are
            // still fatal.
            Err(e) => Err(e),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        tokio_rustls::rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        tokio_rustls::rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// What ryll logs, and a host may show, when a TLS connection's only
/// identity check was the CA: the certificate's name did not match the
/// server and no `host-subject` is pinned. Any certificate the CA has
/// issued, to any host in that PKI, would have been accepted. Refusing
/// the connection instead is deliberately not done: Shaken Fist
/// publishes no subject unless the operator configured one, so the
/// unpinned case is the common one (see ryll#359).
pub const CA_ALONE_WARNING: &str = "certificate accepted on the CA alone: its name does not \
     match the server and no host-subject is pinned, so any certificate this CA issued would \
     have been accepted. Set host-subject in the .vv file to pin the server's identity.";

/// The trust anchors for a SPICE TLS connection, and which of the two
/// kinds they are. They travel together because a caller needs both:
/// the store to verify the chain against, and whether it came from a
/// `.vv` `ca=` field to decide the rest of the connection's posture.
/// Returning the decision [`build_root_store`] already made keeps it
/// from being re-derived, and drifting, at the call site.
#[derive(Debug)]
struct TrustAnchors {
    store: RootCertStore,
    /// True when `store` holds exactly the certificates a `ca=` field
    /// supplied, false when it holds the public WebPKI roots.
    private_pki: bool,
}

/// Build the trust anchor set for a SPICE TLS connection.
///
/// A `.vv` file's `ca=` field asserts a private PKI, so the certificate
/// it carries is the *whole* trust anchor set for that connection
/// rather than an addition to the public WebPKI roots. Seeding both
/// meant any certificate issued by any public CA also chained
/// successfully, and because this crate deliberately relaxes hostname
/// verification for a custom CA (see [`SpiceCaVerifier`]) while
/// `host_subject` pinning is optional — Shaken Fist publishes no
/// subject unless the operator configured one — that chain check was
/// frequently the only check a connection made. An on-path attacker
/// between the viewer and the hypervisor needed nothing more than a
/// free publicly issued certificate for a domain of their own to
/// terminate the SPICE session: full keyboard, mouse and framebuffer
/// access to the guest.
///
/// The two cases are therefore exclusive. With a custom CA the store
/// holds exactly the certificates that CA field supplied; only without
/// one do the public roots apply, which is a reachable case —
/// `--direct HOST:PORT:TLS_PORT` and a `.vv` carrying `tls-port` with
/// no `ca=` both land there, and have nothing else to trust.
fn build_root_store(ca_cert: Option<&str>) -> Result<TrustAnchors> {
    let mut store = RootCertStore::empty();

    let Some(ca_cert) = ca_cert else {
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        return Ok(TrustAnchors {
            store,
            private_pki: false,
        });
    };

    // The .vv ca= field contains inline PEM with literal "\n" sequences
    let pem_str = ca_cert.replace("\\n", "\n");
    let mut reader = std::io::BufReader::new(pem_str.as_bytes());
    let certs = rustls_pemfile::certs(&mut reader).collect::<Result<Vec<_>, _>>()?;

    if certs.is_empty() {
        return Err(anyhow!("No certificates found in ca= field"));
    }

    for cert in certs {
        store.add(cert)?;
    }

    Ok(TrustAnchors {
        store,
        private_pki: true,
    })
}

/// Whether a connection needs [`SpiceCaVerifier`], which forgives a
/// hostname mismatch, in place of the stock webpki verifier, which does
/// not.
///
/// Hostname verification is only worth anything where the hostname is
/// what identifies the server. A SPICE backend is routinely reached by
/// IP while its certificate carries a hostname CN and no SAN at all, so
/// the name check rejects exactly the right certificate — but that is
/// only safe to forgive where the connection knows the server some
/// other way. Two things supply that: a `ca=` field, which says the
/// certificate must have been issued by this cluster's own CA, and a
/// pinned `host-subject`, which says which certificate. Either will do,
/// and `host_subject` documents the pin as substituting for the
/// hostname check exactly as spice-gtk's `cert-subject` does.
///
/// With neither, the roots are the public ones and the name is all
/// there is. Forgiving it would accept any publicly issued certificate
/// for any domain the presenter controls, so that connection keeps the
/// stock verifier and its name check.
fn needs_spice_verifier(
    anchors: &TrustAnchors,
    expected_subject: Option<&ExpectedSubject>,
) -> bool {
    anchors.private_pki || expected_subject.is_some()
}

/// How long a channel's TCP dial may take. Without a bound, a dial to an
/// address that silently drops SYNs waits out the operating system's own
/// connect timeout (about 75 seconds on macOS, minutes on Linux), during
/// which a host has nothing to show but "Connecting".
pub const DIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// How long each handshake stage of a channel link may take once the
/// socket is open: the TLS handshake, the SPICE link exchange, and ticket
/// authentication are each bounded by this separately. TCP keepalive only
/// notices a dead peer; a live one that accepts the connection and never
/// answers would otherwise hold the link forever.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// SPICE client for managing connections to channels
pub struct SpiceClient {
    config: ConnectionConfig,
    tls_connector: Option<TlsConnector>,
    /// [`DIAL_TIMEOUT`], held per client so tests can shorten it.
    dial_timeout: Duration,
    /// [`HANDSHAKE_TIMEOUT`], held per client so tests can shorten it.
    handshake_timeout: Duration,
    /// Shared with this client's [`SpiceCaVerifier`], if it has one;
    /// see [`SpiceClient::trusted_by_ca_alone`].
    ca_alone: Arc<AtomicBool>,
}

impl SpiceClient {
    /// Create a new SPICE client from configuration.
    ///
    /// Fails if `config.host_subject` is set but malformed: a broken
    /// pin must refuse to start rather than silently downgrade to an
    /// unpinned connection. The pin is validated even when no TLS port
    /// is configured yet, so the error surfaces on the first (possibly
    /// plaintext) connection attempt, not only after a `need_secured`
    /// retry upgrades to TLS.
    ///
    /// Also fails if `config.proxy` is set without a `host_subject` or
    /// without a `tls_port`: a tunnel is TLS-only and must be pinned (see
    /// [`ConnectionConfig::proxy`]). Both are checked here, before a TLS
    /// connector exists, rather than on the dial path, so that no caller
    /// can reach a dial with a misconfigured tunnel.
    pub fn new(config: ConnectionConfig) -> Result<Self> {
        let expected_subject = config
            .host_subject
            .as_deref()
            .map(parse_host_subject)
            .transpose()
            .map_err(|e| anyhow!("refusing to connect with a malformed host_subject: {e}"))?;

        if let Some(proxy) = &config.proxy {
            // Under a tunnel the TLS server name is the proxy's host,
            // which cannot identify the backend, so the pinned subject
            // is the only identity check the connection has.
            if expected_subject.is_none() {
                return Err(anyhow!(
                    "refusing to tunnel through HTTP proxy {proxy} without a host_subject: a \
                     tunnelled connection must pin the server's certificate subject"
                ));
            }
            // A plaintext session through a third-party proxy would have
            // no identity check at all.
            if config.tls_port.is_none() {
                return Err(anyhow!(
                    "refusing to tunnel through HTTP proxy {proxy} without a tls_port: tunnelled \
                     connections are TLS-only"
                ));
            }
        }

        let ca_alone = Arc::new(AtomicBool::new(false));
        let tls_connector = if config.tls_port.is_some() {
            Some(Self::create_tls_connector(
                &config,
                expected_subject,
                ca_alone.clone(),
            )?)
        } else {
            None
        };

        Ok(SpiceClient {
            config,
            tls_connector,
            dial_timeout: DIAL_TIMEOUT,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            ca_alone,
        })
    }

    /// Whether a channel of this client has accepted a certificate on
    /// its CA alone: a private CA, a name that did not match, and no
    /// pinned `host_subject` (see [`CA_ALONE_WARNING`]). Always false
    /// for plaintext, for the public roots (whose name check is never
    /// forgiven), and with a pin. The verifier has already logged it;
    /// this is for a host that wants to show it as well, and is
    /// meaningful once the first channel has connected.
    pub fn trusted_by_ca_alone(&self) -> bool {
        self.ca_alone.load(Ordering::Relaxed)
    }

    /// Create TLS connector with optional CA certificate and optional
    /// pinned certificate subject.
    fn create_tls_connector(
        config: &ConnectionConfig,
        expected_subject: Option<ExpectedSubject>,
        ca_alone: Arc<AtomicBool>,
    ) -> Result<TlsConnector> {
        // A custom CA replaces the public roots rather than joining
        // them; `build_root_store` reports which case it took so the
        // question is not asked twice.
        let anchors = build_root_store(config.ca_cert.as_deref())?;

        let tls_config = if needs_spice_verifier(&anchors, expected_subject.as_ref()) {
            // SPICE certificates typically lack SAN extensions, so
            // standard hostname verification always fails against a
            // backend reached by IP. This connection identifies the
            // server another way, so use the verifier that checks the
            // chain, enforces any pinned subject, and forgives the name.
            // It delegates signature checks to the process-wide crypto
            // provider, so one must be installed before we connect.
            let provider = CryptoProvider::get_default()
                .ok_or_else(|| {
                    anyhow!(
                        "no rustls CryptoProvider installed; the embedding process must call \
                         install_default() (e.g. rustls::crypto::ring::default_provider()) \
                         before establishing a SPICE TLS connection"
                    )
                })?
                .clone();
            let verifier = SpiceCaVerifier::new(
                Arc::new(anchors.store),
                provider,
                expected_subject,
                ca_alone,
            )?;
            ClientConfig::builder()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(verifier))
                .with_no_client_auth()
        } else {
            // Public roots and nothing else to go on, so the stock
            // verifier's hostname check is the identity check.
            ClientConfig::builder()
                .with_root_certificates(anchors.store)
                .with_no_client_auth()
        };

        Ok(TlsConnector::from(Arc::new(tls_config)))
    }

    /// Connect to a specific channel, advertising ryll's default
    /// capabilities (see [`perform_link`](crate::link::perform_link)).
    pub async fn connect_channel(
        &self,
        connection_id: u32,
        channel_type: ChannelType,
        channel_id: u8,
    ) -> Result<SpiceStream> {
        let (stream, _reply) = self
            .connect_channel_with_caps(
                connection_id,
                channel_type,
                channel_id,
                &[capabilities::DEFAULT_COMMON],
                &[default_channel_caps(channel_type)],
            )
            .await?;
        Ok(stream)
    }

    /// Connect to a specific channel, advertising exactly the given common
    /// and channel capability words (see [`perform_link_with_caps`]), and
    /// return the authenticated stream together with the server's
    /// [`SpiceLinkReply`], whose `common_caps` and `channel_caps` are the
    /// capabilities the server offers.
    ///
    /// This is the path for a proxy forwarding a real client's
    /// capabilities to the server on its backend leg. `common_caps` must
    /// include `AUTH_SELECTION` and `MINI_HEADER` (checked before
    /// dialling), and the server's reply must list those and `AUTH_SPICE`
    /// (checked before authenticating), or this fails with a
    /// [`LinkError::MissingRequiredCaps`](crate::reader::LinkError::MissingRequiredCaps)
    /// naming what is missing.
    pub async fn connect_channel_with_caps(
        &self,
        connection_id: u32,
        channel_type: ChannelType,
        channel_id: u8,
        common_caps: &[u32],
        channel_caps: &[u32],
    ) -> Result<(SpiceStream, SpiceLinkReply)> {
        // Refuse unsendable caps before dialling, not after.
        check_advertised_caps(common_caps, channel_caps)?;

        // Determine if we should use TLS. `new` refuses a proxy without a
        // TLS port, so a tunnelled connection always takes the first arm.
        let (use_tls, port) = match self.config.tls_port {
            Some(tls_port) => (true, tls_port),
            None => (false, self.config.port),
        };

        let mut stream = self.open_transport(use_tls, port).await?;

        // Perform link handshake
        info!(
            "{}: performing link handshake (id={})",
            channel_type.name(),
            channel_id
        );

        let reply = tokio::time::timeout(
            self.handshake_timeout,
            perform_link_with_caps(
                &mut stream,
                connection_id,
                channel_type,
                channel_id,
                common_caps,
                channel_caps,
            ),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "{}: SPICE link handshake with {} did not complete within {:?}",
                channel_type.name(),
                self.config.display_target(),
                self.handshake_timeout
            )
        })??;

        // A refusal reaches the caller as a typed `LinkRefusal` rather
        // than as a message: kerbside retries the backend leg over TLS
        // for `NeedSecured` and must not retry any other refusal, and
        // it had nothing but the message text to tell them apart
        // (#671).
        if let Some(refusal) = LinkRefusal::from_reply_error(reply.error) {
            return Err(refusal.into());
        }

        // perform_auth assumes the server offers auth selection and SPICE
        // ticket auth, and the stream is only useful to a mini-header
        // speaker.
        reply.check_client_requirements()?;

        // Perform authentication
        info!("{}: authenticating...", channel_type.name());
        tokio::time::timeout(
            self.handshake_timeout,
            perform_auth(&mut stream, &reply.pub_key, self.config.password.as_deref()),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "{}: authentication with {} did not complete within {:?}",
                channel_type.name(),
                self.config.display_target(),
                self.handshake_timeout
            )
        })??;

        info!("{}: connected successfully", channel_type.name());

        Ok((stream, reply))
    }

    /// Open the byte stream a channel's link handshake runs over: dial,
    /// set `nodelay` and keepalive, run the HTTP CONNECT exchange if a
    /// proxy is configured, and wrap the result in TLS if `use_tls`.
    ///
    /// `port` is the SPICE server's port. Without a proxy it is dialled
    /// on `config.host`; with one, the proxy is dialled instead and asked
    /// to connect to `config.host:port`. A tunnel is TLS-only, so a
    /// plaintext request with a proxy configured is refused before
    /// anything is dialled.
    async fn open_transport(&self, use_tls: bool, port: u16) -> Result<SpiceStream> {
        let proxy = self.config.proxy.as_ref();
        if proxy.is_some() && !use_tls {
            return Err(anyhow!(
                "refusing to open a plaintext connection through an HTTP proxy: tunnelled \
                 connections are TLS-only"
            ));
        }

        debug!(
            "Connecting to {} (TLS: {})",
            self.config.display_target(),
            use_tls
        );

        // Connect TCP. A (host, port) tuple rather than a formatted
        // "host:port" string, so an IP literal (IPv6 included) is parsed
        // as one rather than split back apart at its last ':' and handed
        // to the resolver.
        let (dial_host, dial_port, dial_label) = match proxy {
            Some(proxy) => (
                proxy.host.as_str(),
                proxy.port,
                format!("HTTP proxy {proxy}"),
            ),
            None => (
                self.config.host.as_str(),
                port,
                format!("{}:{port}", self.config.host),
            ),
        };
        let mut tcp_stream = tokio::time::timeout(
            self.dial_timeout,
            TcpStream::connect((dial_host, dial_port)),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "timed out after {:?} connecting to {}",
                self.dial_timeout,
                dial_label
            )
        })?
        .with_context(|| format!("connecting to {dial_label}"))?;
        tcp_stream.set_nodelay(true)?;

        // Enable TCP keepalive to prevent NAT/firewall idle timeouts and
        // detect dead connections.  Values match spice-gtk behaviour:
        // 30 s idle before first probe, then 3 probes at 15 s intervals
        // (75 s total to detect a dead peer). Under a tunnel this is the
        // socket to the proxy, which is the only socket there is.
        let sock_ref = SockRef::from(&tcp_stream);
        let keepalive = socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(30))
            .with_interval(Duration::from_secs(15))
            .with_retries(3);
        sock_ref.set_keepalive(true)?;
        sock_ref.set_tcp_keepalive(&keepalive)?;

        // Ask the proxy for a tunnel to the SPICE server. On success the
        // stream is positioned at the server's first byte, so TLS runs
        // over it exactly as over a direct connection.
        if proxy.is_some() {
            establish_tunnel(
                &mut tcp_stream,
                &self.config.host,
                port,
                CONNECT_EXCHANGE_TIMEOUT,
            )
            .await?;
        }

        // Wrap in TLS if needed
        let stream = if use_tls {
            let connector = self
                .tls_connector
                .as_ref()
                .ok_or_else(|| anyhow!("TLS not configured"))?;

            let server_name = match proxy {
                // Under a tunnel `host` is whatever the proxy was asked to
                // connect to, which need not be a valid server name at all
                // (Proxmox's pseudo-hostname has colons in it, so
                // `ServerName` rejects it outright). The proxy's host is
                // used instead, and it is SNI only, not an identity claim:
                // `new` refuses a tunnel without `host_subject`, so this
                // connection always gets `SpiceCaVerifier`, which forgives
                // the name and enforces the pinned subject. The proxy's
                // name could not be the identity check anyway: in a
                // Proxmox cluster the proxy may be a different node from
                // the one running the VM. qemu ignores SNI.
                Some(proxy) => ServerName::try_from(proxy.host.clone())?,
                None => ServerName::try_from(self.config.host.clone())?,
            };
            let tls_stream = tokio::time::timeout(
                self.handshake_timeout,
                connector.connect(server_name, tcp_stream),
            )
            .await
            .map_err(|_| {
                anyhow!(
                    "TLS handshake with {} did not complete within {:?}",
                    self.config.display_target(),
                    self.handshake_timeout
                )
            })?
            .with_context(|| format!("TLS handshake with {}", self.config.display_target()))?;
            SpiceStream::Tls(tls_stream)
        } else {
            SpiceStream::Plain(tcp_stream)
        };

        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Not imported above: the client's own code path reaches the
    // reply's error code only through `LinkRefusal::from_reply_error`,
    // so only the fake servers here name `SpiceError` now.
    use crate::SpiceError;
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, DnValue, IsCa, Issuer,
        KeyPair,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::TlsAcceptor;

    use crate::proxy::{ConnectError, HttpProxy};
    use crate::reader::LinkError;

    // ── Test helpers ────────────────────────────────────────────────

    /// A CryptoProvider for `SpiceCaVerifier::new`. Tests pass it
    /// directly rather than going through the process-wide
    /// `CryptoProvider::install_default()`/`get_default()` machinery:
    /// `SpiceCaVerifier` only uses whatever provider it is handed, and
    /// only the tunnelled-connection tests exercise
    /// `SpiceClient::create_tls_connector` (the only caller that consults
    /// the global default, see `install_crypto_provider`), so a fresh
    /// instance per test avoids any cross-test install race entirely.
    fn crypto_provider() -> Arc<CryptoProvider> {
        Arc::new(tokio_rustls::rustls::crypto::ring::default_provider())
    }

    /// Install a process-wide default CryptoProvider, for the tests that
    /// go through `SpiceClient::new` with a TLS port and so reach
    /// `create_tls_connector`, which (like production) requires one.
    /// Losing an install race to another test is fine: all that matters
    /// is that some provider is installed afterwards.
    fn install_crypto_provider() {
        let _ =
            CryptoProvider::install_default(tokio_rustls::rustls::crypto::ring::default_provider());
    }

    fn utf8(s: &str) -> DnValue {
        DnValue::Utf8String(s.to_string())
    }

    /// A minted certificate authority: both encodings of the CA
    /// certificate, plus the material needed to sign leaves under it.
    struct TestCa {
        der: Vec<u8>,
        /// The same certificate as it would appear in a `.vv` file's
        /// `ca=` field: PEM with literal `\n` escape sequences rather
        /// than real newlines, so a test that feeds this to
        /// `build_root_store` drives the unescaping production does.
        vv_ca_field: String,
        key: KeyPair,
        params: CertificateParams,
    }

    /// Mint a self-signed CA certificate with
    /// `BasicConstraints::Unconstrained`, plus the key pair and params
    /// needed to sign leaf certificates under it. `cn` names the
    /// authority: two CAs in one test must not share rcgen's default
    /// subject, or webpki matches a leaf to the wrong trust anchor by
    /// name and reports `BadSignature` where the honest answer is
    /// `UnknownIssuer`.
    fn make_ca(cn: &str) -> TestCa {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, utf8(cn));
        params.distinguished_name = dn;
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        TestCa {
            der: cert.der().to_vec(),
            vv_ca_field: cert.pem().replace('\n', "\\n"),
            key,
            params,
        }
    }

    /// Mint a leaf certificate signed by the given CA, carrying exactly
    /// the given subject attributes in order and no SAN entries at all
    /// (real SPICE server certificates typically lack SANs, which is
    /// exactly what makes hostname verification unusable for them).
    fn leaf_signed_by(
        ca_key: &KeyPair,
        ca_params: &CertificateParams,
        entries: &[(DnType, DnValue)],
    ) -> Vec<u8> {
        leaf_and_key_signed_by(ca_key, ca_params, entries).0
    }

    /// `leaf_signed_by`, also returning the leaf's key pair, for a test
    /// that needs to run a TLS server presenting the leaf.
    fn leaf_and_key_signed_by(
        ca_key: &KeyPair,
        ca_params: &CertificateParams,
        entries: &[(DnType, DnValue)],
    ) -> (Vec<u8>, KeyPair) {
        let issuer = Issuer::from_params(ca_params, ca_key);
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        let mut dn = DistinguishedName::new();
        for (ty, value) in entries {
            dn.push(ty.clone(), value.clone());
        }
        params.distinguished_name = dn;
        let leaf_key = KeyPair::generate().unwrap();
        let der = params.signed_by(&leaf_key, &issuer).unwrap().der().to_vec();
        (der, leaf_key)
    }

    /// Mint a leaf certificate carrying a subject alternative name.
    /// The stock webpki verifier will not match a name without one, so
    /// this exists purely to give the name check something it is
    /// capable of accepting. Real SPICE certificates look like
    /// `leaf_signed_by`'s output instead, which is the whole reason
    /// `SpiceCaVerifier` exists.
    fn leaf_with_san(ca_key: &KeyPair, ca_params: &CertificateParams, san: &str) -> Vec<u8> {
        let issuer = Issuer::from_params(ca_params, ca_key);
        let params = CertificateParams::new(vec![san.to_string()]).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        params.signed_by(&leaf_key, &issuer).unwrap().der().to_vec()
    }

    /// Build a root store trusting exactly the given CA DER.
    fn root_store(ca_der: &[u8]) -> Arc<RootCertStore> {
        let mut store = RootCertStore::empty();
        store.add(CertificateDer::from(ca_der.to_vec())).unwrap();
        Arc::new(store)
    }

    /// Run `verify_server_cert` on a lone end-entity certificate (no
    /// intermediates, no OCSP response) against the given server name.
    fn verify(
        verifier: &SpiceCaVerifier,
        leaf_der: &[u8],
        server_name: &str,
    ) -> std::result::Result<ServerCertVerified, Error> {
        let end_entity = CertificateDer::from(leaf_der.to_vec());
        let name = ServerName::try_from(server_name.to_string()).unwrap();
        verifier.verify_server_cert(&end_entity, &[], &name, &[], UnixTime::now())
    }

    // ── SpiceCaVerifier ─────────────────────────────────────────────

    #[test]
    fn accept_matching_subject() {
        let ca = make_ca("cluster ca");
        let leaf = leaf_signed_by(
            &ca.key,
            &ca.params,
            &[
                (DnType::CountryName, utf8("US")),
                (DnType::OrganizationName, utf8("Kerbside CI")),
                (DnType::CommonName, utf8("hv1")),
            ],
        );
        let expected = parse_host_subject("C=US,O=Kerbside CI,CN=hv1").unwrap();
        let verifier = SpiceCaVerifier::new(
            root_store(&ca.der),
            crypto_provider(),
            Some(expected),
            Arc::default(),
        )
        .unwrap();

        assert!(verify(&verifier, &leaf, "localhost").is_ok());
    }

    #[test]
    fn reject_mismatching_subject() {
        let ca = make_ca("cluster ca");
        let leaf = leaf_signed_by(&ca.key, &ca.params, &[(DnType::CommonName, utf8("other"))]);
        let expected = parse_host_subject("CN=hv1").unwrap();
        let verifier = SpiceCaVerifier::new(
            root_store(&ca.der),
            crypto_provider(),
            Some(expected),
            Arc::default(),
        )
        .unwrap();

        let err = verify(&verifier, &leaf, "localhost").expect_err("the pin should refuse this");
        // The refusal says a pinned subject refused it, and names both
        // subjects, rather than rendering as the bare `NotValidForName`
        // an ordinary hostname mismatch gives (#684).
        let rejection = pinned_subject_rejection(&err)
            .unwrap_or_else(|| panic!("expected a pinned-subject rejection, got {err:?}"));
        assert!(
            matches!(
                rejection.error(),
                crate::host_subject::HostSubjectError::Mismatch { expected, .. } if expected == "CN=hv1"
            ),
            "expected a mismatch naming the pinned subject, got {rejection}"
        );
        let shown = err.to_string();
        assert!(shown.contains("host_subject"), "unhelpful error {shown:?}");
        assert!(shown.contains("CN=hv1"), "unhelpful error {shown:?}");
    }

    /// The pinned-subject rejection inside a rustls error, if that is
    /// what refused the certificate.
    fn pinned_subject_rejection(err: &Error) -> Option<&PinnedSubjectRejected> {
        match err {
            Error::InvalidCertificate(CertificateError::Other(other)) => {
                other.0.downcast_ref::<PinnedSubjectRejected>()
            }
            _ => None,
        }
    }

    #[test]
    fn subject_pin_substitutes_for_hostname() {
        // Every leaf here has no SAN entries, so webpki's hostname check
        // always fails and every accept flows through the
        // NotValidForName arm — the pinned subject is what actually
        // gates acceptance, exactly as it substitutes for hostname
        // verification in spice-gtk. Use a server name that cannot
        // possibly match anything to make that arm unambiguous, and
        // confirm the pin still lets a subject-matching certificate
        // through.
        let ca = make_ca("cluster ca");
        let leaf = leaf_signed_by(&ca.key, &ca.params, &[(DnType::CommonName, utf8("hv1"))]);
        let expected = parse_host_subject("CN=hv1").unwrap();
        let verifier = SpiceCaVerifier::new(
            root_store(&ca.der),
            crypto_provider(),
            Some(expected),
            Arc::default(),
        )
        .unwrap();

        assert!(verify(&verifier, &leaf, "definitely-not-the-cert.example").is_ok());
    }

    #[test]
    fn no_pin_preserves_relaxed_behaviour() {
        // Today's behaviour: with no host_subject configured, a
        // hostname mismatch against a custom-CA-signed cert is still
        // accepted (the CA trust is the only identity check).
        let ca = make_ca("cluster ca");
        let leaf = leaf_signed_by(
            &ca.key,
            &ca.params,
            &[(DnType::CommonName, utf8("whatever"))],
        );
        let verifier =
            SpiceCaVerifier::new(root_store(&ca.der), crypto_provider(), None, Arc::default())
                .unwrap();

        assert!(verify(&verifier, &leaf, "definitely-not-the-cert.example").is_ok());
    }

    // ── Trust anchor set ────────────────────────────────────────────

    #[test]
    fn custom_ca_replaces_the_public_roots() {
        // A `.vv` `ca=` field asserts a private PKI, so it is the whole
        // trust anchor set. Adding it to the public roots instead left
        // every publicly issued certificate chaining successfully,
        // which for an unpinned connection was the only check made.
        let ca = make_ca("cluster ca");
        let anchors = build_root_store(Some(&ca.vv_ca_field)).unwrap();
        assert_eq!(anchors.store.roots.len(), 1);
        assert!(anchors.private_pki);

        // Without one there is nothing else to trust, so the public
        // roots still apply there — `--direct HOST:PORT:TLS_PORT` and a
        // `.vv` with `tls-port` and no `ca=` both reach this branch.
        let anchors = build_root_store(None).unwrap();
        assert_eq!(
            anchors.store.roots.len(),
            webpki_roots::TLS_SERVER_ROOTS.len()
        );
        assert!(anchors.store.roots.len() > 1);
        assert!(!anchors.private_pki);
    }

    #[test]
    fn certificate_outside_the_custom_ca_is_rejected() {
        // `public_ca` stands in for a public CA: no test can sign a
        // leaf under a real one, but "an issuer the `.vv` never named"
        // is exactly the property that matters. Before the narrowing,
        // the store carried the Mozilla roots too, so a certificate of
        // this shape — a free one for a domain the attacker controls —
        // chained, its name mismatch was forgiven, and an on-path
        // attacker owned the session.
        let cluster_ca = make_ca("cluster ca");
        let public_ca = make_ca("public ca");
        let leaf = leaf_signed_by(
            &public_ca.key,
            &public_ca.params,
            &[(DnType::CommonName, utf8("attacker.example"))],
        );

        let store = Arc::new(
            build_root_store(Some(&cluster_ca.vv_ca_field))
                .unwrap()
                .store,
        );
        let verifier =
            SpiceCaVerifier::new(store, crypto_provider(), None, Arc::default()).unwrap();
        let err = verify(&verifier, &leaf, "attacker.example").unwrap_err();
        assert!(
            matches!(
                err,
                Error::InvalidCertificate(CertificateError::UnknownIssuer)
            ),
            "expected an unknown-issuer rejection, got {err:?}"
        );

        // The same leaf against a store that does trust its issuer is
        // accepted, so the rejection above is the trust anchor set
        // talking rather than some unrelated defect in the fixture.
        let verifier = SpiceCaVerifier::new(
            root_store(&public_ca.der),
            crypto_provider(),
            None,
            Arc::default(),
        )
        .unwrap();
        assert!(verify(&verifier, &leaf, "attacker.example").is_ok());
    }

    #[test]
    fn cluster_ca_by_ip_still_connects() {
        // The two cases the narrowing must not disturb: a cluster CA
        // and an IP address, with and without a pinned subject. The
        // unpinned one is the common Shaken Fist deployment, where no
        // `spice_server_cert_subject` is published.
        let ca = make_ca("cluster ca");
        let leaf = leaf_signed_by(&ca.key, &ca.params, &[(DnType::CommonName, utf8("hv1"))]);

        let store = Arc::new(build_root_store(Some(&ca.vv_ca_field)).unwrap().store);
        let verifier =
            SpiceCaVerifier::new(store.clone(), crypto_provider(), None, Arc::default()).unwrap();
        assert!(verify(&verifier, &leaf, "192.0.2.10").is_ok());

        let expected = parse_host_subject("CN=hv1").unwrap();
        let verifier =
            SpiceCaVerifier::new(store, crypto_provider(), Some(expected), Arc::default()).unwrap();
        assert!(verify(&verifier, &leaf, "192.0.2.10").is_ok());
    }

    // ── Trust by CA alone (ryll#359) ────────────────────────────────

    #[test]
    fn unpinned_name_mismatch_is_trust_by_ca_alone() {
        // The common Shaken Fist shape: a cluster CA, an IP address, no
        // pin. Still accepted, but recorded, and a second channel's
        // handshake leaves it recorded rather than warning again.
        let ca = make_ca("cluster ca");
        let leaf = leaf_signed_by(&ca.key, &ca.params, &[(DnType::CommonName, utf8("hv1"))]);
        let ca_alone = Arc::new(AtomicBool::new(false));
        let verifier = SpiceCaVerifier::new(
            root_store(&ca.der),
            crypto_provider(),
            None,
            ca_alone.clone(),
        )
        .unwrap();

        assert!(verify(&verifier, &leaf, "192.0.2.10").is_ok());
        assert!(ca_alone.load(Ordering::Relaxed));
        assert!(verify(&verifier, &leaf, "192.0.2.10").is_ok());
        assert!(ca_alone.load(Ordering::Relaxed));
    }

    #[test]
    fn pinned_name_mismatch_is_not_trust_by_ca_alone() {
        // The pin is the identity check, so the forgiven name is the
        // designed path, not a weakness worth a warning.
        let ca = make_ca("cluster ca");
        let leaf = leaf_signed_by(&ca.key, &ca.params, &[(DnType::CommonName, utf8("hv1"))]);
        let expected = parse_host_subject("CN=hv1").unwrap();
        let ca_alone = Arc::new(AtomicBool::new(false));
        let verifier = SpiceCaVerifier::new(
            root_store(&ca.der),
            crypto_provider(),
            Some(expected),
            ca_alone.clone(),
        )
        .unwrap();

        assert!(verify(&verifier, &leaf, "192.0.2.10").is_ok());
        assert!(!ca_alone.load(Ordering::Relaxed));
    }

    #[test]
    fn unpinned_name_match_is_not_trust_by_ca_alone() {
        // A certificate whose name matches the server was identified by
        // that name, so nothing was forgiven.
        let ca = make_ca("cluster ca");
        let leaf = leaf_with_san(&ca.key, &ca.params, "hv1.example");
        let ca_alone = Arc::new(AtomicBool::new(false));
        let verifier = SpiceCaVerifier::new(
            root_store(&ca.der),
            crypto_provider(),
            None,
            ca_alone.clone(),
        )
        .unwrap();

        assert!(verify(&verifier, &leaf, "hv1.example").is_ok());
        assert!(!ca_alone.load(Ordering::Relaxed));
    }

    #[test]
    fn rejected_certificate_is_not_trust_by_ca_alone() {
        // Only an accepted certificate can have been trusted.
        let cluster_ca = make_ca("cluster ca");
        let other_ca = make_ca("other ca");
        let leaf = leaf_signed_by(
            &other_ca.key,
            &other_ca.params,
            &[(DnType::CommonName, utf8("hv1"))],
        );
        let ca_alone = Arc::new(AtomicBool::new(false));
        let verifier = SpiceCaVerifier::new(
            root_store(&cluster_ca.der),
            crypto_provider(),
            None,
            ca_alone.clone(),
        )
        .unwrap();

        assert!(verify(&verifier, &leaf, "192.0.2.10").is_err());
        assert!(!ca_alone.load(Ordering::Relaxed));
    }

    /// Open one TLS transport to a backend presenting a CN=hv1 leaf from
    /// a cluster CA, dialled by IP, and report what the client recorded.
    async fn trusted_by_ca_alone_after_handshake(host_subject: Option<&str>) -> bool {
        install_crypto_provider();
        let ca = make_ca("cluster ca");
        let (port, backend) = tls_backend(&ca, "hv1").await;
        let client = SpiceClient::new(ConnectionConfig {
            host: "127.0.0.1".into(),
            port,
            tls_port: Some(port),
            ca_cert: Some(ca.vv_ca_field.clone()),
            host_subject: host_subject.map(str::to_string),
            ..Default::default()
        })
        .unwrap();
        assert!(!client.trusted_by_ca_alone());
        let mut stream = client.open_transport(true, port).await.unwrap();
        let mut hello = [0u8; 5];
        stream.read_exact(&mut hello).await.unwrap();
        assert!(backend.await.unwrap());
        client.trusted_by_ca_alone()
    }

    #[tokio::test]
    async fn client_reports_trust_by_ca_alone_without_a_pin() {
        assert!(trusted_by_ca_alone_after_handshake(None).await);
    }

    #[tokio::test]
    async fn client_does_not_report_trust_by_ca_alone_with_a_pin() {
        assert!(!trusted_by_ca_alone_after_handshake(Some("CN=hv1")).await);
    }

    #[test]
    fn plaintext_client_never_reports_trust_by_ca_alone() {
        let client = SpiceClient::new(ConnectionConfig {
            host: "127.0.0.1".into(),
            port: 5900,
            ..Default::default()
        })
        .unwrap();
        assert!(!client.trusted_by_ca_alone());
    }

    #[test]
    fn build_root_store_rejects_an_unusable_ca_field() {
        // What an operator hits when a `.vv` is truncated or its PEM
        // double-escaped. Neither may fall back to the public roots.

        // Input carrying no PEM at all parses cleanly to nothing, so it
        // reaches the explicit message — the string troubleshooting.md
        // sends an operator to look for.
        for empty in ["", "not a certificate at all"] {
            let err = build_root_store(Some(empty)).unwrap_err();
            assert!(
                err.to_string()
                    .contains("No certificates found in ca= field"),
                "expected the empty-ca= message for {empty:?}, got {err}"
            );
        }

        // A PEM envelope with unusable content inside fails earlier, in
        // rustls_pemfile, and carries its message instead.
        assert!(build_root_store(Some(
            "-----BEGIN CERTIFICATE-----\\nnot-base64\\n-----END CERTIFICATE-----\\n"
        ))
        .is_err());
    }

    #[test]
    fn a_ca_field_may_carry_a_bundle() {
        // Nothing stops a producer emitting a concatenated bundle, and
        // the loop already supports it; assert it rather than leaving
        // it to be discovered.
        let first = make_ca("cluster ca one");
        let second = make_ca("cluster ca two");
        let bundle = format!("{}{}", first.vv_ca_field, second.vv_ca_field);

        let anchors = build_root_store(Some(&bundle)).unwrap();
        assert_eq!(anchors.store.roots.len(), 2);
        assert!(anchors.private_pki);
    }

    // ── Which verifier a connection gets ────────────────────────────

    #[test]
    fn the_spice_verifier_is_installed_only_where_something_else_identifies_the_server() {
        // The relaxation this verifier performs is licensed entirely by
        // where it is installed, so this is the whole gate. A `ca=`
        // field or a pinned subject each supply an identity that is not
        // the hostname; with neither there is nothing but the hostname,
        // and the connection must keep the stock verifier that checks
        // it.
        let ca = make_ca("cluster ca");
        let private = build_root_store(Some(&ca.vv_ca_field)).unwrap();
        let public = build_root_store(None).unwrap();
        let pin = parse_host_subject("CN=hv1").unwrap();

        assert!(needs_spice_verifier(&private, None));
        assert!(needs_spice_verifier(&private, Some(&pin)));
        assert!(needs_spice_verifier(&public, Some(&pin)));
        assert!(!needs_spice_verifier(&public, None));
    }

    #[test]
    fn hostname_mismatch_is_fatal_with_neither_a_custom_ca_nor_a_pin() {
        // The other half of the gate: the verifier such a connection
        // does get rejects a name mismatch. Built here the way
        // `create_tls_connector` builds it — `WebPkiServerVerifier`
        // over the anchors, no relaxation anywhere — because the
        // security claim is about the composition, not about either
        // piece alone. The CA minted here stands in for a public root
        // (see `certificate_outside_the_custom_ca_is_rejected`).
        let ca = make_ca("public ca");
        let stock =
            WebPkiServerVerifier::builder_with_provider(root_store(&ca.der), crypto_provider())
                .build()
                .unwrap();
        let check = |der: &[u8], name: &str| {
            let end_entity = CertificateDer::from(der.to_vec());
            let name = ServerName::try_from(name.to_string()).unwrap();
            stock.verify_server_cert(&end_entity, &[], &name, &[], UnixTime::now())
        };
        let name_rejection = |err: &Error| {
            matches!(
                err,
                Error::InvalidCertificate(
                    CertificateError::NotValidForName
                        | CertificateError::NotValidForNameContext { .. }
                )
            )
        };

        // A certificate of the shape SPICE servers actually present — a
        // CN and no SAN at all — is refused whatever host was dialled,
        // which is precisely what `SpiceCaVerifier` forgives and what a
        // connection with nothing else to go on must not have forgiven.
        let spice_shaped =
            leaf_signed_by(&ca.key, &ca.params, &[(DnType::CommonName, utf8("hv1"))]);
        let err = check(&spice_shaped, "hv1").unwrap_err();
        assert!(
            name_rejection(&err),
            "expected a name rejection, got {err:?}"
        );

        // One that does carry a name is accepted under it and refused
        // under another, so the rejection above is the name check
        // talking rather than an unrelated defect in the fixture.
        let named = leaf_with_san(&ca.key, &ca.params, "hv1.example");
        assert!(check(&named, "hv1.example").is_ok());
        let err = check(&named, "definitely-not-the-cert.example").unwrap_err();
        assert!(
            name_rejection(&err),
            "expected a name rejection, got {err:?}"
        );
    }

    // ── SpiceClient::new ────────────────────────────────────────────

    #[test]
    fn spice_client_new_rejects_malformed_pin() {
        let config = ConnectionConfig {
            host_subject: Some("CN=".into()),
            tls_port: None,
            ..Default::default()
        };
        // SpiceClient does not derive Debug, so unwrap_err() (which
        // requires the Ok side to be Debug too) is not available here.
        let err = match SpiceClient::new(config) {
            Err(e) => e,
            Ok(_) => panic!("expected malformed host_subject to be rejected"),
        };
        assert!(
            err.to_string().contains("host_subject"),
            "error {err} does not mention host_subject"
        );

        let config = ConnectionConfig {
            host_subject: None,
            tls_port: None,
            ..Default::default()
        };
        assert!(SpiceClient::new(config).is_ok());
    }

    // ── Tunnelled connections: construction ─────────────────────────

    /// A Proxmox-shaped pseudo-hostname: an opaque, signed connect string
    /// that only the proxy understands. The colons make it neither a DNS
    /// name nor an IP address, so it can never be a TLS `ServerName`.
    const PSEUDO_HOST: &str = "pvespiceproxy:6aaf3e30:100:pve1:61000::0ce0beef";

    /// The TLS port signed into `PSEUDO_HOST`, which the CONNECT target
    /// must name.
    const PSEUDO_TLS_PORT: u16 = 61000;

    fn test_proxy(port: u16) -> HttpProxy {
        HttpProxy {
            host: "127.0.0.1".into(),
            port,
        }
    }

    /// A config for a tunnelled connection that `SpiceClient::new`
    /// accepts. Each refusal test removes one thing from it.
    fn tunnel_config(ca: &TestCa, host_subject: &str, proxy_port: u16) -> ConnectionConfig {
        ConnectionConfig {
            host: PSEUDO_HOST.into(),
            port: 0,
            tls_port: Some(PSEUDO_TLS_PORT),
            ca_cert: Some(ca.vv_ca_field.clone()),
            host_subject: Some(host_subject.into()),
            proxy: Some(test_proxy(proxy_port)),
            ..Default::default()
        }
    }

    /// `SpiceClient::new`'s error, which `unwrap_err()` cannot give us
    /// because `SpiceClient` does not derive Debug.
    fn new_err(config: ConnectionConfig) -> anyhow::Error {
        match SpiceClient::new(config) {
            Err(e) => e,
            Ok(_) => panic!("expected SpiceClient::new to refuse the config"),
        }
    }

    #[test]
    fn spice_client_new_refuses_a_tunnel_without_host_subject() {
        let ca = make_ca("cluster ca");
        let config = ConnectionConfig {
            host_subject: None,
            ..tunnel_config(&ca, "CN=hv1", 3128)
        };
        let err = new_err(config);
        assert!(
            err.to_string().contains("without a host_subject"),
            "error {err} does not name host_subject"
        );

        // The refusal comes before the TLS connector is built. With an
        // unusable ca= field, create_tls_connector would fail with its
        // own message; getting the host_subject refusal instead proves
        // the check ran first.
        let config = ConnectionConfig {
            host_subject: None,
            ca_cert: Some("not a certificate at all".into()),
            ..tunnel_config(&ca, "CN=hv1", 3128)
        };
        let err = new_err(config);
        assert!(
            err.to_string().contains("without a host_subject"),
            "error {err} does not name host_subject"
        );
    }

    #[test]
    fn spice_client_new_refuses_a_tunnel_without_tls_port() {
        let ca = make_ca("cluster ca");
        let config = ConnectionConfig {
            tls_port: None,
            ..tunnel_config(&ca, "CN=hv1", 3128)
        };
        let err = new_err(config);
        assert!(
            err.to_string().contains("without a tls_port"),
            "error {err} does not name tls_port"
        );
    }

    #[test]
    fn spice_client_new_accepts_a_pinned_tls_tunnel() {
        install_crypto_provider();
        let ca = make_ca("cluster ca");
        assert!(SpiceClient::new(tunnel_config(&ca, "CN=hv1", 3128)).is_ok());

        // A pin with no ca= field (public roots) is also enough: the pin
        // is what the refusal asks for.
        let config = ConnectionConfig {
            ca_cert: None,
            ..tunnel_config(&ca, "CN=hv1", 3128)
        };
        assert!(SpiceClient::new(config).is_ok());
    }

    // ── display_target ──────────────────────────────────────────────

    #[test]
    fn display_target_without_a_proxy_is_host_and_dialled_port() {
        let config = ConnectionConfig {
            host: "hv1.example".into(),
            port: 5900,
            ..Default::default()
        };
        assert_eq!(config.display_target(), "hv1.example:5900");

        let config = ConnectionConfig {
            tls_port: Some(5901),
            ..config
        };
        assert_eq!(config.display_target(), "hv1.example:5901");
    }

    #[test]
    fn display_target_with_a_proxy_redacts_the_target() {
        let config = ConnectionConfig {
            host: PSEUDO_HOST.into(),
            port: 0,
            tls_port: Some(PSEUDO_TLS_PORT),
            proxy: Some(HttpProxy {
                host: "pve1.example".into(),
                port: 3128,
            }),
            ..Default::default()
        };
        let shown = config.display_target();
        assert_eq!(shown, "pve1.example:3128 (tunnelled, target redacted)");
        assert!(!shown.contains("pvespiceproxy"));
    }

    // ── Transport: direct dial ──────────────────────────────────────

    /// Dial `host` with no proxy and no TLS through `open_transport`, and
    /// prove the stream reaches the listener by passing a byte across.
    async fn direct_plain_dial(listener: TcpListener, host: &str) {
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            tcp.write_all(b"x").await.unwrap();
        });

        let config = ConnectionConfig {
            host: host.into(),
            port,
            ..Default::default()
        };
        let client = SpiceClient::new(config).unwrap();
        let mut stream = client.open_transport(false, port).await.unwrap();
        assert!(matches!(stream, SpiceStream::Plain(_)));
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await.unwrap();
        assert_eq!(&byte, b"x");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn open_transport_dials_an_ipv4_host_directly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        direct_plain_dial(listener, "127.0.0.1").await;
    }

    #[tokio::test]
    async fn open_transport_dials_an_ipv6_literal_directly() {
        // A bare IPv6 literal host must dial. The formatted "host:port"
        // this replaced produced "::1:<port>", which only worked because
        // the standard library falls back to splitting at the last ':'
        // and resolving the remainder; the (host, port) tuple parses the
        // literal directly. Either way, this pins the behaviour.
        let listener = match TcpListener::bind("[::1]:0").await {
            Ok(listener) => listener,
            Err(e) => {
                eprintln!(
                    "SKIPPED open_transport_dials_an_ipv6_literal_directly: this environment has \
                     no IPv6 loopback ({e})"
                );
                return;
            }
        };
        direct_plain_dial(listener, "::1").await;
    }

    // ── Transport: through an HTTP CONNECT proxy ────────────────────

    /// A TLS server presenting a leaf with the given CN, signed by `ca`.
    /// Accepts one connection and, if the handshake completes, sends
    /// `hello`. Resolves to whether the handshake completed.
    async fn tls_backend(ca: &TestCa, cn: &str) -> (u16, tokio::task::JoinHandle<bool>) {
        let (leaf, key) =
            leaf_and_key_signed_by(&ca.key, &ca.params, &[(DnType::CommonName, utf8(cn))]);
        let config = ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(leaf)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            match acceptor.accept(tcp).await {
                Ok(mut tls) => {
                    tls.write_all(b"hello").await.unwrap();
                    tls.flush().await.unwrap();
                    true
                }
                Err(_) => false,
            }
        });
        (port, task)
    }

    /// A fake HTTP CONNECT proxy. Accepts one connection, reads the
    /// request head, answers with `response`, and, if given a backend
    /// port, splices the client to it. Resolves to the request head, so
    /// the test can check what was asked for.
    async fn fake_proxy(
        response: &'static str,
        backend_port: Option<u16>,
    ) -> (u16, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let task = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                assert_eq!(
                    client.read(&mut byte).await.unwrap(),
                    1,
                    "client closed early"
                );
                head.push(byte[0]);
            }
            client.write_all(response.as_bytes()).await.unwrap();
            if let Some(backend_port) = backend_port {
                let mut upstream = TcpStream::connect(("127.0.0.1", backend_port))
                    .await
                    .unwrap();
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
            String::from_utf8(head).unwrap()
        });
        (port, task)
    }

    /// Assert the proxy was asked to CONNECT to the pseudo-hostname on
    /// the TLS port, in both the request line and the `Host` header
    /// (Proxmox reads the latter).
    fn assert_connect_target(head: &str) {
        let target = format!("{PSEUDO_HOST}:{PSEUDO_TLS_PORT}");
        assert!(
            head.starts_with(&format!("CONNECT {target} HTTP/1.0\r\n")),
            "unexpected request line in {head:?}"
        );
        assert!(
            head.contains(&format!("\r\nHost: {target}\r\n")),
            "no Host header naming {target} in {head:?}"
        );
    }

    #[tokio::test]
    async fn open_transport_tunnels_tls_through_the_proxy_with_a_matching_pin() {
        install_crypto_provider();
        let ca = make_ca("cluster ca");
        let (backend_port, backend) = tls_backend(&ca, "hv1").await;
        let (proxy_port, proxy) = fake_proxy(
            "HTTP/1.0 200 Connection established\r\n\r\n",
            Some(backend_port),
        )
        .await;

        let client = SpiceClient::new(tunnel_config(&ca, "CN=hv1", proxy_port)).unwrap();
        let mut stream = client.open_transport(true, PSEUDO_TLS_PORT).await.unwrap();
        assert!(matches!(stream, SpiceStream::Tls(_)));

        // Bytes from the backend arrive through TLS and the tunnel.
        let mut hello = [0u8; 5];
        stream.read_exact(&mut hello).await.unwrap();
        assert_eq!(&hello, b"hello");

        assert_connect_target(&proxy.await.unwrap());
        assert!(backend.await.unwrap());
    }

    #[tokio::test]
    async fn open_transport_through_the_proxy_fails_on_a_mismatched_pin() {
        install_crypto_provider();
        let ca = make_ca("cluster ca");
        let (backend_port, backend) = tls_backend(&ca, "hv2").await;
        let (proxy_port, proxy) = fake_proxy(
            "HTTP/1.0 200 Connection established\r\n\r\n",
            Some(backend_port),
        )
        .await;

        let client = SpiceClient::new(tunnel_config(&ca, "CN=hv1", proxy_port)).unwrap();
        let err = match client.open_transport(true, PSEUDO_TLS_PORT).await {
            Err(e) => e,
            Ok(_) => panic!("expected the handshake to fail on the pinned subject"),
        };
        let rustls_err = err
            .downcast_ref::<std::io::Error>()
            .and_then(|e| e.get_ref())
            .and_then(|e| e.downcast_ref::<Error>())
            .unwrap_or_else(|| panic!("expected a rustls error, got {err:?}"));
        // What a caller sees -- kerbside's audit event keeps this whole
        // chain -- names the pin and both subjects, so the refusal can
        // be attributed without pairing it with a log line (#684).
        assert!(
            pinned_subject_rejection(rustls_err).is_some(),
            "expected a pinned-subject rejection, got {err:?}"
        );
        // `{:#}`, because that is how ryll renders a connection
        // failure for the user (`app/connection.rs`) and how the
        // session logs one; `to_string()` alone shows only the
        // outermost context.
        let shown = format!("{err:#}");
        assert!(
            shown.contains("host_subject") && shown.contains("CN=hv1"),
            "unhelpful error {shown:?}"
        );

        assert_connect_target(&proxy.await.unwrap());
        assert!(!backend.await.unwrap());
    }

    #[tokio::test]
    async fn open_transport_surfaces_a_proxy_refusal() {
        install_crypto_provider();
        let ca = make_ca("cluster ca");
        let (proxy_port, proxy) = fake_proxy(
            "HTTP/1.1 401 permission denied - invalid PVE ticket\r\n\r\n",
            None,
        )
        .await;

        let client = SpiceClient::new(tunnel_config(&ca, "CN=hv1", proxy_port)).unwrap();
        let err = match client.open_transport(true, PSEUDO_TLS_PORT).await {
            Err(e) => e,
            Ok(_) => panic!("expected the 401 to fail the connection"),
        };
        assert!(
            matches!(
                err.downcast_ref::<ConnectError>(),
                Some(ConnectError::Unauthorized(_))
            ),
            "expected ConnectError::Unauthorized, got {err:?}"
        );
        assert_connect_target(&proxy.await.unwrap());
    }

    #[tokio::test]
    async fn open_transport_never_tunnels_plaintext() {
        // `new` already refuses a tunnel without a TLS port; this is the
        // backstop in `open_transport` itself, built around `new` to
        // reach it. It must refuse before dialling anything.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let proxy_port = listener.local_addr().unwrap().port();

        let client = SpiceClient {
            config: ConnectionConfig {
                host: PSEUDO_HOST.into(),
                port: 5900,
                proxy: Some(test_proxy(proxy_port)),
                ..Default::default()
            },
            tls_connector: None,
            dial_timeout: DIAL_TIMEOUT,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            ca_alone: Arc::default(),
        };
        let err = match client.open_transport(false, 5900).await {
            Err(e) => e,
            Ok(_) => panic!("expected a plaintext tunnel to be refused"),
        };
        assert!(
            err.to_string().contains("TLS-only"),
            "unexpected error {err}"
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "the proxy was dialled"
        );
    }

    // ── Link: caller-supplied capabilities ──────────────────────────

    /// A plaintext SPICE server on `listener` that reads one link
    /// message, replies granting `granted_common`, and — only if the
    /// client goes on to authenticate — reads the ticket and accepts it.
    /// Returns the link message it received and whether auth happened.
    async fn caps_server(
        listener: TcpListener,
        granted_common: Vec<u32>,
    ) -> (crate::link::SpiceLinkMess, bool) {
        use crate::link::{
            generate_ticket_keypair, read_auth_ticket, read_link_mess, send_auth_result,
            send_link_reply,
        };
        let (tcp, _) = listener.accept().await.unwrap();
        let mut stream = SpiceStream::Plain(tcp);
        let (key, der) = generate_ticket_keypair().unwrap();
        let link_mess = read_link_mess(&mut stream).await.unwrap();
        let reply = SpiceLinkReply {
            error: SpiceError::Ok,
            pub_key: der,
            common_caps: granted_common,
            channel_caps: vec![0x0000_0005, 0x0000_0010],
        };
        send_link_reply(&mut stream, &reply).await.unwrap();
        let authed = match read_auth_ticket(&mut stream, &key).await {
            Ok(password) => {
                assert_eq!(password, "pw");
                send_auth_result(&mut stream, SpiceError::Ok).await.unwrap();
                true
            }
            Err(_) => false,
        };
        (link_mess, authed)
    }

    /// A plaintext SPICE server on `listener` that reads one link
    /// message and refuses it with `error`, offering no capabilities.
    ///
    /// The key is still a real one: the reply's key field is fixed
    /// width on the wire, so `send_link_reply` refuses to serialise a
    /// reply without one whatever the error code says.
    async fn refusing_server(listener: TcpListener, error: SpiceError) {
        use crate::link::{generate_ticket_keypair, read_link_mess, send_link_reply};
        let (tcp, _) = listener.accept().await.unwrap();
        let mut stream = SpiceStream::Plain(tcp);
        let (_key, der) = generate_ticket_keypair().unwrap();
        read_link_mess(&mut stream).await.unwrap();
        let reply = SpiceLinkReply {
            error,
            pub_key: der,
            common_caps: Vec::new(),
            channel_caps: Vec::new(),
        };
        send_link_reply(&mut stream, &reply).await.unwrap();
    }

    /// A refused link reaches the caller as a `LinkRefusal` it can
    /// downcast to, not as a message it has to match on, and the
    /// refusal that kerbside retries over TLS is its own variant
    /// (#671).
    #[tokio::test]
    async fn refused_link_is_a_typed_refusal() {
        for (code, want) in [
            (SpiceError::NeedSecured, LinkRefusal::NeedSecured),
            (
                SpiceError::PermissionDenied,
                LinkRefusal::Other(SpiceError::PermissionDenied),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(refusing_server(listener, code));

            let client = SpiceClient::new(plain_config(port)).unwrap();
            let err = match client.connect_channel(1, ChannelType::Main, 0).await {
                Err(e) => e,
                Ok(_) => panic!("a link refused with {code:?} must fail"),
            };
            assert_eq!(
                err.downcast_ref::<LinkRefusal>(),
                Some(&want),
                "{code:?} should arrive as {want:?}, got {err:?}"
            );
            server.await.unwrap();
        }
    }

    fn plain_config(port: u16) -> ConnectionConfig {
        ConnectionConfig {
            host: "127.0.0.1".into(),
            port,
            password: Some("pw".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn connect_channel_with_caps_forwards_caps_and_returns_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(caps_server(
            listener,
            vec![capabilities::DEFAULT_COMMON, 0x0000_0100],
        ));

        let common = [
            capabilities::DEFAULT_COMMON | capabilities::AUTH_SASL,
            0x0000_0002,
        ];
        let channel = [0x0000_0001, 0x8000_0000];
        let client = SpiceClient::new(plain_config(port)).unwrap();
        let (stream, reply) = client
            .connect_channel_with_caps(3, ChannelType::Display, 1, &common, &channel)
            .await
            .unwrap();
        assert!(matches!(stream, SpiceStream::Plain(_)));
        assert_eq!(reply.error, SpiceError::Ok);
        assert_eq!(
            reply.common_caps,
            vec![capabilities::DEFAULT_COMMON, 0x0000_0100]
        );
        assert_eq!(reply.channel_caps, vec![0x0000_0005, 0x0000_0010]);

        let (link_mess, authed) = server.await.unwrap();
        assert_eq!(link_mess.connection_id, 3);
        assert_eq!(link_mess.channel_type, ChannelType::Display as u8);
        assert_eq!(link_mess.channel_id, 1);
        assert_eq!(link_mess.common_caps, common.to_vec());
        assert_eq!(link_mess.channel_caps, channel.to_vec());
        assert!(authed);
    }

    /// A reply missing a capability this client depends on fails the
    /// connection before authenticating. The SASL case is a spice-server
    /// with SASL enabled, which offers AUTH_SASL in place of AUTH_SPICE and
    /// would reject the SPICE ticket mechanism.
    #[tokio::test]
    async fn connect_channel_with_caps_fails_before_auth_on_missing_server_cap() {
        let cases = [
            (
                capabilities::AUTH_SELECTION | capabilities::AUTH_SPICE,
                "MINI_HEADER",
            ),
            (
                capabilities::AUTH_SELECTION | capabilities::AUTH_SASL | capabilities::MINI_HEADER,
                "AUTH_SPICE",
            ),
        ];
        for (offered, missing) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(caps_server(listener, vec![offered]));

            let client = SpiceClient::new(plain_config(port)).unwrap();
            let err = match client
                .connect_channel_with_caps(
                    0,
                    ChannelType::Main,
                    0,
                    &[capabilities::DEFAULT_COMMON],
                    &[capabilities::DEFAULT_MAIN],
                )
                .await
            {
                Err(e) => e,
                Ok(_) => panic!("a reply without {missing} must fail the connection"),
            };
            match err.downcast_ref::<LinkError>() {
                Some(LinkError::MissingRequiredCaps {
                    set: "server",
                    missing: got,
                    ..
                }) => assert_eq!(got, &vec![missing]),
                _ => panic!("expected MissingRequiredCaps naming {missing}, got {err:?}"),
            }

            let (_link_mess, authed) = server.await.unwrap();
            assert!(
                !authed,
                "the client must not authenticate after a failed check"
            );
        }
    }

    /// Unsendable advertised caps are refused before the transport is
    /// opened: pointed at a port nothing listens on, the error is the
    /// capability refusal, not a failure to connect.
    #[tokio::test]
    async fn connect_channel_with_caps_refuses_before_dialling() {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let client = SpiceClient::new(plain_config(port)).unwrap();
        let err = match client
            .connect_channel_with_caps(0, ChannelType::Main, 0, &[capabilities::AUTH_SPICE], &[])
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("advertising without the required caps must fail"),
        };
        assert!(
            matches!(
                err.downcast_ref::<LinkError>(),
                Some(LinkError::MissingRequiredCaps {
                    set: "advertised",
                    ..
                })
            ),
            "got {err:?}"
        );
    }

    // ── Connect timeouts ────────────────────────────────────────────

    /// A server that accepts one connection and never says anything,
    /// reading and discarding until the client gives up and closes.
    async fn silent_server(listener: TcpListener) {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 1024];
        while let Ok(n) = sock.read(&mut buf).await {
            if n == 0 {
                break;
            }
        }
    }

    /// `SpiceClient::new`, with the handshake timeout shortened so a
    /// test of it does not take [`HANDSHAKE_TIMEOUT`] to run.
    fn impatient_client(config: ConnectionConfig) -> SpiceClient {
        let mut client = SpiceClient::new(config).unwrap();
        client.handshake_timeout = Duration::from_millis(200);
        client
    }

    async fn connect_main_err(client: &SpiceClient) -> anyhow::Error {
        match client.connect_channel(0, ChannelType::Main, 0).await {
            Err(e) => e,
            Ok(_) => panic!("expected the connection to fail"),
        }
    }

    /// A TLS port that accepts the connection and never answers the
    /// ClientHello fails the link, naming the stage and the target.
    #[tokio::test]
    async fn connect_channel_times_out_a_silent_tls_handshake() {
        install_crypto_provider();
        let ca = make_ca("cluster ca");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(silent_server(listener));

        let client = impatient_client(ConnectionConfig {
            host: "127.0.0.1".into(),
            tls_port: Some(port),
            ca_cert: Some(ca.vv_ca_field.clone()),
            ..Default::default()
        });
        let err = connect_main_err(&client).await;
        let message = format!("{err:#}");
        assert!(
            message.contains(&format!(
                "TLS handshake with 127.0.0.1:{port} did not complete"
            )),
            "got {message}"
        );

        drop(client);
        server.await.unwrap();
    }

    /// A plaintext port that accepts the connection and never sends a
    /// link reply fails the link rather than waiting forever.
    #[tokio::test]
    async fn connect_channel_times_out_a_silent_link_reply() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(silent_server(listener));

        let client = impatient_client(plain_config(port));
        let err = connect_main_err(&client).await;
        let message = format!("{err:#}");
        assert!(
            message.contains(&format!(
                "main: SPICE link handshake with 127.0.0.1:{port} did not complete"
            )),
            "got {message}"
        );

        drop(client);
        server.await.unwrap();
    }

    /// A refused dial says where it was dialling, so the error means
    /// something without the startup log line beside it.
    #[tokio::test]
    async fn connect_channel_refused_dial_names_the_target() {
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let client = SpiceClient::new(plain_config(port)).unwrap();
        let err = connect_main_err(&client).await;
        assert!(
            format!("{err:#}").starts_with(&format!("connecting to 127.0.0.1:{port}: ")),
            "got {err:#}"
        );
        assert!(
            err.downcast_ref::<std::io::Error>().is_some(),
            "the dial's io::Error must stay reachable, got {err:?}"
        );
    }

    #[tokio::test]
    async fn connect_channel_still_advertises_the_defaults() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(caps_server(listener, vec![capabilities::DEFAULT_COMMON]));

        let client = SpiceClient::new(plain_config(port)).unwrap();
        client
            .connect_channel(0, ChannelType::Display, 0)
            .await
            .unwrap();

        let (link_mess, authed) = server.await.unwrap();
        assert_eq!(link_mess.common_caps, vec![capabilities::DEFAULT_COMMON]);
        assert_eq!(link_mess.channel_caps, vec![capabilities::DEFAULT_DISPLAY]);
        assert!(authed);
    }
}
