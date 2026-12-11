use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Result};
use clap::{Parser, ValueEnum};
use configparser::ini::Ini;
use shakenfist_spice_protocol::constants::image_compression;
use shakenfist_spice_protocol::link::H264Offer;
use shakenfist_spice_protocol::proxy::{parse_proxy_uri, HttpProxy};
use shakenfist_spice_protocol::ConnectionConfig;
use shakenfist_spice_webrtc::{BindSelector, IceServer, UdpBindPolicy};
use tracing::warn;

// Device-shaped configuration (the value types passed into the
// channel constructors) lives in the renderer crate. The
// CLI-shaped `Args` and `Config` definitions stay here, alongside
// the path-validation helpers.
pub use shakenfist_spice_renderer::device_config::{ShareDirConfig, VirtualDiskConfig};

/// Image compression to ask spice-server for with
/// `SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION`. The variants mirror
/// `SPICE_IMAGE_COMPRESSION_*` (see `image_compression` in the protocol
/// crate); the renderer is handed the wire value, not this type.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ImageCompression {
    Off,
    AutoGlz,
    AutoLz,
    Quic,
    Glz,
    Lz,
    Lz4,
}

impl ImageCompression {
    /// The `SPICE_IMAGE_COMPRESSION_*` value sent on the wire.
    pub fn wire_value(self) -> u8 {
        match self {
            ImageCompression::Off => image_compression::OFF,
            ImageCompression::AutoGlz => image_compression::AUTO_GLZ,
            ImageCompression::AutoLz => image_compression::AUTO_LZ,
            ImageCompression::Quic => image_compression::QUIC,
            ImageCompression::Glz => image_compression::GLZ,
            ImageCompression::Lz => image_compression::LZ,
            ImageCompression::Lz4 => image_compression::LZ4,
        }
    }
}

/// How an RDP client authenticates in `--rdp` mode.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum RdpSecurityMode {
    /// TLS, with the username and password checked inside it. Every
    /// RDP client supports this.
    Tls,
    /// Network Level Authentication (CredSSP inside TLS). Clients
    /// that offer only TLS are refused.
    Nla,
}

/// Ryll - A Rust SPICE VDI client
#[derive(Parser, Debug)]
#[command(author, version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("RYLL_GIT_SHA"), ")"), about, long_about = None)]
pub struct Args {
    /// URL to fetch .vv configuration file from
    #[arg(long, group = "config_source")]
    pub url: Option<String>,

    /// Path to local .vv configuration file
    #[arg(long, group = "config_source")]
    pub file: Option<String>,

    /// Direct connection string: HOST:PORT or HOST:INSECURE_PORT:SECURE_PORT
    #[arg(long, group = "config_source")]
    pub direct: Option<String>,

    /// Read the SPICE password for --direct from <PATH>. One trailing
    /// newline is stripped, so a ticket file written by a SPICE server
    /// (such as andris's) works as-is. A .vv file carries its own
    /// password, so this is only valid with --direct.
    #[arg(long, value_name = "PATH", requires = "direct", conflicts_with_all = ["url", "file"])]
    pub password_file: Option<PathBuf>,

    /// Run in headless mode (no GUI). Mutually exclusive with
    /// --web and --rdp; the conflict is declared on those flags.
    #[arg(long, default_value_t = false)]
    pub headless: bool,

    /// Bind a Unix-domain control socket at <PATH> for external
    /// NDJSON-based session control. Valid with --headless or
    /// --web; not with the GUI. The socket is created with mode
    /// 0600 (owner read/write only). See
    /// ryll/docs/control-socket-protocol.md for the wire format.
    ///
    /// Unix-only: tokio::net::UnixListener has no equivalent on
    /// Windows; the flag is omitted from the CLI on non-Unix builds.
    #[cfg(unix)]
    #[arg(long, value_name = "PATH",
          value_parser = clap::value_parser!(PathBuf))]
    pub control_socket: Option<PathBuf>,

    /// Enable cadence mode (automatic keystroke every 2 seconds)
    #[arg(long, default_value_t = false)]
    pub cadence: bool,

    /// Enable verbose logging
    #[arg(short, long, default_value_t = false)]
    pub verbose: bool,

    /// Log intimate details (keystrokes, mouse movements)
    #[arg(long, default_value_t = false)]
    pub intimate: bool,

    /// Path to write latency measurements
    #[arg(long)]
    pub latency_file: Option<String>,

    /// Directory for protocol/display capture output (pcap + video)
    #[cfg(feature = "capture")]
    #[arg(long)]
    pub capture: Option<String>,

    /// Image compression to ask spice-server for. For diagnostics:
    /// spice-server only sends LZ4 images to a client that asks for
    /// exactly `lz4`. The default, `auto-glz`, is chosen for a measured
    /// reason; see docs/configuration.md.
    #[arg(long, value_enum, default_value_t = ImageCompression::AutoGlz)]
    pub preferred_compression: ImageCompression,

    /// Number of monitors to connect (default: 1)
    #[arg(long, default_value_t = 1)]
    pub monitors: u8,

    /// Present a RAW disk image as a USB mass storage device (repeatable)
    #[arg(long = "usb-disk")]
    pub usb_disk: Vec<String>,

    /// Present a RAW disk image as a read-only USB mass storage device (repeatable)
    #[arg(long = "usb-disk-ro")]
    pub usb_disk_ro: Vec<String>,

    /// Share a local directory with the guest via WebDAV (SPICE folder sharing)
    #[arg(long = "share-dir")]
    pub share_dir: Option<String>,

    /// Make the shared directory read-only
    #[arg(long = "share-dir-ro")]
    pub share_dir_ro: bool,

    /// Auto-write a bug report zip the first time each
    /// distinct protocol gap is seen. Capped at 50 reports
    /// per session to bound disk use.
    #[arg(long)]
    pub pedantic: bool,

    /// Directory for --pedantic-mode bug reports. Created if
    /// missing. If unset, falls back to --bug-report-dir, then
    /// to the historical default of ./ryll-pedantic-reports.
    #[arg(long)]
    pub pedantic_dir: Option<std::path::PathBuf>,

    /// Default directory for bug-report zip files (manual F12
    /// reports, pedantic reports, and auto-disconnect
    /// snapshots). Created if missing. Each flavour can be
    /// overridden individually (e.g. by --pedantic-dir). If
    /// neither this nor a flavour-specific flag is set, the
    /// per-flavour fallback applies (cwd for manual /
    /// auto-disconnect, ./ryll-pedantic-reports for pedantic).
    #[arg(long)]
    pub bug_report_dir: Option<std::path::PathBuf>,

    /// Automatically save a complete bug-report zip every N seconds
    /// into <bug-report-dir>/auto-snapshots/. Use this as a
    /// "flight-data-recorder" for intermittent issues: set it before
    /// the session, walk away, and the evidence is captured by
    /// construction even if the symptom is transient.
    ///
    /// Minimum recommended interval: 10 s (BugReport::new blocks for
    /// ~2 s sampling runtime metrics; shorter intervals cause overlapping
    /// samples which is harmless but wasteful). Values below 10 s log
    /// a warning at startup.
    ///
    /// 0 is rejected at parse time: `tokio::time::interval` panics on a
    /// zero period, so accepting it would turn a typo into a crash
    /// several seconds into the session.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub auto_snapshot_interval: Option<u64>,

    /// Maximum number of auto-snapshot zips to keep on disk
    /// (default: 20). Oldest zips are pruned when the cap is
    /// exceeded. Only meaningful when --auto-snapshot-interval is set.
    #[arg(long)]
    pub auto_snapshot_cap: Option<usize>,

    /// Diagnostic flag for a hang investigation. When set, ryll's
    /// per-connection tokio runtime is built with
    /// `Builder::new_current_thread()` instead of the default
    /// multi-threaded `Runtime::new()`. Disambiguates a real blocking
    /// call (would still hang) from a multi-threaded scheduler / Waker
    /// registration bug (would not hang). Will be removed once that
    /// investigation is closed.
    #[arg(long)]
    pub debug_single_thread_runtime: bool,

    /// Enable paste-as-keystrokes fallback for guests without vdagent
    #[arg(long)]
    pub enable_paste_as_keystrokes: bool,

    /// String to type as keystrokes in headless mode (implies --enable-paste-as-keystrokes).
    /// Only headless mode types it, so it is refused without --headless rather
    /// than accepted and ignored. The conflicts are spelled out because clap
    /// waives a `requires` when a flag that conflicts with the required one is
    /// present, which would let `--web --paste-text` through.
    #[arg(long = "paste-text", requires = "headless", conflicts_with_all = ["web", "rdp"])]
    pub paste_text: Option<String>,

    /// Inter-character delay for paste-as-keystrokes in milliseconds
    #[arg(long = "paste-char-delay-ms", default_value_t = 16)]
    pub paste_char_delay_ms: u32,

    /// Start with "obey guest size hints" turned off so the
    /// window does not auto-fit when the guest changes
    /// resolution. Equivalent to opening the hamburger menu
    /// and unchecking the checkbox after launch.
    #[arg(long, default_value_t = false)]
    pub no_obey_guest_size: bool,

    /// Run as a SPICE → browser transcoder. Listens on an
    /// ephemeral HTTP port, prints a URL with a per-launch
    /// random token, and serves a browser shell that consumes
    /// the SPICE display via WebRTC. Mutually exclusive with
    /// --headless and the GUI default.
    #[arg(long, conflicts_with = "headless")]
    pub web: bool,

    /// Bind address for --web mode (default 127.0.0.1).
    #[arg(long, default_value = "127.0.0.1")]
    pub web_host: String,

    /// Listen port for --web mode (default ephemeral).
    #[arg(long, default_value_t = 0u16)]
    pub web_port: u16,

    /// PEM-encoded TLS certificate chain for --web mode. If
    /// supplied, --web-tls-key is also required and the web
    /// frontend serves over HTTPS instead of plain HTTP.
    #[arg(long, requires = "web_tls_key")]
    pub web_tls_cert: Option<PathBuf>,

    /// PEM-encoded TLS private key for --web mode. Required if
    /// --web-tls-cert is supplied.
    #[arg(long, requires = "web_tls_cert")]
    pub web_tls_key: Option<PathBuf>,

    /// Local address or interface name to bind the WebRTC media
    /// (UDP) sockets to in --web mode. Repeatable. Defaults to
    /// every interface address that is not loopback, unspecified
    /// or IPv6 link-local. Naming an address explicitly overrides
    /// that default, which is how a loopback-only host is served:
    /// --web-media-addr 127.0.0.1. Note this is not --web-host,
    /// which binds only the HTTP listener.
    #[arg(long = "web-media-addr", value_name = "ADDR|IFACE")]
    pub web_media_addr: Vec<String>,

    /// UDP port for the WebRTC media sockets in --web mode.
    /// Defaults to 0, an ephemeral port per bound address. Pin it
    /// so a firewall rule can name one port instead of the whole
    /// ephemeral range; the pinned port applies to every bound
    /// address, and a port already in use is a hard error rather
    /// than a silent fallback.
    #[arg(long, default_value_t = 0u16)]
    pub web_media_port: u16,

    /// STUN or TURN server URL for --web mode, as
    /// stun:host:port or turn:host:port. Repeatable. Empty by
    /// default: ryll assumes browser and host share a LAN, so ICE
    /// host candidates are usually enough.
    #[arg(long = "web-ice-server", value_name = "URL")]
    pub web_ice_server: Vec<String>,

    /// Username for the TURN servers given with --web-ice-server. A
    /// turn: or turns: URL cannot be used without one, and needs a
    /// credential as well.
    #[arg(long = "web-turn-user", value_name = "USERNAME")]
    pub web_turn_user: Option<String>,

    /// Credential (password or token) for the TURN servers given with
    /// --web-ice-server. Visible to other users of this host in the
    /// process list, so prefer --web-turn-credential-file.
    #[arg(
        long = "web-turn-credential",
        value_name = "CREDENTIAL",
        requires = "web_turn_user"
    )]
    pub web_turn_credential: Option<String>,

    /// Read the TURN credential from <PATH>, so it is not in this
    /// host's process list. One trailing newline is stripped, as for
    /// --password-file.
    #[arg(
        long = "web-turn-credential-file",
        value_name = "PATH",
        requires = "web_turn_user",
        conflicts_with = "web_turn_credential"
    )]
    pub web_turn_credential_file: Option<PathBuf>,

    /// Serve the SPICE session to stock RDP clients. Listens on
    /// port 3389, or an ephemeral port if 3389 is in use, and prints
    /// the address, the username, a per-launch random password (only
    /// when it generated one) and the fingerprint of a per-launch
    /// self-signed certificate.
    /// Clients authenticate with TLS unless --rdp-security says
    /// otherwise. A reachability fallback for users with no SPICE
    /// client: --usb-disk and --share-dir still reach the guest, but
    /// the RDP client cannot offer its own devices or folders. Only
    /// FreeRDP has been tested; see docs/rdp-frontend.md. Mutually
    /// exclusive with --web, --headless and the GUI default. Needs a
    /// ryll built with the `rdp` feature.
    #[arg(long, conflicts_with_all = ["web", "headless"])]
    pub rdp: bool,

    /// Bind address for --rdp mode (default 127.0.0.1).
    #[arg(long, default_value = "127.0.0.1")]
    pub rdp_host: IpAddr,

    /// Listen port for --rdp mode (default 3389, or an ephemeral
    /// port if 3389 is in use). A port given here is used or the
    /// launch fails; 0 asks for an ephemeral port.
    #[arg(long)]
    pub rdp_port: Option<u16>,

    /// Username RDP clients log in with in --rdp mode (default
    /// ryll).
    #[arg(long, default_value = "ryll")]
    pub rdp_user: String,

    /// Password RDP clients log in with in --rdp mode. Defaults to
    /// a random password generated and printed at each launch; a
    /// password given here is not printed. Visible to other users of
    /// this host in the process list, so prefer the generated one on
    /// a shared machine, or --rdp-password-file for a service.
    #[arg(long)]
    pub rdp_password: Option<String>,

    /// Read the password RDP clients log in with from <PATH>, so it
    /// is not in this host's process list. One trailing newline is
    /// stripped, as for --password-file. Only valid with --rdp, and
    /// not with --rdp-password.
    #[arg(
        long,
        value_name = "PATH",
        requires = "rdp",
        conflicts_with = "rdp_password"
    )]
    pub rdp_password_file: Option<PathBuf>,

    /// How RDP clients authenticate in --rdp mode (default tls).
    #[arg(long, value_enum, default_value_t = RdpSecurityMode::Tls)]
    pub rdp_security: RdpSecurityMode,

    /// PEM-encoded TLS certificate chain for --rdp mode. If
    /// supplied, --rdp-tls-key is also required and clients are
    /// shown this certificate instead of a self-signed one
    /// generated at launch.
    #[arg(long, requires = "rdp_tls_key")]
    pub rdp_tls_cert: Option<PathBuf>,

    /// PEM-encoded TLS private key for --rdp mode. Required if
    /// --rdp-tls-cert is supplied.
    #[arg(long, requires = "rdp_tls_cert")]
    pub rdp_tls_key: Option<PathBuf>,

    /// Maximum total bytes for the SPICE display image cache,
    /// in MiB. Defaults to 256. The cache holds decoded RGBA
    /// for images the server flagged with CACHE_ME; without a
    /// cap, video workloads can consume gigabytes (see
    /// session-002g).
    ///
    /// 0 is rejected at parse time: the byte-bounded LRU behind the
    /// cache asserts a non-zero capacity, so a zero here would abort
    /// during connection setup rather than report a bad argument.
    #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u64).range(1..))]
    pub image_cache_cap_mib: u64,

    /// Maximum total bytes for the shared SPICE GLZ dictionary, in MiB.
    /// Defaults to 256. The dictionary holds decoded RGBA for GLZ
    /// images so cross-frame references resolve; without a cap,
    /// full-screen ZlibGlzRgb workloads observed in sessions 003a /
    /// 004d-g consumed gigabytes (~30 MiB/s of growth).
    ///
    /// 0 is rejected at parse time, for the same reason as
    /// `--image-cache-cap-mib`.
    #[arg(long, default_value_t = 256, value_parser = clap::value_parser!(u64).range(1..))]
    pub glz_dictionary_cap_mib: u64,

    /// Experimental: prefer H.264 video streams, asking for H.264
    /// ahead of MJPEG. By default ryll asks for MJPEG first, because
    /// H.264 from spice-server does not decode yet
    /// (shakenfist/ryll#398), so with this flag its video regions go
    /// black or stale. For work on #398; see
    /// docs/libvirt-spice-recommendations.md.
    #[arg(long, default_value_t = false, conflicts_with = "no_h264")]
    pub experimental_h264: bool,

    /// Do not offer H.264 video streams: leave out the display
    /// channel's H.264 capability and ask only for MJPEG. A server
    /// that encodes only H.264 then sends no video streams. An escape
    /// hatch for a server whose H.264 does not decode.
    #[arg(long, default_value_t = false)]
    pub no_h264: bool,
}

impl Args {
    /// How the display channel offers H.264, from `--experimental-h264`
    /// and `--no-h264`, which clap does not allow together.
    pub fn h264_offer(&self) -> H264Offer {
        if self.no_h264 {
            H264Offer::Off
        } else if self.experimental_h264 {
            H264Offer::Preferred
        } else {
            H264Offer::AfterMjpeg
        }
    }
}

/// The WebRTC media socket binding policy `--web-media-addr` and
/// `--web-media-port` describe.
///
/// Called once at startup so a malformed or unusable address fails
/// the launch, rather than surfacing at the first viewer's
/// `POST /offer` — the policy itself is re-resolved per bridge, so
/// this is the only chance to reject bad input early.
///
/// Anything that does not parse as an `IpAddr` is taken to be an
/// interface name, which is what lets `--web-media-addr eth0` work
/// without a second flag. That fallback is narrowed by
/// [`reject_malformed_address`] first, because the interesting
/// failure is not an interface name that looks like an address —
/// there is no such thing — but an address that Rust's parser
/// rejects and which would otherwise be silently demoted to a name.
pub fn web_media_bind_policy(args: &Args) -> Result<UdpBindPolicy> {
    let mut selectors = Vec::with_capacity(args.web_media_addr.len());
    for value in &args.web_media_addr {
        selectors.push(match value.parse::<IpAddr>() {
            Ok(ip) => BindSelector::Addr(ip),
            Err(_) => {
                // Safe to name one flag here, unlike the whole-policy
                // check below: this only ever inspects a
                // `--web-media-addr` value.
                reject_malformed_address(value).map_err(|e| anyhow!("--web-media-addr: {}", e))?;
                BindSelector::Interface(value.clone())
            }
        });
    }
    let policy = UdpBindPolicy {
        selectors,
        port: args.web_media_port,
    };
    // Name the flag family rather than one flag: `validate` checks
    // the whole policy, and today only the selectors can fail — but a
    // port check added later would arrive here wearing
    // `--web-media-addr` if this named that flag directly.
    policy.validate().map_err(|e| {
        anyhow!(
            "web media binding (`--web-media-addr` / `--web-media-port`): {}",
            e
        )
    })?;
    Ok(policy)
}

/// Reject `--control-socket` in GUI mode.
///
/// The socket is valid with `--headless`, `--web` or `--rdp`, all of
/// which run a session with no host window and can host the server.
/// The GUI cannot: it owns input and the surface itself, and a second
/// driver injecting events behind its back has no defined meaning.
///
/// Expressed here rather than as a clap `requires`, because clap
/// cannot say "one of these flags" and the error it produces for a
/// single `requires` names the wrong flag.
#[cfg(unix)]
pub fn validate_control_socket(args: &Args) -> Result<()> {
    if args.control_socket.is_some() && !args.headless && !args.web && !args.rdp {
        bail!(
            "--control-socket needs a session with no host window: pass --headless, \
             --web or --rdp as well. It is not available in GUI mode, where the window \
             owns input and the surface."
        );
    }
    Ok(())
}

/// Reject a `--web-media-addr` value that is a failed *address*
/// rather than an interface name.
///
/// The address-or-interface fallback is ambiguous in exactly one
/// direction. No interface name parses as an IP literal, so a
/// successful parse is never a misread name — but an address the
/// parser rejects becomes an interface name that will never match,
/// and the operator gets "no interface named ..." for something that
/// is visibly an address.
///
/// The zone-scoped case is the one the docs actively steer people
/// into: `bind_addrs` and `docs/configuration.md` both explain that a
/// zoneless `fe80::/10` address is refused *because* it has no zone
/// id, so `fe80::1%eth0` is the natural next thing to try. Rust's
/// `Ipv6Addr` has no scope-id support, so it does not parse.
///
/// A single colon is left alone: `eth0:0` is a legitimate IPv4 alias
/// interface label, and `getifaddrs` reports it as the interface
/// name.
fn reject_malformed_address(value: &str) -> Result<()> {
    if value.contains('%') {
        bail!(
            "`{value}` cannot be used as a media bind address: a zone-scoped IPv6 literal \
             cannot be carried by a socket address or an ICE candidate, which is why the \
             zoneless form is refused too. Name the interface instead — `--web-media-addr \
             eth0` binds the addresses on that link"
        );
    }
    if value.matches(':').count() > 1 {
        bail!(
            "`{value}` is not a valid IPv6 address and cannot be an interface name either. \
             Pass an address literal, or an interface name such as `--web-media-addr eth0`"
        );
    }
    // The dot is what makes it an attempted address rather than a
    // name: a bare number is a legal interface name on Linux, so
    // `--web-media-addr 123` has to stay a name.
    if value.contains('.') && value.chars().all(|c| c.is_ascii_digit() || c == '.') {
        bail!(
            "`{value}` is not a valid IPv4 address and cannot be an interface name either. \
             Pass an address literal, or an interface name such as `--web-media-addr eth0`"
        );
    }
    Ok(())
}

/// The STUN and TURN URLs `--web-ice-server` supplies, checked for
/// the one thing that can be checked without a network.
///
/// The sibling address flags fail at launch on bad input, and this
/// one needs it more, not less: an operator only reaches for
/// `--web-ice-server` on a deployment where host candidates already
/// do not work, so a URL that is quietly useless is indistinguishable
/// from "WebRTC is broken". Reachability is not checked — a STUN
/// server that is down now may be up when a viewer arrives, the same
/// reasoning that keeps interface names out of `validate`.
pub fn web_ice_servers(args: &Args) -> Result<Vec<IceServer>> {
    const SCHEMES: [&str; 4] = ["stun:", "stuns:", "turn:", "turns:"];
    let credential = match (&args.web_turn_credential, &args.web_turn_credential_file) {
        // clap's `conflicts_with` refuses both at once, and `requires`
        // refuses either without a username.
        (Some(credential), _) => Some(credential.clone()),
        (None, Some(path)) => Some(read_password_file("--web-turn-credential-file", path)?),
        (None, None) => None,
    };
    let username = args.web_turn_user.clone();
    if username.is_some() && credential.is_none() {
        bail!(
            "--web-turn-user needs a credential as well: give \
             --web-turn-credential-file (preferred, since a credential on the command \
             line is readable from this host's process list) or --web-turn-credential"
        );
    }

    let mut servers = Vec::with_capacity(args.web_ice_server.len());
    let mut turn_seen = false;
    for url in &args.web_ice_server {
        let Some(scheme) = SCHEMES.iter().find(|s| url.starts_with(*s)) else {
            bail!(
                "--web-ice-server: `{url}` has no usable scheme — a STUN or TURN URL must \
                 start with `stun:`, `stuns:`, `turn:` or `turns:` (RFC 7064, RFC 7065), as \
                 in `stun:stun.example.com:3478`"
            );
        };
        if url[scheme.len()..].is_empty() {
            bail!("--web-ice-server: `{url}` names no host after `{scheme}`");
        }

        let is_turn = *scheme == "turn:" || *scheme == "turns:";
        turn_seen |= is_turn;
        if is_turn && credential.is_none() {
            // Refused here rather than at the first viewer: webrtc-rs
            // rejects a TURN URL with no credentials
            // (`ErrNoTurnCredentials`, the W3C rule at
            // <https://www.w3.org/TR/webrtc/#set-the-configuration>
            // step 11.3.2) while configuring the peer connection, which
            // fails every `POST /offer` -- including the STUN servers
            // that would otherwise have worked.
            bail!(
                "--web-ice-server: `{url}` is a TURN URL, which cannot be used without \
                 credentials — give --web-turn-user and --web-turn-credential-file. \
                 There is no anonymous TURN: a TURN URL with no credentials fails every \
                 WebRTC offer, not just that server"
            );
        }

        servers.push(if is_turn {
            IceServer {
                url: url.clone(),
                username: username.clone().unwrap_or_default(),
                credential: credential.clone().unwrap_or_default(),
            }
        } else {
            // STUN takes no credentials, and webrtc-rs ignores any set
            // on a stun: URL, so saying so here keeps the two in step.
            IceServer::stun(url.clone())
        });
    }

    if username.is_some() && !turn_seen {
        bail!(
            "--web-turn-user was given with no TURN server to use it on: add a \
             `turn:` or `turns:` URL with --web-ice-server, or drop the credential flags"
        );
    }

    Ok(servers)
}

/// The password `--rdp` clients log in with, when the operator chose
/// one: from `--rdp-password`, or read from `--rdp-password-file`.
///
/// `None` means neither flag was given, and the caller generates one
/// per launch. The distinction is the caller's to act on and is
/// deliberately not collapsed here: a generated password has to be
/// printed, because nobody else knows it, and a chosen one must not
/// be, because printing it puts it in the journal of every service
/// that runs ryll with `StandardOutput=journal`.
///
/// Resolved at startup, like the other flags validated in this
/// module, so an unreadable or empty password file fails the launch
/// rather than the first login attempt. Generation stays with the
/// caller because `generate_password` lives behind the `rdp` feature.
#[cfg(feature = "rdp")]
pub fn rdp_password(args: &Args) -> Result<Option<String>> {
    match (&args.rdp_password, &args.rdp_password_file) {
        // clap's `conflicts_with` refuses both at once.
        (Some(password), _) => Ok(Some(password.clone())),
        (None, Some(path)) => Ok(Some(read_password_file("--rdp-password-file", path)?)),
        (None, None) => Ok(None),
    }
}

/// SPICE connection configuration
#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub tls_port: Option<u16>,
    pub password: Option<String>,
    pub ca_cert: Option<String>,
    #[allow(dead_code)]
    pub host_subject: Option<String>,
    /// HTTP proxy to tunnel the connection through, from a `.vv`
    /// file's `proxy=` key (Proxmox VE's `spiceproxy`). `None` for
    /// `--direct` and for a `.vv` with no `proxy` key, in which case
    /// the connection dials `host` directly, as before this field
    /// existed. See [`ConnectionConfig::proxy`] for what setting it
    /// requires (`tls_port` and `host_subject`).
    pub proxy: Option<HttpProxy>,
    /// True when the .vv file set `delete-this-file=1`. ryll
    /// treats this as "the ticket is single-use" — auto-reconnect
    /// skips Pending entirely and shows the `OneShotConsumed`
    /// modal, since the previous link consumed the ticket. The
    /// non-spec interpretation is documented in
    /// `kerbside-wt-docs/docs/spice/console-vv-extensions.md`.
    pub ticket_is_single_use: bool,
    /// Optional ticket expiry timestamp (`ticket-valid-until` —
    /// ryll-specific extension key, unix seconds). When the
    /// current time has passed this point, auto-reconnect is
    /// disabled regardless of the 3-attempt budget — the ticket
    /// is dead from the server's point of view, so retrying
    /// only produces failed attempts. `None` if absent or
    /// malformed in the .vv file.
    pub ticket_valid_until: Option<SystemTime>,
}

impl From<&Config> for ConnectionConfig {
    fn from(c: &Config) -> Self {
        ConnectionConfig {
            host: c.host.clone(),
            port: c.port,
            tls_port: c.tls_port,
            password: c.password.clone(),
            ca_cert: c.ca_cert.clone(),
            host_subject: c.host_subject.clone(),
            proxy: c.proxy.clone(),
        }
    }
}

/// Filter out configparser's literal "None" string for absent values
fn filter_none(s: String) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(s)
    }
}

/// Parse an optional u16 from an INI field, treating empty/"None" as absent
fn parse_optional_u16(ini: &Ini, section: &str, key: &str) -> Result<Option<u16>> {
    match ini.get(section, key).and_then(filter_none) {
        Some(s) => {
            let val: u16 = s
                .trim()
                .parse()
                .map_err(|e| anyhow!("Invalid {} '{}': {}", key, s, e))?;
            Ok(Some(val))
        }
        None => Ok(None),
    }
}

impl Config {
    /// Create configuration from command line arguments.
    ///
    /// `--web` requires a real connection source (`--url` /
    /// `--file` / `--direct`) like every other mode, because
    /// `run_web` spawns `run_connection` rather than serving a
    /// placeholder backend.
    pub fn from_args(args: &Args) -> Result<Self> {
        if let Some(url) = &args.url {
            Self::from_url(url)
        } else if let Some(file) = &args.file {
            Self::from_vv_file(file)
        } else if let Some(direct) = &args.direct {
            let mut config = Self::from_direct(direct)?;
            if let Some(path) = &args.password_file {
                config.password = Some(read_password_file("--password-file", path)?);
            }
            Ok(config)
        } else {
            Err(anyhow!("Must specify one of --url, --file, or --direct"))
        }
    }

    /// Fetch and parse .vv file from URL
    fn from_url(url: &str) -> Result<Self> {
        // Use blocking reqwest for simplicity during startup
        let response = reqwest::blocking::get(url)?;
        let content = response.text()?;
        Self::parse_vv_content(&content)
    }

    /// Parse local .vv file, then remove it if it set
    /// `delete-this-file=1`.
    ///
    /// The removal matches remote-viewer: the file is deleted as
    /// soon as it has been read, whether or not the connection
    /// that follows succeeds, because the ticket inside it is
    /// single-use and the file is a credential left lying in the
    /// downloads directory. A file that fails to parse is kept so
    /// the user can see what was wrong with it. A failed removal
    /// is logged and does not stop the connection.
    fn from_vv_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let content = fs::read_to_string(path)?;
        let config = Self::parse_vv_content(&content)?;
        if config.ticket_is_single_use {
            if let Err(e) = fs::remove_file(path) {
                warn!(
                    ".vv: delete-this-file=1 but removing {} failed: {}",
                    path.display(),
                    e
                );
            }
        }
        Ok(config)
    }

    /// Parse direct connection string
    fn from_direct(direct: &str) -> Result<Self> {
        let parts: Vec<&str> = direct.split(':').collect();

        match parts.len() {
            2 => {
                let host = parts[0].to_string();
                let port: u16 = parts[1].parse()?;
                Ok(Config {
                    host,
                    port,
                    tls_port: None,
                    password: None,
                    ca_cert: None,
                    host_subject: None,
                    // --direct never carries a proxy: it names a host
                    // and port to dial directly, with no `.vv` for a
                    // `proxy=` key to come from.
                    proxy: None,
                    ticket_is_single_use: false,
                    ticket_valid_until: None,
                })
            }
            3 => {
                let host = parts[0].to_string();
                let port: u16 = parts[1].parse()?;
                let tls_port: u16 = parts[2].parse()?;
                Ok(Config {
                    host,
                    port,
                    tls_port: Some(tls_port),
                    password: None,
                    ca_cert: None,
                    host_subject: None,
                    proxy: None,
                    ticket_is_single_use: false,
                    ticket_valid_until: None,
                })
            }
            _ => Err(anyhow!(
                "Invalid direct connection string. Expected HOST:PORT or HOST:PORT:TLS_PORT"
            )),
        }
    }

    /// Parse .vv file content (INI format)
    fn parse_vv_content(content: &str) -> Result<Self> {
        let mut ini = Ini::new();
        ini.read(content.to_string())
            .map_err(|e| anyhow!("Failed to parse .vv file: {}", e))?;

        let section = "virt-viewer";

        let host = ini
            .get(section, "host")
            .and_then(filter_none)
            .ok_or_else(|| anyhow!("Missing 'host' in .vv file"))?;

        let port = parse_optional_u16(&ini, section, "port")?;
        let tls_port = parse_optional_u16(&ini, section, "tls-port")?;

        if port.is_none() && tls_port.is_none() {
            return Err(anyhow!("Must specify 'port' or 'tls-port' in .vv file"));
        }

        let password = ini.get(section, "password").and_then(filter_none);
        let ca_cert = ini.get(section, "ca").and_then(filter_none);
        let host_subject = ini.get(section, "host-subject").and_then(filter_none);

        // `proxy=<uri>` -> an HTTP CONNECT proxy to tunnel through, as
        // Proxmox VE's `.vv` files carry (spice-gtk reads the same
        // key). Parsed at this boundary, so a malformed value fails
        // the .vv load and never reaches a dial. The error names the
        // key, matching `parse_optional_u16` above, and quotes the
        // value unless it could hold credentials. That is decided from
        // the value, not the error variant, so no future variant can
        // echo a `user:pass@` into stderr, logs or bug reports.
        let proxy = match ini.get(section, "proxy").and_then(filter_none) {
            Some(s) => Some(parse_proxy_uri(&s).map_err(|e| {
                if s.contains('@') {
                    anyhow!("Invalid proxy: {}", e)
                } else {
                    anyhow!("Invalid proxy '{}': {}", s, e)
                }
            })?),
            None => None,
        };

        // `delete-this-file=1` → single-use ticket. Standard
        // virt-viewer key; ryll layers an extra interpretation
        // documented in console-vv-extensions.md. Any value
        // other than "1" (including absence) leaves
        // `ticket_is_single_use = false`.
        let ticket_is_single_use = ini
            .get(section, "delete-this-file")
            .and_then(filter_none)
            .map(|s| s.trim() == "1")
            .unwrap_or(false);

        // `ticket-valid-until=<unix-ts>` → ryll-specific
        // extension key. Malformed values do not fail the parse;
        // we log a warning and treat the field as absent.
        let ticket_valid_until = parse_ticket_valid_until(&ini, section);

        Ok(Config {
            host,
            port: port.unwrap_or(0),
            tls_port,
            password,
            ca_cert,
            host_subject,
            proxy,
            ticket_is_single_use,
            ticket_valid_until,
        })
    }
}

/// Parse the `ticket-valid-until` extension key from the .vv
/// file. Absent → `None`; malformed → log a warn and yield
/// `None` (do not propagate the error — connect should still
/// succeed even if the optional expiry hint cannot be parsed).
///
/// Hardening (pre-push audit, wave 2d / F1 + F2):
///
/// - **Overflow-safe arithmetic.** A near-`u64::MAX` value
///   would overflow the i64-backed `SystemTime` and panic on
///   the `+` operator. `checked_add` returns `None`, which we
///   treat as a parse failure.
///
/// - **Reject past timestamps at parse time.** A hostile or
///   buggy `.vv` with `ticket-valid-until=0` (or any value
///   already in the past) would short-circuit every disconnect
///   into the `Modal(TicketExpired)` variant on first
///   disconnect, even though the actual server-side ticket may
///   be perfectly valid. Treat already-past expiries the same
///   as malformed: log a warn and yield `None` so the session
///   proceeds normally.
fn parse_ticket_valid_until(ini: &Ini, section: &str) -> Option<SystemTime> {
    let raw = ini
        .get(section, "ticket-valid-until")
        .and_then(filter_none)?;
    let secs = match raw.trim().parse::<u64>() {
        Ok(s) => s,
        Err(e) => {
            warn!(
                ".vv: ticket-valid-until='{}' is not a valid unix timestamp: {}; ignoring",
                raw, e
            );
            return None;
        }
    };
    let expiry = match UNIX_EPOCH.checked_add(Duration::from_secs(secs)) {
        Some(t) => t,
        None => {
            warn!(
                ".vv: ticket-valid-until='{}' overflows SystemTime; ignoring",
                raw
            );
            return None;
        }
    };
    let now = SystemTime::now();
    if expiry <= now {
        warn!(
            ".vv: ticket-valid-until='{}' is already in the past at parse time; \
             ignoring (would otherwise short-circuit every disconnect to a \
             ticket-expired modal)",
            raw
        );
        return None;
    }
    Some(expiry)
}

/// Collect virtual disk configs from CLI args and validate paths.
pub fn parse_virtual_disks(args: &Args) -> Result<Vec<VirtualDiskConfig>> {
    let mut disks = Vec::new();

    for path_str in &args.usb_disk {
        let path = PathBuf::from(path_str);
        validate_disk_path(&path)?;
        disks.push(VirtualDiskConfig {
            path,
            read_only: false,
        });
    }

    for path_str in &args.usb_disk_ro {
        let path = PathBuf::from(path_str);
        validate_disk_path(&path)?;
        disks.push(VirtualDiskConfig {
            path,
            read_only: true,
        });
    }

    if disks.len() > 1 {
        tracing::warn!(
            "Multiple USB disks specified; only the first will be connected \
             (one device per usbredir channel)"
        );
    }

    Ok(disks)
}

/// Parse shared directory config from CLI args, validating the path.
pub fn parse_share_dir(args: &Args) -> Result<Option<ShareDirConfig>> {
    match &args.share_dir {
        Some(path_str) => {
            let path = PathBuf::from(path_str);
            if !path.exists() {
                return Err(anyhow!("Shared directory not found: {}", path.display()));
            }
            if !path.is_dir() {
                return Err(anyhow!(
                    "Shared path is not a directory: {}",
                    path.display()
                ));
            }
            Ok(Some(ShareDirConfig {
                path,
                read_only: args.share_dir_ro,
            }))
        }
        None => Ok(None),
    }
}

fn validate_disk_path(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(anyhow!("USB disk image not found: {}", path.display()));
    }
    let metadata = fs::metadata(path)?;
    if metadata.len() < 512 {
        return Err(anyhow!(
            "USB disk image too small ({} bytes, minimum 512): {}",
            metadata.len(),
            path.display()
        ));
    }
    if metadata.len() % 512 != 0 {
        tracing::warn!(
            "USB disk image {} is {} bytes (not a multiple of 512), {} bytes will be inaccessible",
            path.display(),
            metadata.len(),
            metadata.len() % 512,
        );
    }
    Ok(())
}

/// Read a password from `path` for `flag`, which is
/// `--password-file` or `--rdp-password-file`.
///
/// One trailing line ending (`\n` or `\r\n`) is stripped, so a
/// ticket file written with `echo` or by a SPICE server works as-is;
/// any other whitespace is part of the password. An empty password is
/// refused, because it almost always means the wrong file. Errors name
/// the flag and the path but never echo the file's contents.
///
/// `flag` is passed in rather than hardcoded because both password
/// flags read a file the same way, and an error that names the wrong
/// flag sends the reader to the wrong line of their unit file.
fn read_password_file(flag: &str, path: &Path) -> Result<String> {
    let content =
        fs::read_to_string(path).map_err(|e| anyhow!("{flag} {}: {}", path.display(), e))?;
    let password = content
        .strip_suffix('\n')
        .map(|s| s.strip_suffix('\r').unwrap_or(s))
        .unwrap_or(&content);
    if password.is_empty() {
        bail!("{flag} {}: the file is empty", path.display());
    }
    Ok(password.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // H.264 is offered by default, after MJPEG (ryll#398).
    #[test]
    fn h264_is_offered_after_mjpeg_by_default() {
        let args = Args::parse_from(["ryll", "--direct", "host:5900"]);
        assert_eq!(args.h264_offer(), H264Offer::AfterMjpeg);
    }

    #[test]
    fn experimental_h264_prefers_it() {
        let args = Args::parse_from(["ryll", "--direct", "host:5900", "--experimental-h264"]);
        assert_eq!(args.h264_offer(), H264Offer::Preferred);
    }

    #[test]
    fn no_h264_turns_it_off() {
        let args = Args::parse_from(["ryll", "--direct", "host:5900", "--no-h264"]);
        assert_eq!(args.h264_offer(), H264Offer::Off);
    }

    // Preferring H.264 and refusing it contradict each other.
    #[test]
    fn experimental_h264_and_no_h264_conflict() {
        let err = Args::try_parse_from([
            "ryll",
            "--direct",
            "host:5900",
            "--experimental-h264",
            "--no-h264",
        ])
        .expect_err("the two H.264 flags conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    // The "obey guest size hints" toggle defaults to ON;
    // --no-obey-guest-size flips it OFF. main.rs inverts
    // the flag (`obey_guest_size = !args.no_obey_guest_size`),
    // so anchor the bool semantics here at the parse layer
    // and let the inversion stay implicit.
    #[test]
    fn no_obey_guest_size_default_is_false() {
        let args = Args::parse_from(["ryll", "--direct", "host:5900"]);
        assert!(!args.no_obey_guest_size);
    }

    #[test]
    fn no_obey_guest_size_flag_sets_true() {
        let args = Args::parse_from(["ryll", "--direct", "host:5900", "--no-obey-guest-size"]);
        assert!(args.no_obey_guest_size);
    }

    #[test]
    fn preferred_compression_defaults_to_auto_glz() {
        let args = Args::parse_from(["ryll", "--direct", "host:5900"]);
        assert_eq!(args.preferred_compression, ImageCompression::AutoGlz);
        assert_eq!(args.preferred_compression.wire_value(), 2);
    }

    #[test]
    fn preferred_compression_parses_every_mode() {
        for (name, wire) in [
            ("off", 1),
            ("auto-glz", 2),
            ("auto-lz", 3),
            ("quic", 4),
            ("glz", 5),
            ("lz", 6),
            ("lz4", 7),
        ] {
            let args = Args::parse_from([
                "ryll",
                "--direct",
                "host:5900",
                "--preferred-compression",
                name,
            ]);
            assert_eq!(args.preferred_compression.wire_value(), wire, "{}", name);
        }
    }

    // ── .vv extension keys ──────────────────────────────────

    fn parse(content: &str) -> Config {
        Config::parse_vv_content(content).expect("parse")
    }

    #[test]
    fn vv_defaults_have_ticket_fields_unset() {
        let cfg = parse("[virt-viewer]\nhost=h\nport=5900\n");
        assert!(!cfg.ticket_is_single_use);
        assert!(cfg.ticket_valid_until.is_none());
    }

    #[test]
    fn vv_delete_this_file_1_sets_single_use() {
        let cfg = parse("[virt-viewer]\nhost=h\nport=5900\ndelete-this-file=1\n");
        assert!(cfg.ticket_is_single_use);
    }

    #[test]
    fn vv_delete_this_file_0_leaves_single_use_off() {
        let cfg = parse("[virt-viewer]\nhost=h\nport=5900\ndelete-this-file=0\n");
        assert!(!cfg.ticket_is_single_use);
    }

    /// Write `content` to a password file in a fresh temp dir and load
    /// a `--direct` config that names it.
    fn load_direct_with_password_file(content: &str) -> Result<Config> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ticket");
        fs::write(&path, content).unwrap();
        let args = Args::parse_from([
            "ryll",
            "--direct",
            "host:5900",
            "--password-file",
            path.to_str().unwrap(),
        ]);
        Config::from_args(&args)
    }

    #[test]
    fn password_file_strips_one_trailing_newline() {
        let cfg = load_direct_with_password_file("s3cret\n").expect("load");
        assert_eq!(cfg.password.as_deref(), Some("s3cret"));
    }

    #[test]
    fn password_file_strips_crlf() {
        let cfg = load_direct_with_password_file("s3cret\r\n").expect("load");
        assert_eq!(cfg.password.as_deref(), Some("s3cret"));
    }

    #[test]
    fn password_file_without_newline_is_used_verbatim() {
        let cfg = load_direct_with_password_file(" s3cret ").expect("load");
        assert_eq!(cfg.password.as_deref(), Some(" s3cret "));
    }

    #[test]
    fn password_file_that_is_empty_is_refused() {
        let err = load_direct_with_password_file("\n").expect_err("empty must fail");
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[test]
    fn password_file_that_is_missing_names_the_path() {
        let args = Args::parse_from([
            "ryll",
            "--direct",
            "host:5900",
            "--password-file",
            "/nonexistent/ryll-ticket",
        ]);
        let err = Config::from_args(&args).expect_err("missing must fail");
        assert!(
            err.to_string().contains("/nonexistent/ryll-ticket"),
            "{err}"
        );
    }

    #[test]
    fn password_file_is_refused_with_a_vv_source() {
        for source in ["--file", "--url"] {
            let err = Args::try_parse_from(["ryll", source, "x.vv", "--password-file", "ticket"])
                .expect_err("--password-file with a .vv source must be refused");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{source}"
            );
        }
    }

    #[test]
    fn password_file_alone_is_refused() {
        let err = Args::try_parse_from(["ryll", "--password-file", "ticket"])
            .expect_err("--password-file without --direct must be refused");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn direct_without_password_file_has_no_password() {
        let args = Args::parse_from(["ryll", "--direct", "host:5900"]);
        let cfg = Config::from_args(&args).expect("load");
        assert_eq!(cfg.password, None);
    }

    /// Write `content` to a .vv file in a fresh temp dir, load it
    /// through `from_vv_file`, and report whether the file still
    /// exists afterwards.
    fn load_vv_file(content: &str) -> (Result<Config>, bool) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("console.vv");
        fs::write(&path, content).unwrap();
        let result = Config::from_vv_file(&path);
        (result, path.exists())
    }

    #[test]
    fn vv_file_with_delete_this_file_1_is_removed() {
        let (cfg, exists) = load_vv_file("[virt-viewer]\nhost=h\nport=5900\ndelete-this-file=1\n");
        assert!(cfg.expect("parse").ticket_is_single_use);
        assert!(!exists);
    }

    #[test]
    fn vv_file_without_delete_this_file_is_kept() {
        let (cfg, exists) = load_vv_file("[virt-viewer]\nhost=h\nport=5900\ndelete-this-file=0\n");
        cfg.expect("parse");
        assert!(exists);
    }

    #[test]
    fn vv_file_that_fails_to_parse_is_kept() {
        // No host: the load fails, and the file survives so the
        // user can inspect it.
        let (cfg, exists) = load_vv_file("[virt-viewer]\nport=5900\ndelete-this-file=1\n");
        assert!(cfg.is_err());
        assert!(exists);
    }

    #[test]
    fn vv_ticket_valid_until_parses_unix_ts() {
        // Use a far-future timestamp so the past-rejection
        // hardening doesn't trip the happy-path test. 33 years
        // from the unix epoch puts us comfortably past 2026 and
        // well within SystemTime's range. The exact number
        // doesn't matter beyond "not in the past at test time".
        let future = (SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs())
            + 86_400;
        let vv = format!(
            "[virt-viewer]\nhost=h\nport=5900\nticket-valid-until={}\n",
            future
        );
        let cfg = parse(&vv);
        let t = cfg.ticket_valid_until.expect("ticket_valid_until set");
        let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, future);
    }

    #[test]
    fn vv_ticket_valid_until_malformed_logs_warn_and_yields_none() {
        // Garbage value: do not fail the parse, just drop the
        // optional hint so connect can still proceed.
        let cfg = parse("[virt-viewer]\nhost=h\nport=5900\nticket-valid-until=not-a-number\n");
        assert!(cfg.ticket_valid_until.is_none());
    }

    #[test]
    fn vv_ticket_valid_until_absent_yields_none() {
        let cfg = parse("[virt-viewer]\nhost=h\nport=5900\n");
        assert!(cfg.ticket_valid_until.is_none());
    }

    #[test]
    fn vv_ticket_valid_until_past_value_yields_none() {
        // Pre-push audit wave 2d / F2 hardening: a hostile or
        // buggy .vv with a past timestamp would otherwise lock
        // the user into Modal(TicketExpired) on first
        // disconnect. Reject at parse time so the session
        // proceeds with the full auto-reconnect budget.
        let cfg = parse("[virt-viewer]\nhost=h\nport=5900\nticket-valid-until=1\n");
        assert!(cfg.ticket_valid_until.is_none());
    }

    #[test]
    fn vv_ticket_valid_until_zero_yields_none() {
        // Boundary case for the past-rejection: 0 (the unix
        // epoch) is unambiguously in the past.
        let cfg = parse("[virt-viewer]\nhost=h\nport=5900\nticket-valid-until=0\n");
        assert!(cfg.ticket_valid_until.is_none());
    }

    #[test]
    fn vv_ticket_valid_until_overflow_yields_none() {
        // Pre-push audit wave 2d / F1 hardening:
        // u64::MAX seconds overflows the i64-backed SystemTime
        // and would panic on `UNIX_EPOCH + Duration::from_secs`.
        // checked_add returns None; we treat it like a parse
        // failure.
        let vv = format!(
            "[virt-viewer]\nhost=h\nport=5900\nticket-valid-until={}\n",
            u64::MAX
        );
        let cfg = parse(&vv);
        assert!(cfg.ticket_valid_until.is_none());
    }

    // ── `proxy=` ─────────────────────────────────────────────────────

    /// A Proxmox-shaped `.vv`: a signed pseudo-hostname in `host`, a
    /// `tls-port`, a `proxy=` naming the node's `spiceproxy`, a
    /// comma-bearing `host-subject`, a `ca` with escaped `\n` (as
    /// Proxmox's API response encodes it), and `delete-this-file=1`
    /// for the single-use ticket. All of it must parse together, with
    /// `proxy` set.
    #[test]
    fn vv_proxmox_shaped_file_parses_with_proxy_set() {
        let vv = "[virt-viewer]\n\
host=pvespiceproxy:6aaf3e30:100:pve1:61000::0ce02a5c1176f3d7c7b3a9e1d8f0c9a1\n\
tls-port=61000\n\
proxy=http://pve1.example:3128\n\
host-subject=OU=PVE Cluster Node,O=Proxmox Virtual Environment,CN=pve1.example\n\
ca=-----BEGIN CERTIFICATE-----\\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\\n-----END CERTIFICATE-----\\n\n\
delete-this-file=1\n";
        let cfg = parse(vv);

        let proxy = cfg
            .proxy
            .clone()
            .expect("proxy set from a Proxmox-shaped .vv");
        assert_eq!(proxy.host, "pve1.example");
        assert_eq!(proxy.port, 3128);
        assert_eq!(cfg.tls_port, Some(61000));
        assert!(cfg.ticket_is_single_use);
        assert_eq!(
            cfg.host,
            "pvespiceproxy:6aaf3e30:100:pve1:61000::0ce02a5c1176f3d7c7b3a9e1d8f0c9a1"
        );
        assert_eq!(
            cfg.host_subject.as_deref(),
            Some("OU=PVE Cluster Node,O=Proxmox Virtual Environment,CN=pve1.example")
        );
        assert!(cfg.ca_cert.as_deref().expect("ca present").contains("\\n"));

        // The pseudo-hostname is a signed ticket: it must never reach
        // a log line, capture-metadata field, or bug report, so
        // `ConnectionConfig::display_target()` — what all three print
        // through — must redact it, not merely reformat it.
        let connection_config: shakenfist_spice_protocol::ConnectionConfig = (&cfg).into();
        let shown = connection_config.display_target();
        assert_eq!(shown, "pve1.example:3128 (tunnelled, target redacted)");
        assert!(!shown.contains("pvespiceproxy"));
    }

    #[test]
    fn vv_without_a_proxy_key_yields_none() {
        let cfg = parse("[virt-viewer]\nhost=h\nport=5900\n");
        assert!(cfg.proxy.is_none());
    }

    /// `https://` proxies are parsed and refused by
    /// `parse_proxy_uri`; the `.vv` load must fail with
    /// an error naming the `proxy` key, not just the underlying
    /// scheme error, so an operator staring at `ryll --file` output
    /// knows which `.vv` line is at fault.
    #[test]
    fn vv_proxy_https_scheme_fails_naming_the_key() {
        let err = Config::parse_vv_content(
            "[virt-viewer]\nhost=h\nport=5900\nproxy=https://proxy.example:3129\n",
        )
        .expect_err("an https:// proxy must fail the .vv load");
        let msg = err.to_string();
        assert!(
            msg.contains("proxy"),
            "error should name the 'proxy' key: {msg}"
        );
        assert!(
            msg.contains("https"),
            "error should still explain what about it failed: {msg}"
        );
    }

    /// A refused `user:pass@` proxy must not have its credentials
    /// echoed into the error, which reaches stderr, logs and bug
    /// reports.
    #[test]
    fn vv_proxy_credentials_are_not_echoed() {
        for uri in [
            "http://alice:s3cret@proxy.example:3128",
            "https://alice:s3cret@proxy.example:3129",
            "socks5://alice:s3cret@proxy.example:1080",
            "alice:s3cret@proxy.example:3128",
        ] {
            let err = Config::parse_vv_content(&format!(
                "[virt-viewer]\nhost=h\nport=5900\nproxy={uri}\n"
            ))
            .expect_err("a proxy with credentials must fail the .vv load");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("proxy"),
                "{uri}: error should name the 'proxy' key: {msg}"
            );
            assert!(
                msg.contains("credentials"),
                "{uri}: error should say why: {msg}"
            );
            assert!(!msg.contains("s3cret"), "{uri}: echoed the password: {msg}");
            assert!(!msg.contains("alice"), "{uri}: echoed the user: {msg}");
        }
    }

    fn web_args(extra: &[&str]) -> Args {
        let mut argv = vec!["ryll", "--web", "--file", "x.vv"];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv).expect("args parse")
    }

    /// A control socket is allowed in web mode.
    ///
    /// It was a CLI error until #312 (the webrtc-rs 0.20 soak), and
    /// that is why the QR-digest scenario tests -- which drive a
    /// session through the control socket and read back what the
    /// guest received -- could never observe web mode, the one mode
    /// with its own scancode table. Four input bugs shipped behind
    /// that gap.
    #[cfg(unix)]
    #[test]
    fn a_control_socket_is_allowed_alongside_web() {
        let args = web_args(&["--control-socket", "/tmp/ryll-test.sock"]);
        validate_control_socket(&args).expect("web mode should accept a control socket");
    }

    #[cfg(unix)]
    #[test]
    fn a_control_socket_is_still_allowed_alongside_headless() {
        let args = Args::try_parse_from([
            "ryll",
            "--headless",
            "--file",
            "x.vv",
            "--control-socket",
            "/tmp/ryll-test.sock",
        ])
        .expect("args parse");
        validate_control_socket(&args).expect("headless should still accept a control socket");
    }

    #[cfg(unix)]
    #[test]
    fn a_control_socket_is_allowed_alongside_rdp() {
        let args = Args::try_parse_from([
            "ryll",
            "--rdp",
            "--file",
            "x.vv",
            "--control-socket",
            "/tmp/ryll-test.sock",
        ])
        .expect("args parse");
        validate_control_socket(&args).expect("rdp mode should accept a control socket");
    }

    /// The GUI still refuses one, and says which flag to add.
    ///
    /// The window owns input and the surface, so a second driver
    /// injecting events behind its back has no defined meaning.
    #[cfg(unix)]
    #[test]
    fn a_control_socket_without_headless_web_or_rdp_is_refused() {
        let args = Args::try_parse_from([
            "ryll",
            "--file",
            "x.vv",
            "--control-socket",
            "/tmp/ryll-test.sock",
        ])
        .expect("args parse");
        let err = validate_control_socket(&args)
            .expect_err("the GUI cannot host a control socket")
            .to_string();
        assert!(
            err.contains("--headless"),
            "error should name --headless: {}",
            err
        );
        assert!(err.contains("--web"), "error should name --web: {}", err);
        assert!(err.contains("--rdp"), "error should name --rdp: {}", err);
    }

    fn rdp_args(extra: &[&str]) -> Args {
        let mut argv = vec!["ryll", "--rdp", "--file", "x.vv"];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv).expect("args parse")
    }

    #[test]
    fn rdp_flags_default_to_loopback_tls_and_a_generated_password() {
        let args = rdp_args(&[]);
        assert!(args.rdp);
        assert_eq!(args.rdp_host, IpAddr::from([127, 0, 0, 1]));
        assert_eq!(args.rdp_port, None);
        assert_eq!(args.rdp_user, "ryll");
        assert_eq!(args.rdp_password, None);
        assert_eq!(args.rdp_password_file, None);
        assert_eq!(args.rdp_security, RdpSecurityMode::Tls);
        assert_eq!(args.rdp_tls_cert, None);
        assert_eq!(args.rdp_tls_key, None);
    }

    #[test]
    fn rdp_flags_parse() {
        let args = rdp_args(&[
            "--rdp-host",
            "::1",
            "--rdp-port",
            "0",
            "--rdp-user",
            "alice",
            "--rdp-password",
            "s3cret",
            "--rdp-security",
            "nla",
            "--rdp-tls-cert",
            "cert.pem",
            "--rdp-tls-key",
            "key.pem",
        ]);
        assert_eq!(args.rdp_host, "::1".parse::<IpAddr>().expect("address"));
        assert_eq!(args.rdp_port, Some(0));
        assert_eq!(args.rdp_user, "alice");
        assert_eq!(args.rdp_password.as_deref(), Some("s3cret"));
        assert_eq!(args.rdp_security, RdpSecurityMode::Nla);
        assert_eq!(args.rdp_tls_cert, Some(PathBuf::from("cert.pem")));
        assert_eq!(args.rdp_tls_key, Some(PathBuf::from("key.pem")));
    }

    // `rdp_password` is compiled only with the `rdp` feature, so its
    // tests are too; the flag-parsing tests above need no feature,
    // because `Args` carries the RDP flags either way.
    #[cfg(feature = "rdp")]
    mod rdp_password_file {
        use super::*;

        // ── --rdp-password-file ─────────────────────────────────

        /// Resolve `--rdp-password-file` over a file holding `content`.
        ///
        /// The `TempDir` comes back with the result because dropping it
        /// removes the file, and on a failing assertion the path is worth
        /// still existing.
        fn resolve_rdp_password_file(content: &str) -> (tempfile::TempDir, Result<Option<String>>) {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("rdp-password");
            fs::write(&path, content).unwrap();
            let args = rdp_args(&["--rdp-password-file", path.to_str().unwrap()]);
            let resolved = rdp_password(&args);
            (tmp, resolved)
        }

        #[test]
        fn no_rdp_password_flag_leaves_the_caller_to_generate_one() {
            // `None` is what tells run_rdp to generate one, and so also
            // what tells it the password is safe to print.
            assert_eq!(rdp_password(&rdp_args(&[])).expect("resolve"), None);
        }

        #[test]
        fn rdp_password_is_taken_from_the_flag() {
            let args = rdp_args(&["--rdp-password", "s3cret"]);
            assert_eq!(
                rdp_password(&args).expect("resolve").as_deref(),
                Some("s3cret")
            );
        }

        #[test]
        fn rdp_password_file_strips_one_trailing_newline() {
            let (_tmp, resolved) = resolve_rdp_password_file("s3cret\n");
            assert_eq!(resolved.expect("resolve").as_deref(), Some("s3cret"));
        }

        #[test]
        fn rdp_password_file_strips_crlf() {
            let (_tmp, resolved) = resolve_rdp_password_file("s3cret\r\n");
            assert_eq!(resolved.expect("resolve").as_deref(), Some("s3cret"));
        }

        #[test]
        fn rdp_password_file_without_newline_is_used_verbatim() {
            let (_tmp, resolved) = resolve_rdp_password_file(" s3cret ");
            assert_eq!(resolved.expect("resolve").as_deref(), Some(" s3cret "));
        }

        #[test]
        fn rdp_password_file_that_is_empty_is_refused() {
            let (_tmp, resolved) = resolve_rdp_password_file("\n");
            let msg = resolved
                .expect_err("an empty password file must fail")
                .to_string();
            assert!(msg.contains("the file is empty"), "{msg}");
            // Naming the flag the operator used, not its SPICE sibling:
            // the two read a file the same way, and an error naming the
            // wrong one sends them to the wrong line of their unit file.
            assert!(msg.contains("--rdp-password-file"), "{msg}");
        }

        #[test]
        fn rdp_password_file_that_is_missing_names_the_path_and_the_flag() {
            let args = rdp_args(&["--rdp-password-file", "/nonexistent/rdp-password"]);
            let msg = rdp_password(&args)
                .expect_err("a missing password file must fail")
                .to_string();
            assert!(msg.contains("/nonexistent/rdp-password"), "{msg}");
            assert!(msg.contains("--rdp-password-file"), "{msg}");
        }

        #[test]
        fn the_two_rdp_password_flags_conflict() {
            let err = Args::try_parse_from([
                "ryll",
                "--rdp",
                "--file",
                "x.vv",
                "--rdp-password",
                "s3cret",
                "--rdp-password-file",
                "/etc/ryll/rdp-password",
            ])
            .expect_err("the two RDP password flags should conflict");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }

        #[test]
        fn rdp_password_file_needs_rdp_mode() {
            // The same rule as --password-file, which requires --direct: a
            // password file for a mode that is not running is a mistake
            // worth failing on rather than ignoring.
            let err = Args::try_parse_from([
                "ryll",
                "--file",
                "x.vv",
                "--rdp-password-file",
                "/etc/ryll/rdp-password",
            ])
            .expect_err("--rdp-password-file should require --rdp");
            assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        }
    }

    #[test]
    fn web_conflicts_with_headless() {
        for order in [["--web", "--headless"], ["--headless", "--web"]] {
            let err = Args::try_parse_from(["ryll", order[0], order[1], "--file", "x.vv"])
                .expect_err("--web and --headless should conflict");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{order:?}: {err}"
            );
        }
    }

    #[test]
    fn paste_text_requires_headless() {
        // The GUI, --web and --rdp would each accept the text and type
        // none of it. The GUI is caught by `requires`; --web and --rdp
        // need the conflict, because clap excuses a requirement that a
        // conflicting flag rules out.
        use clap::error::ErrorKind;
        for (mode, kind) in [
            (&[][..], ErrorKind::MissingRequiredArgument),
            (&["--web"][..], ErrorKind::ArgumentConflict),
            (&["--rdp"][..], ErrorKind::ArgumentConflict),
        ] {
            let mut argv = vec!["ryll", "--paste-text", "hello", "--file", "x.vv"];
            argv.extend_from_slice(mode);
            let err = Args::try_parse_from(&argv).expect_err("--paste-text without --headless");
            assert_eq!(err.kind(), kind, "{mode:?}: {err}");
        }
        let args = Args::try_parse_from([
            "ryll",
            "--headless",
            "--paste-text",
            "hello",
            "--file",
            "x.vv",
        ])
        .expect("--paste-text with --headless");
        assert_eq!(args.paste_text.as_deref(), Some("hello"));
    }

    #[test]
    fn rdp_conflicts_with_web_and_headless() {
        for other in ["--web", "--headless"] {
            let err = Args::try_parse_from(["ryll", "--rdp", other, "--file", "x.vv"])
                .expect_err("--rdp should conflict");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "{other}: {err}"
            );
        }
    }

    #[test]
    fn rdp_tls_cert_and_key_need_each_other() {
        for (flag, value) in [("--rdp-tls-cert", "cert.pem"), ("--rdp-tls-key", "key.pem")] {
            let err = Args::try_parse_from(["ryll", "--rdp", "--file", "x.vv", flag, value])
                .expect_err("one of the pair alone should be refused");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{flag}: {err}"
            );
        }
    }

    #[test]
    fn rdp_host_must_be_an_address() {
        let err = Args::try_parse_from(["ryll", "--rdp", "--file", "x.vv", "--rdp-host", "nope"])
            .expect_err("a host name is not an address");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn media_addr_takes_an_address_or_an_interface_name() {
        let args = web_args(&[
            "--web-media-addr",
            "192.168.1.42",
            "--web-media-addr",
            "eth0",
        ]);
        let policy = web_media_bind_policy(&args).expect("policy");
        assert_eq!(
            policy.selectors,
            vec![
                BindSelector::Addr("192.168.1.42".parse::<IpAddr>().expect("addr")),
                BindSelector::Interface("eth0".to_string()),
            ]
        );
    }

    #[test]
    fn media_addr_accepts_loopback_explicitly() {
        // The loopback-only opt-in: the default policy filters
        // loopback, and naming it is the override.
        let args = web_args(&["--web-media-addr", "127.0.0.1"]);
        let policy = web_media_bind_policy(&args).expect("loopback is a supported explicit choice");
        assert_eq!(
            policy.selectors,
            vec![BindSelector::Addr(
                "127.0.0.1".parse::<IpAddr>().expect("addr")
            )]
        );
    }

    #[test]
    fn media_addr_rejects_the_wildcard_at_startup() {
        // 0.0.0.0 binds happily and then advertises itself as an ICE
        // candidate every browser discards, so it must fail the
        // launch rather than the first offer.
        let args = web_args(&["--web-media-addr", "0.0.0.0"]);
        let err = web_media_bind_policy(&args).expect_err("0.0.0.0 must be refused");
        assert!(
            err.to_string().contains("--web-media-addr"),
            "the error must name the flag the operator typed: {err}"
        );
    }

    #[test]
    fn media_port_defaults_to_ephemeral_and_can_be_pinned() {
        assert_eq!(
            web_media_bind_policy(&web_args(&[]))
                .expect("default policy")
                .port,
            0
        );
        assert_eq!(
            web_media_bind_policy(&web_args(&["--web-media-port", "41000"]))
                .expect("pinned policy")
                .port,
            41_000
        );
    }

    #[test]
    fn media_addr_rejects_a_zoneless_link_local_at_startup() {
        // The other half of the mechanical pair. Both docs tell the
        // operator this address needs a zone id, so the CLI has to be
        // the thing that says no.
        let args = web_args(&["--web-media-addr", "fe80::1"]);
        let err = web_media_bind_policy(&args).expect_err("a zoneless fe80::/10 must be refused");
        assert!(
            err.to_string().contains("zone id"),
            "the error must explain what is missing: {err}"
        );
    }

    #[test]
    fn media_addr_rejects_a_zone_scoped_literal_rather_than_reading_it_as_an_interface() {
        // The trap the zoneless error sets: an operator told that
        // fe80::1 needs a zone id types fe80::1%eth0, which Rust
        // cannot parse, so without this it becomes an interface name
        // and fails much later with "no interface named fe80::1%eth0".
        let args = web_args(&["--web-media-addr", "fe80::1%eth0"]);
        let err = web_media_bind_policy(&args).expect_err("a zone-scoped literal must be refused");
        let err = err.to_string();
        assert!(
            err.contains("zone-scoped"),
            "the error must name what was typed, not what it was demoted to: {err}"
        );
        assert!(
            err.contains("eth0"),
            "and must point at the interface-name form as the fix: {err}"
        );
    }

    #[test]
    fn media_addr_rejects_malformed_literals_rather_than_demoting_them() {
        // An address typo is not an interface name. Without this it
        // becomes one, and the operator is told no interface has that
        // name — for a value that is visibly an address.
        for value in ["2001:db8::zz", "192.168.1.999", "10.0.0."] {
            let err = web_media_bind_policy(&web_args(&["--web-media-addr", value]))
                .expect_err("a malformed address literal must be refused");
            assert!(
                err.to_string().contains("interface name"),
                "the error must say why it is not being read as a name: {err}"
            );
        }
    }

    #[test]
    fn media_addr_still_accepts_the_interface_names_that_look_like_addresses() {
        // `eth0:0` is a real IPv4 alias label and getifaddrs reports
        // it as the interface name, so the malformed-literal check
        // must not swallow a single colon. A bare number is also a
        // legal interface name, so digits alone are not enough to
        // call something a failed address either.
        for name in ["eth0:0", "123"] {
            let policy = web_media_bind_policy(&web_args(&["--web-media-addr", name]))
                .unwrap_or_else(|e| panic!("`{name}` is a legal interface name: {e}"));
            assert_eq!(
                policy.selectors,
                vec![BindSelector::Interface(name.to_string())]
            );
        }
    }

    #[test]
    fn ice_servers_are_empty_unless_given() {
        assert!(web_ice_servers(&web_args(&[]))
            .expect("no servers")
            .is_empty());
        assert_eq!(
            web_ice_servers(&web_args(&[
                "--web-ice-server",
                "stun:stun.example.com:3478"
            ]))
            .expect("a well-formed stun URL"),
            vec![IceServer::stun("stun:stun.example.com:3478")]
        );
    }

    #[test]
    fn ice_servers_reject_a_url_with_no_scheme() {
        // The scheme is easy to omit because the help text writes it
        // inline. An ICE server is reached for precisely when host
        // candidates do not work, so one that is silently useless
        // looks identical to WebRTC being broken.
        let err = web_ice_servers(&web_args(&["--web-ice-server", "stun.example.com:3478"]))
            .expect_err("a URL with no scheme must be refused");
        assert!(
            err.to_string().contains("--web-ice-server"),
            "the error must name the flag: {err}"
        );
    }

    #[test]
    fn ice_servers_reject_a_scheme_with_no_host() {
        let err = web_ice_servers(&web_args(&["--web-ice-server", "turn:"]))
            .expect_err("a scheme with no host must be refused");
        assert!(err.to_string().contains("names no host"), "{err}");
    }

    #[test]
    fn ice_servers_accept_every_documented_scheme() {
        for url in ["stun:stun.example.com:3478", "stuns:stun.example.com:5349"] {
            web_ice_servers(&web_args(&["--web-ice-server", url]))
                .unwrap_or_else(|e| panic!("{url} should be accepted: {e}"));
        }
        // The TURN schemes need credentials with them; see
        // `turn_url_without_credentials_is_refused`.
        for url in ["turn:turn.example.com:3478", "turns:turn.example.com:5349"] {
            web_ice_servers(&web_args(&[
                "--web-ice-server",
                url,
                "--web-turn-user",
                "ryll",
                "--web-turn-credential",
                "s3cret",
            ]))
            .unwrap_or_else(|e| panic!("{url} should be accepted with credentials: {e}"));
        }
    }

    // ── TURN credentials ────────────────────────────────────

    #[test]
    fn turn_credentials_are_attached_to_turn_urls_only() {
        let servers = web_ice_servers(&web_args(&[
            "--web-ice-server",
            "stun:stun.example.com:3478",
            "--web-ice-server",
            "turn:turn.example.com:3478",
            "--web-turn-user",
            "ryll",
            "--web-turn-credential",
            "s3cret",
        ]))
        .expect("a stun and a turn server");
        assert_eq!(
            servers,
            vec![
                // STUN takes no credentials, and webrtc-rs ignores any
                // set on a stun: URL.
                IceServer::stun("stun:stun.example.com:3478"),
                IceServer {
                    url: "turn:turn.example.com:3478".into(),
                    username: "ryll".into(),
                    credential: "s3cret".into(),
                },
            ]
        );
    }

    #[test]
    fn turn_credentials_can_come_from_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("turn-credential");
        fs::write(&path, "s3cret\n").unwrap();
        let servers = web_ice_servers(&web_args(&[
            "--web-ice-server",
            "turn:turn.example.com:3478",
            "--web-turn-user",
            "ryll",
            "--web-turn-credential-file",
            path.to_str().unwrap(),
        ]))
        .expect("a turn server with a credential file");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].credential, "s3cret");
        assert_eq!(servers[0].username, "ryll");
    }

    #[test]
    fn turn_credential_file_that_is_missing_names_the_flag() {
        let err = web_ice_servers(&web_args(&[
            "--web-ice-server",
            "turn:turn.example.com:3478",
            "--web-turn-user",
            "ryll",
            "--web-turn-credential-file",
            "/nonexistent/turn-credential",
        ]))
        .expect_err("a missing credential file must fail the launch");
        let msg = err.to_string();
        assert!(msg.contains("--web-turn-credential-file"), "{msg}");
        assert!(msg.contains("/nonexistent/turn-credential"), "{msg}");
    }

    #[test]
    fn turn_url_without_credentials_is_refused() {
        // Not a quiet degradation to STUN: webrtc-rs returns
        // ErrNoTurnCredentials while configuring the peer connection,
        // so an uncredentialed TURN URL fails every POST /offer,
        // including the STUN servers beside it.
        let err = web_ice_servers(&web_args(&[
            "--web-ice-server",
            "stun:stun.example.com:3478",
            "--web-ice-server",
            "turn:turn.example.com:3478",
        ]))
        .expect_err("a TURN URL with no credentials must be refused");
        let msg = err.to_string();
        assert!(msg.contains("turn:turn.example.com:3478"), "{msg}");
        assert!(msg.contains("--web-turn-user"), "{msg}");
        assert!(msg.contains("--web-turn-credential-file"), "{msg}");
    }

    #[test]
    fn turn_credentials_with_no_turn_url_are_refused() {
        // They would do nothing, which looks the same as TURN not
        // working.
        let err = web_ice_servers(&web_args(&[
            "--web-ice-server",
            "stun:stun.example.com:3478",
            "--web-turn-user",
            "ryll",
            "--web-turn-credential",
            "s3cret",
        ]))
        .expect_err("credentials with no TURN server must be refused");
        assert!(err.to_string().contains("no TURN server"), "{err}");
    }

    #[test]
    fn turn_user_without_a_credential_is_refused() {
        let err = web_ice_servers(&web_args(&[
            "--web-ice-server",
            "turn:turn.example.com:3478",
            "--web-turn-user",
            "ryll",
        ]))
        .expect_err("a username with no credential must be refused");
        let msg = err.to_string();
        assert!(msg.contains("needs a credential"), "{msg}");
        // Pointing at the flag that does not expose it in `ps`.
        assert!(msg.contains("--web-turn-credential-file"), "{msg}");
    }

    #[test]
    fn a_turn_credential_needs_a_username() {
        for flag in ["--web-turn-credential", "--web-turn-credential-file"] {
            let err = Args::try_parse_from(["ryll", "--web", "--file", "x.vv", flag, "value"])
                .expect_err("a credential with no username should be refused");
            assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        }
    }

    #[test]
    fn the_two_turn_credential_flags_conflict() {
        let err = Args::try_parse_from([
            "ryll",
            "--web",
            "--file",
            "x.vv",
            "--web-turn-user",
            "ryll",
            "--web-turn-credential",
            "s3cret",
            "--web-turn-credential-file",
            "/etc/ryll/turn",
        ])
        .expect_err("the two TURN credential flags should conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn a_turn_credential_is_redacted_in_debug_output() {
        let servers = web_ice_servers(&web_args(&[
            "--web-ice-server",
            "turn:turn.example.com:3478",
            "--web-turn-user",
            "ryll",
            "--web-turn-credential",
            "s3cret",
        ]))
        .expect("a turn server");
        let shown = format!("{servers:?}");
        assert!(!shown.contains("s3cret"), "credential printed: {shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        // The username is not a secret, and is what identifies the
        // account in a TURN server's own logs.
        assert!(shown.contains("ryll"), "{shown}");
    }
}
