#[cfg(feature = "gui")]
mod app;
#[cfg(feature = "gui")]
mod auto_snapshot;
mod bugreport;
#[cfg(feature = "capture")]
mod capture;
mod notifications;
#[cfg(feature = "rdp")]
mod rdp;
mod reconnect_policy;
#[cfg(feature = "gui")]
mod streaming_state;
#[cfg(test)]
mod testsupport;
mod web;
#[cfg(not(feature = "capture"))]
mod capture {
    /// Stub CaptureSession when capture feature is disabled.
    /// Methods are never called (capture is always None), but
    /// the compiler needs to see them for type-checking.
    pub struct CaptureSession {
        #[allow(dead_code)]
        pub dir: std::path::PathBuf,
    }
    impl CaptureSession {
        /// Returns `true`: there is no queue to fill, so "accepted"
        /// is the correct contract — callers must not record drops
        /// in the no-capture build. Matches the trait's bool return.
        pub fn packet_sent(&self, _channel: &str, _data: &[u8]) -> bool {
            true
        }
        pub fn packet_received(&self, _channel: &str, _data: &[u8]) -> bool {
            true
        }
        pub fn frame(&self, _id: u32, _px: &[u8], _w: u32, _h: u32) -> bool {
            true
        }
        /// Only the GUI's `App::update` calls the non-blocking close.
        #[cfg(feature = "gui")]
        pub fn close(&self) {}
        pub fn close_and_wait(&self) {}
    }
    impl shakenfist_spice_renderer::CaptureSink for CaptureSession {
        fn packet_sent(&self, channel: &str, data: &[u8]) -> bool {
            CaptureSession::packet_sent(self, channel, data)
        }
        fn packet_received(&self, channel: &str, data: &[u8]) -> bool {
            CaptureSession::packet_received(self, channel, data)
        }
        fn frame(&self, id: u32, px: &[u8], w: u32, h: u32) -> bool {
            CaptureSession::frame(self, id, px, w, h)
        }
    }
}
#[cfg(feature = "gui")]
mod clipboard_arboard;
mod config;
#[cfg(feature = "gui")]
mod display_gui;
#[cfg(feature = "gui")]
mod input_egui;
mod settings;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
#[cfg(feature = "gui")]
use eframe::egui;
use shakenfist_spice_protocol::link::H264Offer;
use tracing::{info, warn};
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

use crate::bugreport::{AppSnapshot, BugReport, ChannelSnapshots, PedanticConfig, TrafficBuffers};
use crate::capture::CaptureSession;
use crate::config::{
    parse_share_dir, parse_virtual_disks, Args, Config, ShareDirConfig, VirtualDiskConfig,
};
use crate::notifications::{
    register_gap_notification_observer, NotificationStore, NotificationStoreSink,
    SharedNotifications,
};

/// Process-global shutdown flag, raised by the Ctrl+C handler.
/// Each connection-bearing entry point (`run_gui`, `run_headless`)
/// bridges this into a per-attempt `Arc<AtomicBool>` cancel flag
/// that the renderer's session orchestrator polls. The renderer
/// itself has no business knowing about a process-global signal
/// flag, so this lives strictly host-side.
pub static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Convert a MiB cap (parsed as u64) into a byte count usable as
/// `usize`. Uses saturating arithmetic so that on 32-bit platforms
/// a large user input is clamped to `usize::MAX` rather than
/// silently truncated by the `as usize` cast.
fn mib_to_usize_bytes(mib: u64) -> usize {
    mib.saturating_mul(1024 * 1024)
        .try_into()
        .unwrap_or(usize::MAX)
}

fn main() -> Result<()> {
    // Baseline the runtime-metrics uptime clock at process start,
    // before tokio runtime construction or any metrics::sample()
    // call. On Linux this is a no-op; on macOS it forces the
    // LazyLock<Instant> that backs `process.uptime_secs` so the
    // field measures from here rather than the first bug-report
    // trigger. See "Runtime metrics on macOS" in `docs/diagnostics.md`.
    shakenfist_spice_renderer::metrics::init_at_startup();

    // Install the shutdown handler so graceful shutdown works on all
    // platforms. With ctrlc's `termination` feature this fires for
    // SIGINT, SIGTERM and SIGHUP on unix, so `systemctl stop` is as
    // clean as Ctrl+C; ryll has no config reload, so SIGHUP meaning
    // "shut down" costs nothing.
    ctrlc::set_handler(|| {
        SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    })
    .expect("failed to set Ctrl+C handler");

    // Idempotent rustls CryptoProvider install. rustls 0.23 panics at the
    // no-arg `ClientConfig::builder()` call site
    // (shakenfist-spice-protocol/src/client.rs) when feature unification
    // across the workspace enables both `ring` and `aws-lc-rs` and no
    // process-level default has been installed. The Linux devcontainer's
    // resolver lands on a single provider and silently auto-detects;
    // macOS resolves with both enabled and panics. Installing a default
    // explicitly at startup covers every entry path.
    // `shakenfist-spice-webrtc` no longer has a rustls dependency of its
    // own (see docs/web-mode-internals.md), so this call is
    // now the only thing installing a provider for the SPICE TLS and
    // axum-server paths.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    // Optional tokio-console initialisation for the K1 hang
    // investigation. Requires `--features tokio-console` AND
    // `RUSTFLAGS=--cfg tokio_unstable` at compile time, plus
    // `RYLL_TOKIO_CONSOLE=1` at runtime. Console-subscriber
    // installs itself as the global tracing subscriber, so we
    // skip the regular tracing_subscriber init below when it
    // is active. tokio-console viewers connect over a unix
    // socket (default 127.0.0.1:6669) and show every running
    // task's state, registered Wakers, last poll time, etc.
    #[cfg(feature = "tokio-console")]
    let console_subscriber_active = std::env::var("RYLL_TOKIO_CONSOLE")
        .map(|v| v == "1")
        .unwrap_or(false);
    #[cfg(not(feature = "tokio-console"))]
    let console_subscriber_active = false;
    #[cfg(feature = "tokio-console")]
    {
        if console_subscriber_active {
            console_subscriber::init();
            // audit-allow-println — this `eprintln!` fires before
            // tracing is initialised (`set_global_default` runs a
            // few lines below), so a `tracing::info!` here would
            // silently drop. The output is a one-shot operator-
            // facing startup hint that the tokio-console
            // subscriber is live and how to connect.
            eprintln!(
                "ryll: tokio-console subscriber active. Connect with `tokio-console` \
                 from another terminal. The default endpoint is 127.0.0.1:6669."
            );
        }
    }

    // Parse command line arguments
    let args = Args::parse();

    // Fail at launch rather than at the first control-socket
    // connection: clap cannot express "--headless or --web".
    #[cfg(unix)]
    crate::config::validate_control_socket(&args)?;

    // Set up logging.
    //
    // `RUST_LOG` wins when it is set, so an operator can ask for one
    // crate -- `RUST_LOG=shakenfist_spice_webrtc=debug`, which
    // `log_directive` reads as that crate at debug and the rest at
    // info -- instead of debug for the whole dependency tree, which
    // is roughly 250x the log volume and enough to move a CPU
    // measurement a soak is trying to take. With `RUST_LOG` unset,
    // `--verbose` means debug for ryll's own crates and info for
    // everything else, which also keeps text ryll never held -- and
    // so could not sanitise -- out of the log; see
    // `RYLL_LOG_TARGETS`.
    //
    // Both the stderr layer and the /tmp/ryll.log layer take the same
    // directive. The file is where the volume goes, so narrowing only
    // stderr would not reduce the cost of logging at all.
    let rust_log = std::env::var("RUST_LOG").ok();
    let LogDirective {
        directive,
        from_rust_log,
        rejected: rejected_rust_log,
    } = log_directive(args.verbose, rust_log.as_deref());
    // Each layer needs its own filter (`EnvFilter` is not `Clone`),
    // and `log_directive` has already parsed what it returns, so
    // these cannot fail.
    let make_filter = || tracing_subscriber::EnvFilter::new(directive.clone());

    let stderr_layer = fmt::layer().with_target(false).with_filter(make_filter());

    // When verbose, also log to /tmp/ryll.log
    let _file_guard;
    if console_subscriber_active {
        // console-subscriber installed itself globally; don't
        // try to install another subscriber here. ryll's normal
        // logs go nowhere in this mode — the operator should
        // run with `RUST_LOG=info` and the console-subscriber's
        // own output, or accept the trade-off for the duration
        // of the K1 investigation.
        _file_guard = None;
    } else if args.verbose {
        let file_appender = tracing_appender::rolling::never("/tmp", "ryll.log");
        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
        _file_guard = Some(guard);

        let file_layer = fmt::layer()
            .with_target(false)
            .with_ansi(false)
            .with_writer(non_blocking)
            .with_filter(make_filter());

        tracing_subscriber::registry()
            .with(stderr_layer)
            .with(file_layer)
            .init();
        info!("Logging to /tmp/ryll.log");
    } else {
        _file_guard = None;
        tracing_subscriber::registry().with(stderr_layer).init();
    };

    // Now that a subscriber is installed, report a `RUST_LOG` that
    // could not be parsed. Doing it here rather than at parse time
    // keeps the message in the log the operator is already reading.
    if let Some((value, error)) = rejected_rust_log {
        let message = format!(
            "RUST_LOG={} could not be parsed ({}); logging at '{}' instead",
            value, error, directive
        );
        if console_subscriber_active {
            // console-subscriber owns the global subscriber in this
            // mode and ryll's own logs go nowhere, so a warning here
            // would be the silence this whole change is about.
            eprintln!("ryll: {}", message);
        } else {
            warn!("{}", message);
        }
    }

    // Say which directive is in force. `RUST_LOG` filters
    // /tmp/ryll.log as well as stderr, so one inherited from a shell
    // or a systemd unit thins the file that docs/troubleshooting.md
    // and every bug report rely on -- and a log missing what the
    // troubleshooting steps ask for reads as a ryll bug. `--verbose`
    // is documented as capturing debug, so an environment that
    // overrides it is a warning rather than a note.
    if console_subscriber_active {
        eprintln!("ryll: logging at '{}'", directive);
    } else if from_rust_log && args.verbose {
        warn!(
            "logging at RUST_LOG's '{}' rather than --verbose's debug; \
             /tmp/ryll.log is filtered to the same directive",
            directive
        );
    } else {
        info!("logging at '{}'", directive);
    }

    // Initialize global settings for protocol logging
    settings::init(args.verbose, args.intimate);

    // Log build identity early — answers "am I running the build
    // I just made?" without needing to inspect the binary or
    // open a bug-report zip. RYLL_GIT_SHA is populated by
    // ryll/build.rs (preferred: Makefile-passed env var; fallback:
    // `git rev-parse` at compile time; last resort: "unknown").
    info!(
        "ryll v{} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("RYLL_GIT_SHA"),
    );

    // Load configuration. Every mode requires a real `.vv` / `--url`
    // / `--direct`, including `--web`: `run_web` spawns
    // `run_connection` and actually connects to SPICE.
    let config = Config::from_args(&args)?;
    // Built once here for the log line and the capture metadata
    // below; `run_headless` / `run_web` / `run_gui` each build their
    // own from the `config` they take by value. `(&config).into()`
    // borrows, so this doesn't consume it.
    let startup_connection_config: shakenfist_spice_protocol::ConnectionConfig = (&config).into();
    info!(
        "Connecting to {} (TLS: {})",
        startup_connection_config.display_target(),
        config.tls_port.is_some()
    );
    match args.h264_offer() {
        H264Offer::Preferred => {
            warn!("Preferring H.264 video; spice-server's does not decode yet, see ryll#398")
        }
        H264Offer::Off => info!("Not offering H.264 video (--no-h264)"),
        H264Offer::AfterMjpeg => {}
    }

    // Parse virtual disk configs (validates paths early)
    let virtual_disks = parse_virtual_disks(&args)?;

    // Parse shared directory config (validates path early)
    let share_dir = parse_share_dir(&args)?;

    // Create capture session if requested
    #[cfg(feature = "capture")]
    let capture = match &args.capture {
        Some(dir) => Some(Arc::new(CaptureSession::new(
            std::path::PathBuf::from(dir),
            &startup_connection_config.display_target(),
            config.tls_port,
        )?)),
        None => None,
    };
    #[cfg(not(feature = "capture"))]
    let capture: Option<Arc<CaptureSession>> = None;

    // Resolve the pedantic output directory. Priority:
    //   1. --pedantic-dir if set
    //   2. --bug-report-dir if set
    //   3. ./ryll-pedantic-reports (historical default)
    // Eager-failure `mkdir -p` so the user hears about
    // disk/permission problems before the session starts. The
    // actual gap-observer registration happens inside the app
    // constructors (app::RyllApp::new / app::run_headless) once
    // the live traffic / channel-snapshot handles have been
    // built.
    let pedantic_config = if args.pedantic {
        let pedantic_dir = args
            .pedantic_dir
            .clone()
            .or_else(|| args.bug_report_dir.clone())
            .unwrap_or_else(|| std::path::PathBuf::from("./ryll-pedantic-reports"));
        std::fs::create_dir_all(&pedantic_dir).with_context(|| {
            format!(
                "failed to create pedantic directory {}",
                pedantic_dir.display()
            )
        })?;
        Some(PedanticConfig { dir: pedantic_dir })
    } else {
        None
    };

    let obey_guest_size = !args.no_obey_guest_size;

    if args.rdp {
        #[cfg(feature = "rdp")]
        {
            rdp::run_rdp(
                config,
                &args,
                virtual_disks,
                share_dir,
                capture,
                pedantic_config,
            )
        }
        #[cfg(not(feature = "rdp"))]
        {
            let _ = (config, virtual_disks, share_dir, capture, pedantic_config);
            anyhow::bail!("this ryll binary was built without the `rdp` feature");
        }
    } else if args.web {
        run_web(
            config,
            &args,
            virtual_disks,
            share_dir,
            capture,
            pedantic_config,
            obey_guest_size,
        )
    } else if args.headless {
        run_headless(
            config,
            &args,
            virtual_disks,
            share_dir,
            capture,
            pedantic_config,
            obey_guest_size,
        )
    } else {
        #[cfg(feature = "gui")]
        {
            run_gui(
                config,
                &args,
                virtual_disks,
                share_dir,
                capture,
                pedantic_config,
                obey_guest_size,
            )
        }
        #[cfg(not(feature = "gui"))]
        {
            let _ = (
                config,
                &args,
                virtual_disks,
                share_dir,
                capture,
                pedantic_config,
                obey_guest_size,
            );
            anyhow::bail!(
                "this ryll binary was built without the `gui` feature; \
                 pass --headless or --web"
            );
        }
    }
}

fn run_headless(
    config: Config,
    args: &Args,
    virtual_disks: Vec<VirtualDiskConfig>,
    share_dir: Option<ShareDirConfig>,
    capture: Option<Arc<CaptureSession>>,
    pedantic_config: Option<PedanticConfig>,
    // Headless mode has no window to resize, so this flag is accepted for
    // CLI symmetry but is not used.
    _obey_guest_size: bool,
) -> Result<()> {
    info!("Running in headless mode");

    let enable_paste = args.enable_paste_as_keystrokes || args.paste_text.is_some();
    let paste_text = args.paste_text.clone();
    let paste_char_delay_ms = args.paste_char_delay_ms;
    let cadence = args.cadence;
    let monitors = args.monitors;
    let h264 = args.h264_offer();
    let image_cache_cap_bytes = mib_to_usize_bytes(args.image_cache_cap_mib);
    let glz_dictionary_cap_bytes = mib_to_usize_bytes(args.glz_dictionary_cap_mib);
    let preferred_compression = args.preferred_compression.wire_value();

    // Build the host-side scaffolding the renderer's `run_headless`
    // expects. Notifications, traffic, snapshots, and the byte
    // counter are owned by the host so it can also wire them into
    // pedantic bug-report assembly and the gap observer; the
    // renderer just records into the trait objects we hand it.
    let byte_counter = Arc::new(shakenfist_spice_renderer::ByteCounter::new());
    let traffic = Arc::new(TrafficBuffers::new());
    let notifications: SharedNotifications =
        Arc::new(std::sync::Mutex::new(NotificationStore::new()));
    let snapshots = ChannelSnapshots::new();
    let connection_config: shakenfist_spice_protocol::ConnectionConfig = (&config).into();

    // Register the --pedantic gap observer. Traffic is live in headless
    // so pedantic zips will have a real pcap. Channel-state snapshots
    // are also live (channel tasks write through the `snapshots` handle
    // passed into the renderer below). The `app_snapshot`, however,
    // is only populated by the GUI update loop; in headless it would
    // stay at its default, so we register with a fresh empty
    // AppSnapshot and warn the user.
    if let Some(pedantic) = pedantic_config {
        let app_snapshot = Arc::new(std::sync::Mutex::new(AppSnapshot::default()));
        tracing::warn!(
            "pedantic mode in headless: traffic pcap and channel-state are \
             live, but app-level snapshot (surfaces list, bandwidth, latency) \
             is not populated — that field is updated by the GUI loop only. \
             See docs/multi-mode-parity.md."
        );
        // `target` here becomes `ReportMetadata::target`
        // (bugreport.rs), which lands in a bug-report zip: pass
        // `display_target()` rather than `config.host`, which under
        // a proxy tunnel is a signed pseudo-hostname.
        BugReport::register_pedantic_observer(
            pedantic,
            connection_config.display_target(),
            traffic.clone(),
            snapshots.clone(),
            app_snapshot,
            notifications.clone(),
        );
    }
    register_gap_notification_observer(notifications.clone());

    let traffic_dyn: Arc<dyn shakenfist_spice_renderer::TrafficSink> =
        traffic as Arc<dyn shakenfist_spice_renderer::TrafficSink>;
    let capture_dyn: Option<Arc<dyn shakenfist_spice_renderer::CaptureSink>> = capture
        .clone()
        .map(|c| c as Arc<dyn shakenfist_spice_renderer::CaptureSink>);
    let notifications_sink: Arc<dyn shakenfist_spice_renderer::NotificationSink> =
        Arc::new(NotificationStoreSink(notifications.clone()));
    let log_config = settings::log_config();

    // Per-attempt cancel flag. A small bridge task watches the
    // process-global `SHUTDOWN_REQUESTED` (raised by the Ctrl+C
    // handler) and flips this flag when it sees one — that wakes
    // the renderer's 100 ms cancel-poll branch and unwinds every
    // channel task. The bridge runs only for the lifetime of this
    // headless session.
    let cancel = Arc::new(AtomicBool::new(false));

    // --control-socket is a Unix-only flag (see config.rs).  On
    // non-Unix the field doesn't exist on Args; pass None to keep
    // run_headless's signature stable across platforms.
    #[cfg(unix)]
    let control_socket_arg = args.control_socket.clone();
    #[cfg(not(unix))]
    let control_socket_arg: Option<std::path::PathBuf> = None;

    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(async {
        let cancel_for_bridge = cancel.clone();
        let bridge = tokio::spawn(async move {
            loop {
                if SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
                    cancel_for_bridge.store(true, Ordering::Relaxed);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        });

        let res = shakenfist_spice_renderer::run_headless(
            connection_config,
            cadence,
            paste_text,
            paste_char_delay_ms,
            enable_paste,
            virtual_disks,
            share_dir,
            capture_dyn,
            monitors,
            byte_counter,
            traffic_dyn,
            snapshots,
            notifications_sink,
            log_config,
            cancel,
            h264,
            image_cache_cap_bytes,
            glz_dictionary_cap_bytes,
            preferred_compression,
            control_socket_arg,
        )
        .await;

        bridge.abort();
        res
    });

    // Close capture session on the host side since the renderer no
    // longer holds the concrete `CaptureSession`, and wait for the
    // writers so the MP4 has its moov atom before the process exits.
    if let Some(ref capture) = capture {
        capture.close_and_wait();
    }

    result
}

/// Bridge `flag` (typically [`SHUTDOWN_REQUESTED`]) into the
/// per-connection `cancel: Arc<AtomicBool>` that the renderer's
/// session orchestrator polls. Returns when `flag` is `true`,
/// after flipping `cancel` so the renderer's 100 ms cancel-poll
/// branch fires on its next tick.
///
/// Mirrors the inline pattern in [`run_headless`]; extracted so
/// `run_web` can reuse it and so the bridge can be unit-tested
/// without spinning up a real SPICE session.
async fn shutdown_to_cancel_bridge(flag: &'static AtomicBool, cancel: Arc<AtomicBool>) {
    use std::time::Duration;
    loop {
        if flag.load(Ordering::Relaxed) {
            cancel.store(true, Ordering::Relaxed);
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "web mode's setup, sequential and order-bound: the flags are \
     validated before the runtime starts, so a malformed media address \
     fails the launch rather than every offer once a viewer arrives, \
     and then the host-side scaffolding, the event bus and its mirror, \
     the digest poller and the web server go up inside one async block \
     that closes over them all"
)]
fn run_web(
    config: Config,
    args: &Args,
    virtual_disks: Vec<VirtualDiskConfig>,
    share_dir: Option<ShareDirConfig>,
    capture: Option<Arc<CaptureSession>>,
    pedantic_config: Option<PedanticConfig>,
    // Web mode never opens a host window, so the GUI's
    // "obey guest size" toggle is accepted for CLI symmetry
    // and ignored. The browser's viewport message drives the
    // guest size instead, through `VDAgentMonitorsConfig`.
    _obey_guest_size: bool,
) -> Result<()> {
    info!("Running in web mode");

    // Web mode starts the SPICE inputs channel with paste off (see the
    // `enable_paste` argument to `run_connection` below), so the flag
    // does nothing here. Saying so beats leaving the operator to
    // discover it from a `paste_not_enabled` refusal.
    if args.enable_paste_as_keystrokes {
        warn!(
            "--enable-paste-as-keystrokes has no effect in --web mode: \
             paste-as-keystrokes is a GUI and headless feature"
        );
    }

    let web_host = args.web_host.clone();
    let web_port = args.web_port;
    let web_tls_cert = args.web_tls_cert.clone();
    let web_tls_key = args.web_tls_key.clone();
    // Parsed and validated here, before the runtime starts, so a
    // malformed or mechanically unusable media address — or an ICE
    // URL with no scheme — fails the launch rather than every
    // `POST /offer` once a viewer arrives.
    let udp_bind = crate::config::web_media_bind_policy(args)?;
    let ice_servers = crate::config::web_ice_servers(args)?;
    let monitors = args.monitors;
    let h264 = args.h264_offer();
    let image_cache_cap_bytes = mib_to_usize_bytes(args.image_cache_cap_mib);
    let glz_dictionary_cap_bytes = mib_to_usize_bytes(args.glz_dictionary_cap_mib);
    let preferred_compression = args.preferred_compression.wire_value();

    // --control-socket is Unix-only (see config.rs), so the field
    // does not exist on Args elsewhere. Bound here, before the
    // runtime starts and before anything connects, so a socket that
    // cannot be created fails the launch: a harness driving ryll
    // through it would otherwise wait for a socket that never
    // appears.
    #[cfg(unix)]
    let control_server = args
        .control_socket
        .clone()
        .map(|path| {
            shakenfist_spice_renderer::control::Server::bind(path.clone())
                .with_context(|| format!("cannot create control socket {}", path.display()))
        })
        .transpose()?;

    let runtime = tokio::runtime::Runtime::new()
        .with_context(|| "failed to construct tokio runtime for --web")?;

    let capture_for_renderer = capture.clone();
    let result = runtime.block_on(async move {
        // Idempotent rustls CryptoProvider install, matching the one in
        // `main()` above. `shakenfist-spice-webrtc` has no rustls dependency
        // of its own (see docs/web-mode-internals.md), so this
        // call is what installs a provider for the SPICE TLS and axum-server
        // paths in the `--web` entry point.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        // Build the host-side scaffolding the renderer expects.
        // Same shape as `run_headless` so any future trait or
        // observer that grows in headless mode flows naturally
        // into web mode by mirroring the wiring.
        let byte_counter = Arc::new(shakenfist_spice_renderer::ByteCounter::new());
        let traffic = Arc::new(TrafficBuffers::new());
        let notifications: SharedNotifications =
            Arc::new(std::sync::Mutex::new(NotificationStore::new()));
        let snapshots = ChannelSnapshots::new();
        // For a control socket's `stats` verb; `snapshots` itself
        // moves into the connection task.
        #[cfg(unix)]
        let display_snapshot = snapshots.display.clone();
        #[cfg(unix)]
        let playback_snapshot = snapshots.playback.clone();
        let connection_config: shakenfist_spice_protocol::ConnectionConfig = (&config).into();

        // Pedantic-mode bug-report observer. As in headless,
        // `app_snapshot` stays at its default — that field is
        // populated by the GUI loop only. The web frontend may
        // grow its own equivalent one day; for now we warn the
        // user the same way headless does so the
        // pedantic zip clearly indicates the missing data.
        if let Some(pedantic) = pedantic_config {
            let app_snapshot = Arc::new(std::sync::Mutex::new(AppSnapshot::default()));
            tracing::warn!(
                "pedantic mode in web: traffic pcap and channel-state are \
                 live, but app-level snapshot (surfaces list, bandwidth, \
                 latency) is not populated — that field is updated by the \
                 GUI loop only."
            );
            // See the matching comment in `run_headless`:
            // `display_target()` keeps a tunnelled connection's
            // signed pseudo-hostname out of the pedantic bug report.
            BugReport::register_pedantic_observer(
                pedantic,
                connection_config.display_target(),
                traffic.clone(),
                snapshots.clone(),
                app_snapshot,
                notifications.clone(),
            );
        }
        register_gap_notification_observer(notifications.clone());

        let traffic_dyn: Arc<dyn shakenfist_spice_renderer::TrafficSink> =
            traffic.clone() as Arc<dyn shakenfist_spice_renderer::TrafficSink>;
        let capture_dyn: Option<Arc<dyn shakenfist_spice_renderer::CaptureSink>> =
            capture_for_renderer.map(|c| c as Arc<dyn shakenfist_spice_renderer::CaptureSink>);
        // The notification sink has a consumer even though the
        // browser shell has no notification UI yet: a `--pedantic`
        // bug report carries the store (see the observer above), so
        // the renderer's notifications have to reach it. `run_web`
        // relays them off the event bus below, because
        // `run_connection` — unlike `run_headless` — takes no sink
        // and drains nothing on the host's behalf.
        let notifications_sink: Arc<dyn shakenfist_spice_renderer::NotificationSink> =
            Arc::new(NotificationStoreSink(notifications.clone()));
        let log_config = settings::log_config();

        // Channels the orchestrator consumes. The renderer's
        // `run_connection` takes mpsc receivers for inputs / usb
        // / webdav / resize and an mpsc sender for the channel-
        // event stream. Web mode keeps the senders for the input
        // and resize channels so the input relay can drive them
        // from browser messages; usb and webdav stay closed (web
        // mode does not implement them).
        let (event_tx_mpsc, event_rx_mpsc) =
            tokio::sync::mpsc::channel::<shakenfist_spice_renderer::ChannelEvent>(
                shakenfist_spice_renderer::session::EVENT_CHANNEL_SIZE,
            );
        let (input_tx, input_rx) = tokio::sync::mpsc::channel::<
            shakenfist_spice_renderer::InputEvent,
        >(crate::web::server::INPUT_CHANNEL_CAPACITY);
        // Taken before `WebState` takes ownership: a control socket
        // injects input through the same channel the browser does, so
        // both paths land on one queue and one ordering.
        #[cfg(unix)]
        let input_tx_for_control = input_tx.clone();
        let (usb_tx, usb_rx) =
            tokio::sync::mpsc::channel::<shakenfist_spice_renderer::UsbCommand>(16);
        let (webdav_tx, webdav_rx) =
            tokio::sync::mpsc::channel::<shakenfist_spice_renderer::WebdavCommand>(16);
        let (resize_tx, resize_rx) = tokio::sync::mpsc::channel::<
            shakenfist_spice_renderer::DisplaySize,
        >(crate::web::server::RESIZE_CHANNEL_CAPACITY);
        // A control socket's `resize` verb shares the browser's queue,
        // so the main channel debounces the two together.
        #[cfg(unix)]
        let resize_tx_for_control = resize_tx.clone();
        // The browser has no clipboard sync, but a control socket can
        // carry clipboard text, through an in-memory clipboard the
        // main channel syncs with the guest. Made only with a socket,
        // as headless does, so an ordinary browser session does not
        // fetch every guest copy for nobody.
        #[cfg(unix)]
        let control_server = control_server.map(|server| {
            (
                server,
                Arc::new(shakenfist_spice_renderer::MemoryClipboard::new()),
            )
        });
        #[cfg(unix)]
        let clipboard_for_conn = control_server.as_ref().map(|(_, clipboard)| {
            clipboard.clone() as Arc<dyn shakenfist_spice_renderer::ClipboardBackend>
        });
        #[cfg(not(unix))]
        let clipboard_for_conn: Option<
            Arc<dyn shakenfist_spice_renderer::ClipboardBackend>,
        > = None;
        // usb / webdav senders are dropped immediately so the
        // corresponding receivers see a closed channel; the
        // matching channel tasks treat closed-channel as "no
        // commands ever, that's fine".
        drop(usb_tx);
        drop(webdav_tx);

        // Event bus the surface mirror and relays subscribe to. Its forwarder
        // pulls from the renderer's mpsc and re-broadcasts so multiple
        // consumers can observe each event, and its mirror task turns
        // those events into surface mutations on the live pixel store
        // the encoder reads via `RealFrameSource` (constructed in
        // `EncoderInfra::restart`). Both tasks start below, once the
        // long-lived subscribers exist.
        let event_bus = shakenfist_spice_renderer::EventBus::new(
            shakenfist_spice_renderer::session::EVENT_BROADCAST_CAPACITY,
        );
        let event_broadcast_tx = event_bus.sender();
        let surface_mirror = event_bus.mirror();

        // Build the Opus passthrough sink. The sink is handed to
        // `run_connection` as the session's playback output, so the
        // playback channel taps every Opus packet into it and opens no
        // audio device on this host; the matching slot is stashed in
        // `WebState` so each `/offer` can plug a fresh Sender in for its
        // audio pump.
        let (playback_sink, active_opus_tx) = crate::web::audio::WebPlaybackSink::new();
        let playback = shakenfist_spice_renderer::PlaybackOutput::Sink(playback_sink);

        // Cancel flag bridged from the process-global
        // `SHUTDOWN_REQUESTED`. Same shape as the headless path.
        let cancel = Arc::new(AtomicBool::new(false));
        let bridge_cancel = cancel.clone();
        let cancel_bridge_handle = tokio::spawn(async move {
            shutdown_to_cancel_bridge(&SHUTDOWN_REQUESTED, bridge_cancel).await;
        });

        // GUI repaint hook — unused in web mode but
        // `run_connection` requires a non-`Option` `Arc<Notify>`.
        let repaint_notify = Arc::new(tokio::sync::Notify::new());
        let volume_control = shakenfist_spice_renderer::channels::VolumeControl::new();

        // Subscribe every long-lived consumer of the event bus
        // *before* the session that produces the events is spawned.
        // The bus subscribed its own surface mirror when it was built.
        //
        // A `broadcast::Receiver` only sees what is sent after it was
        // created, and the events these care about — the first
        // surface and the first cursor shape — arrive during
        // session-init. Subscribing after the spawn means the ordering
        // is decided by how long a TCP connect, link handshake and
        // auth take, which is a race that happens to be won by a wide
        // margin rather than one that cannot be lost.
        let cursor_event_rx = event_bus.subscribe();
        // Subscribed here for the same reason as the cursor relay: a
        // `broadcast::Receiver` only sees what is sent after it was
        // created, and a notification raised during session-init — a
        // failed channel, a guest agent that never came up — is
        // exactly the kind a bug report is wanted for.
        let notification_event_rx = event_bus.subscribe();

        // Mouse mode and vdagent state are not on the bus at all. The
        // main channel publishes them through `SessionState`'s watch
        // channels, which hold the latest value: a reader that arrives
        // late, or falls behind, still sees the current mode, so
        // neither this ordering nor a `Lagged` bus can strand the
        // mouse mode at its default. The tracker below, each bridge's
        // input relay, and a control socket all read these receivers.
        let session_state = shakenfist_spice_renderer::SessionState::new();
        let session_state_rx = session_state.subscribe();

        // Liveness flag for a control socket's `status` verb, the same
        // one headless maintains, and conservative in the same way: it
        // stays true until the connection task returns. Cheap enough
        // to keep updated unconditionally rather than only when a
        // socket is asked for, and that avoids a second code path that
        // only runs under a flag.
        let spice_connected = Arc::new(AtomicBool::new(true));

        // Spawn the renderer's session orchestrator. The web
        // mode's only clipboard is the control socket's (browser
        // clipboard sync is out of scope for the MVP), and it never
        // enables paste-as-keystrokes (that's a host-side hotkey
        // feature).
        let connection_cancel = cancel.clone();
        let spice_connected_for_conn = spice_connected.clone();
        let connection_handle = tokio::spawn(async move {
            let res = shakenfist_spice_renderer::run_connection(
                connection_config,
                event_tx_mpsc,
                session_state,
                repaint_notify,
                input_rx,
                usb_rx,
                webdav_rx,
                virtual_disks,
                share_dir,
                capture_dyn,
                byte_counter,
                traffic_dyn,
                snapshots,
                monitors,
                resize_rx,
                volume_control,
                /* enable_paste */ false,
                log_config,
                connection_cancel,
                clipboard_for_conn,
                playback,
                h264,
                image_cache_cap_bytes,
                glz_dictionary_cap_bytes,
                preferred_compression,
            )
            .await;
            // Nothing else reads this result until shutdown, so a
            // session that never came up would otherwise go unreported.
            if let Err(e) = &res {
                tracing::error!("web: connection error: {:#}", e);
            }
            // `status` should stop claiming a live SPICE session the
            // moment the orchestrator returns.
            spice_connected_for_conn.store(false, Ordering::Relaxed);
            res
        });

        // The forwarder exits when the renderer drops its sender on
        // session shutdown. `Lagged` means a slow subscriber missed N
        // events; the mirror task marks every surface fully damaged
        // and continues rather than tearing the session down. If lag
        // becomes a real operational problem, revisit it with a larger
        // broadcast capacity or a backpressure scheme.
        let event_bus_handles = event_bus.start(event_rx_mpsc, "web");

        // Build state with the channel handles populated and
        // run the HTTP server. When the server exits (Ctrl+C
        // raised SHUTDOWN_REQUESTED, or axum::serve errored)
        // we tear the rest down before returning.
        //
        // The cursor relay runs against the same
        // `bridge_slot` the signalling handler installs into. Its bus
        // subscription was taken before the session was spawned; see
        // the comment there.
        // Control socket, when asked for. Web mode can host one for
        // the same reason headless can: everything the server needs
        // -- an event bus, an input sender, the surface mirror --
        // already exists here. It was barred from web mode until a
        // browser session during the webrtc-rs 0.20 soak (#312) found
        // four input bugs that a control-socket scenario test would
        // have caught and could not have been written.
        #[cfg(unix)]
        let control_cancel = shakenfist_spice_renderer::CancellationToken::new();
        #[cfg(unix)]
        let control_handle = control_server.map(|(server, clipboard)| {
            let status: Arc<dyn shakenfist_spice_renderer::control::StatusProvider> =
                Arc::new(shakenfist_spice_renderer::SessionStatus::new(
                    spice_connected.clone(),
                    session_state_rx.agent_connected.clone(),
                    surface_mirror.clone(),
                ));
            info!("web: control socket at {}", server.path().display());
            // The digest poller belongs with the socket, not with
            // the mode: it is what turns framebuffer content into
            // the `digest_updated` events the QR scenario tests
            // subscribe to, and headless spawns it for the same
            // reason. Spawned inside this closure rather than
            // beside it so an ordinary browser session -- no socket
            // -- does not pay to decode QR out of every frame.
            //
            // Without this, `subscribe` on `digest_updated` returned
            // success in web mode and then delivered nothing, which
            // is the worst shape a gap can take.
            #[cfg(feature = "digest-decode")]
            let _digest_handle = shakenfist_spice_renderer::spawn_digest_poller(
                surface_mirror.clone(),
                event_broadcast_tx.clone(),
                cancel.clone(),
            );
            let handles = shakenfist_spice_renderer::control::SessionHandles {
                input_tx: input_tx_for_control,
                // Web mode starts the inputs channel with paste
                // disabled (see the session spawn above), so a
                // control-socket paste cannot type here.
                paste_enabled: false,
                surface_mirror: surface_mirror.clone(),
                clipboard,
                resize_tx: resize_tx_for_control,
                display_snapshot: display_snapshot.clone(),
                playback_snapshot: playback_snapshot.clone(),
            };
            shakenfist_spice_renderer::spawn_control_socket(
                server,
                status,
                event_broadcast_tx.clone(),
                session_state_rx.agent_connected.clone(),
                handles,
                control_cancel.clone(),
            )
        });

        let cursor_mirror = surface_mirror.clone();
        let state = Arc::new(crate::web::WebState::with_channels(
            input_tx,
            resize_tx,
            session_state_rx.mouse_mode.clone(),
            surface_mirror,
            active_opus_tx,
            udp_bind,
            ice_servers,
        ));
        // Drain the outbound control queue onto whichever bridge is
        // installed. One writer for the process, like the relays that
        // feed it: the queue outlives any single browser connection.
        let control_rx = state
            .control_rx
            .lock()
            .await
            .take()
            .expect("control queue receiver is taken exactly once, here");
        let control_writer_handle = tokio::spawn(crate::web::control::run_control_writer(
            control_rx,
            state.bridge_slot.clone(),
        ));
        let cursor_handle = tokio::spawn(crate::web::cursor::run_cursor_relay(
            cursor_event_rx,
            state.control_tx.clone(),
            cursor_mirror,
        ));
        let notification_handle = tokio::spawn(crate::web::notifications::run_notification_relay(
            notification_event_rx,
            notifications_sink,
        ));
        let mouse_mode_handle = tokio::spawn(crate::web::inputs::run_mouse_mode_tracker(
            session_state_rx.mouse_mode,
            state.control_tx.clone(),
        ));

        // Spawn the bridge reaper. It watches the
        // active bridge's dead signal and tears down the bridge
        // + encoder + audio pump when the browser disconnects.
        // The SPICE session is left untouched. The handle is
        // retained so the reaper can be aborted in the shutdown
        // path after axum::serve returns.
        let reaper_handle = tokio::spawn(crate::web::lifecycle::run_bridge_reaper(state.clone()));

        // Load the optional TLS config before binding. Clap's `requires =`
        // enforces both-or-neither, so seeing one flag without the other
        // here would already have been rejected at parse time.
        let tls_config = match (&web_tls_cert, &web_tls_key) {
            (Some(cert), Some(key)) => Some(crate::web::server::load_tls_config(cert, key).await?),
            _ => None,
        };

        let server_result = match tls_config {
            Some(cfg) => {
                crate::web::server::run_with_tls(state.clone(), &web_host, web_port, cfg).await
            }
            None => crate::web::run(state.clone(), &web_host, web_port).await,
        };

        // Explicit bridge close. After axum::serve returns (Ctrl+C raised
        // SHUTDOWN_REQUESTED, or axum errored), close any active bridge so
        // DTLS/SRTP tears down cleanly before the runtime drops. Use a
        // 2-second ceiling so a wedged bridge cannot block shutdown
        // indefinitely.
        tracing::info!("web: HTTP server drained");
        {
            let bridge = {
                let mut slot = state.bridge_slot.lock().await;
                slot.take()
            };
            if let Some(b) = bridge {
                tracing::info!("web: closing active bridge before exit");
                let _ = tokio::time::timeout(std::time::Duration::from_secs(2), b.close()).await;
            }
        }
        {
            let mut enc = state.encoder.lock().await;
            tokio::time::timeout(std::time::Duration::from_secs(2), enc.stop())
                .await
                .ok();
        }
        reaper_handle.abort();

        // Server exited; ensure the cancel flag is up so the
        // renderer notices on its next 100 ms tick. The cancel
        // bridge above is doing this already if SHUTDOWN_REQUESTED
        // is set; this is the belt-and-braces case where the
        // server returned for an unrelated reason.
        cancel.store(true, Ordering::Relaxed);
        cancel_bridge_handle.abort();
        // Give the renderer a brief window to unwind cleanly.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), connection_handle).await;
        // Cancel rather than abort, and wait: the control server
        // unlinks its socket file on the way out, and an abort would
        // leave it behind for the next launch to trip over. Same
        // shape as the headless teardown.
        #[cfg(unix)]
        if let Some(handle) = control_handle {
            control_cancel.cancel();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
        }

        event_bus_handles.forwarder.abort();
        event_bus_handles.mirror.abort();
        cursor_handle.abort();
        notification_handle.abort();
        mouse_mode_handle.abort();
        control_writer_handle.abort();

        server_result
    });

    // Close capture session on the host side and wait for the
    // writers, mirroring `run_headless`.
    if let Some(ref capture) = capture {
        capture.close_and_wait();
    }

    result
}

#[cfg(feature = "gui")]
fn run_gui(
    config: Config,
    args: &Args,
    virtual_disks: Vec<VirtualDiskConfig>,
    share_dir: Option<ShareDirConfig>,
    capture: Option<Arc<CaptureSession>>,
    pedantic_config: Option<PedanticConfig>,
    obey_guest_size: bool,
) -> Result<()> {
    info!("Starting GUI");

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([800.0, 600.0])
            .with_resizable(true),
        ..Default::default()
    };

    let cadence = args.cadence;
    let monitors = args.monitors;
    // `--paste-text` requires `--headless`, so it never reaches here.
    let enable_paste = args.enable_paste_as_keystrokes;
    let paste_char_delay_ms = args.paste_char_delay_ms;
    let bug_report_dir = args.bug_report_dir.clone();
    let debug_single_thread_runtime = args.debug_single_thread_runtime;
    let auto_snapshot_interval = args.auto_snapshot_interval;
    let auto_snapshot_cap = args.auto_snapshot_cap;
    let h264 = args.h264_offer();
    let image_cache_cap_bytes = mib_to_usize_bytes(args.image_cache_cap_mib);
    let glz_dictionary_cap_bytes = mib_to_usize_bytes(args.glz_dictionary_cap_mib);
    let preferred_compression = args.preferred_compression.wire_value();

    if let Some(interval) = auto_snapshot_interval {
        if interval < 10 {
            tracing::warn!(
                "auto-snapshot: --auto-snapshot-interval {} is below the recommended \
                 minimum of 10 s (BugReport::new samples metrics for ~2 s; \
                 shorter intervals cause overlapping samples)",
                interval
            );
        }
    }

    // The app's connection threads are detached and each holds a
    // clone of the capture session, so the last `Arc` can outlive
    // `run_native`. Keep one here to wait on the writers explicitly.
    let capture_for_exit = capture.clone();

    let result = eframe::run_native(
        "Ryll - SPICE Client",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(app::RyllApp::new(
                cc,
                config,
                cadence,
                enable_paste,
                paste_char_delay_ms,
                virtual_disks,
                share_dir,
                capture,
                monitors,
                pedantic_config,
                bug_report_dir,
                obey_guest_size,
                debug_single_thread_runtime,
                auto_snapshot_interval,
                auto_snapshot_cap,
                h264,
                image_cache_cap_bytes,
                glz_dictionary_cap_bytes,
                preferred_compression,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe error: {}", e));

    if let Some(ref capture) = capture_for_exit {
        capture.close_and_wait();
    }

    result
}

/// The tracing directive a session logs under.
struct LogDirective {
    /// The directive handed to every `EnvFilter` the session builds.
    directive: String,
    /// Whether `directive` came from `RUST_LOG` rather than from
    /// `--verbose`'s default. The session says which, because
    /// `RUST_LOG` thins /tmp/ryll.log as well as stderr and an
    /// inherited one is easy to forget.
    from_rust_log: bool,
    /// The `RUST_LOG` value that was set but could not be parsed,
    /// with the parse error, so the session can say it is logging
    /// under something else. `None` when `RUST_LOG` was unset,
    /// empty, or usable.
    rejected: Option<(String, String)>,
}

/// The level everything not named in a `RUST_LOG` logs at, when the
/// value names no level of its own; see [`log_directive`].
const RUST_LOG_BASE_LEVEL: &str = "info";

/// ryll's own log targets -- the workspace crates -- which are the
/// only ones `--verbose` turns up to debug.
///
/// A target is the crate's module path, so these carry underscores
/// where the package names carry hyphens.
///
/// `--verbose` names these rather than raising every target, because
/// a dependency's log record can carry bytes ryll never holds. ryll
/// sanitises server- and guest-supplied text where it reads it, but a
/// crate that logs such a string formats the line itself: the
/// embedded WebDAV server logs the decoded request path, and a
/// refused method's raw URI, at debug, and neither has passed through
/// ryll. A directive that admits a foreign target at debug therefore
/// puts text ryll cannot sanitise into ryll's own log, where an
/// escape sequence drives the operator's terminal and a bidi override
/// reorders the line. Holding dependencies at [`RUST_LOG_BASE_LEVEL`]
/// is the only lever ryll has over that, so widening this back to a
/// bare `debug` for convenience gives the protection away.
const RYLL_LOG_TARGETS: &[&str] = &[
    "ryll",
    "shakenfist_spice_compression",
    "shakenfist_spice_protocol",
    "shakenfist_spice_rdp",
    "shakenfist_spice_renderer",
    "shakenfist_spice_usbredir",
    "shakenfist_spice_webrtc",
];

/// The directive `--verbose` means: [`RUST_LOG_BASE_LEVEL`]
/// everywhere, and debug for each of [`RYLL_LOG_TARGETS`].
fn verbose_directive() -> String {
    let mut directive = String::from(RUST_LOG_BASE_LEVEL);
    for target in RYLL_LOG_TARGETS {
        directive.push(',');
        directive.push_str(target);
        directive.push_str("=debug");
    }
    directive
}

/// Whether a `RUST_LOG` value sets a level for every target, rather
/// than only for the targets (or spans) it names.
///
/// `EnvFilter` disables everything a directive set does not match, so
/// `RUST_LOG=shakenfist_spice_webrtc=debug` on its own turns off every
/// other target -- ryll's included. A bare level (`info`, `WARN`, `3`)
/// is what sets the rest; a span directive such as `[connect]=debug`
/// has no target but only applies inside that span, so it does not.
fn sets_a_global_level(rust_log: &str) -> bool {
    rust_log.split(',').any(|d| {
        d.trim()
            .parse::<tracing_subscriber::filter::LevelFilter>()
            .is_ok()
    })
}

/// Choose the tracing directive: `RUST_LOG` when it is set and
/// parses, otherwise what `--verbose` means -- debug for ryll's own
/// targets and [`RUST_LOG_BASE_LEVEL`] for everything else, as
/// [`verbose_directive`] builds it.
///
/// An empty or whitespace-only `RUST_LOG` is treated as unset, which
/// is how the shell leaves it after `RUST_LOG= ryll ...`. A value
/// that does not parse is reported rather than used: `EnvFilter`
/// would otherwise accept the directives it understood and silently
/// drop the rest, which reads as a logging bug rather than a typo.
///
/// A value that names only targets is turned up from
/// [`RUST_LOG_BASE_LEVEL`] rather than from silence:
/// `RUST_LOG=shakenfist_spice_webrtc=debug` means debug there and
/// info everywhere else. Taken literally it would switch off every
/// other target, including ryll's own warnings and the startup line
/// that says which directive is in force -- the one line written to
/// explain a log that is thinner than expected. The base is info
/// even under `--verbose`, because `RUST_LOG` is there to narrow:
/// debug everywhere is what it replaces. A value that wants the rest
/// quieter says so with a level of its own (`warn,ryll=debug`).
///
/// A `RUST_LOG` is used as given, so `RUST_LOG=debug` still turns on
/// every target including dependencies. That is an operator asking
/// for it on purpose and stays the escape hatch; what it admits is
/// described with [`RYLL_LOG_TARGETS`].
fn log_directive(verbose: bool, rust_log: Option<&str>) -> LogDirective {
    let default_directive = if verbose {
        verbose_directive()
    } else {
        RUST_LOG_BASE_LEVEL.to_string()
    };
    match rust_log.map(str::trim).filter(|v| !v.is_empty()) {
        Some(value) => match tracing_subscriber::EnvFilter::builder().parse(value) {
            Ok(_) => LogDirective {
                directive: if sets_a_global_level(value) {
                    value.to_string()
                } else {
                    format!("{},{}", RUST_LOG_BASE_LEVEL, value)
                },
                from_rust_log: true,
                rejected: None,
            },
            Err(e) => LogDirective {
                directive: default_directive,
                from_rust_log: false,
                rejected: Some((value.to_string(), e.to_string())),
            },
        },
        None => LogDirective {
            directive: default_directive,
            from_rust_log: false,
            rejected: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_log_unset_uses_the_verbose_directive() {
        let quiet = log_directive(false, None);
        assert_eq!(quiet.directive, "info");
        assert!(quiet.rejected.is_none());

        // `--verbose` is still all of ryll at debug; what it no
        // longer does is raise the dependency tree with it.
        let verbose = log_directive(true, None);
        assert_eq!(verbose.directive, verbose_directive());
        // Pinned literally as well as against the helper, which an
        // assertion comparing the two cannot do: the base level is
        // what holds every unnamed target down.
        assert!(
            verbose.directive.starts_with("info,"),
            "{}",
            verbose.directive
        );
        assert!(verbose.rejected.is_none());

        assert!(!quiet.from_rust_log);
        assert!(!verbose.from_rust_log);
    }

    #[test]
    fn rust_log_narrows_to_one_crate() {
        // The case #313 was filed for: debug from one crate without
        // debug from the whole dependency tree.
        for verbose in [false, true] {
            let chosen = log_directive(verbose, Some("info,shakenfist_spice_webrtc=debug"));
            assert_eq!(
                chosen.directive, "info,shakenfist_spice_webrtc=debug",
                "verbose={verbose}"
            );
            assert!(chosen.rejected.is_none(), "verbose={verbose}");
            // What the startup line reports: a directive from the
            // environment, which also thins /tmp/ryll.log.
            assert!(chosen.from_rust_log, "verbose={verbose}");
        }
    }

    #[test]
    fn a_target_only_rust_log_keeps_info_everywhere_else() {
        // `EnvFilter` would switch off every target the value does not
        // name -- ryll's own logs, and the startup line that says
        // which directive is in force, among them.
        for verbose in [false, true] {
            for (value, expected) in [
                (
                    "shakenfist_spice_webrtc=debug",
                    "info,shakenfist_spice_webrtc=debug",
                ),
                ("ryll=trace,webrtc=debug", "info,ryll=trace,webrtc=debug"),
                ("[connect]=debug", "info,[connect]=debug"),
            ] {
                let chosen = log_directive(verbose, Some(value));
                assert_eq!(chosen.directive, expected, "verbose={verbose} {value:?}");
                assert!(chosen.from_rust_log, "verbose={verbose} {value:?}");
                assert!(chosen.rejected.is_none(), "verbose={verbose} {value:?}");
            }
        }
    }

    #[test]
    fn a_rust_log_with_its_own_level_is_used_as_given() {
        for value in ["warn", "WARN,ryll=debug", "ryll=debug,error", "off", "3"] {
            let chosen = log_directive(true, Some(value));
            assert_eq!(chosen.directive, value, "{value:?}");
            assert!(chosen.from_rust_log, "{value:?}");
        }
    }

    /// Whether an info event from ryll gets through `directive`.
    fn ryll_info_enabled(directive: &str) -> bool {
        enabled_under(
            directive,
            || tracing::enabled!(target: "ryll", tracing::Level::INFO),
        )
    }

    #[test]
    fn the_chosen_directive_lets_ryll_log_at_info() {
        // The property the base level exists for, checked against the
        // filter rather than the string: whatever targets `RUST_LOG`
        // names, ryll's own info lines -- the startup line among them
        // -- still get through.
        for value in [
            "shakenfist_spice_webrtc=debug",
            "[connect]=debug",
            "info,x=debug",
        ] {
            assert!(
                ryll_info_enabled(&log_directive(false, Some(value)).directive),
                "{value:?}"
            );
        }
        // And the probe can tell: taken literally, a target-only value
        // switches ryll off.
        assert!(!ryll_info_enabled("shakenfist_spice_webrtc=debug"));
        // A value that asks for the rest to be quieter is obeyed.
        assert!(!ryll_info_enabled(
            &log_directive(false, Some("warn,x=debug")).directive
        ));
    }

    /// Whether `probe` -- an `enabled!` for one target and level --
    /// gets through `directive`.
    fn enabled_under(directive: &str, probe: impl FnOnce() -> bool) -> bool {
        let subscriber =
            tracing_subscriber::registry().with(tracing_subscriber::EnvFilter::new(directive));
        tracing::subscriber::with_default(subscriber, probe)
    }

    #[test]
    fn verbose_keeps_dependencies_off_debug() {
        // A dependency's log record is formatted by the dependency, so
        // the bytes in it have never passed through ryll's
        // sanitisation. `--verbose` must not raise a foreign target to
        // debug: the embedded WebDAV server logs the decoded request
        // path and a refused method's raw URI there.
        let directive = log_directive(true, None).directive;
        assert!(
            !directive.contains("dav_server"),
            "dav_server should not be named at all: {directive}"
        );
        assert!(
            !enabled_under(&directive, || tracing::enabled!(
                target: "dav_server",
                tracing::Level::DEBUG
            )),
            "{directive}"
        );
        // The base level still applies to it, so a dependency's
        // warnings and errors are not silenced.
        assert!(
            enabled_under(&directive, || tracing::enabled!(
                target: "dav_server",
                tracing::Level::INFO
            )),
            "{directive}"
        );
    }

    /// The `members` of the root workspace manifest, as log targets:
    /// package names with their hyphens turned into the underscores a
    /// module path carries.
    ///
    /// Read at test time rather than written out a second time, so the
    /// list cannot drift in either direction. The other test iterates
    /// the constant, which cannot notice an entry *removed* -- dropping
    /// an entry drops its assertion with it -- and a hand-written copy
    /// here could not notice a crate *added* to the workspace and not
    /// to the constant, which is the case that matters: a new crate
    /// absent from `RYLL_LOG_TARGETS` silently stays at
    /// `RUST_LOG_BASE_LEVEL` under `--verbose`, and nothing else would
    /// say so.
    ///
    /// Parsed by hand: the manifest's `members` is a list of plain
    /// strings, and a TOML dependency for one assertion is not worth
    /// the supply-chain surface.
    fn workspace_log_targets() -> Vec<String> {
        let manifest =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../Cargo.toml"))
                .expect("the workspace manifest is beside the ryll crate");
        let members = manifest
            .split_once("members = [")
            .expect("[workspace] declares members")
            .1
            .split_once(']')
            .expect("the members list is closed")
            .0;
        let targets: Vec<String> = members
            .split('"')
            // The quoted entries are the odd-indexed pieces: the even
            // ones are the commas and whitespace between them.
            .skip(1)
            .step_by(2)
            .map(|member| member.replace('-', "_"))
            .collect();
        assert!(
            !targets.is_empty(),
            "the manifest's members parsed to nothing: {members}"
        );
        targets
    }

    /// `--verbose` turns up exactly the workspace's own crates: no
    /// fewer, which would leave one of ryll's crates quiet, and no
    /// more, which would admit a dependency's unsanitised text into
    /// ryll's log at debug. See [`RYLL_LOG_TARGETS`].
    #[test]
    fn ryll_log_targets_are_the_workspace_crates() {
        // Sorted, so the order of neither list is load-bearing.
        let mut want = workspace_log_targets();
        want.sort_unstable();
        let mut got: Vec<String> = RYLL_LOG_TARGETS.iter().map(|t| (*t).to_owned()).collect();
        got.sort_unstable();
        assert_eq!(got, want);
    }

    #[test]
    fn verbose_puts_every_ryll_target_at_debug() {
        let directive = log_directive(true, None).directive;
        // Iterating the list rather than naming crates means adding a
        // workspace member to it cannot silently skip the assertion.
        for target in RYLL_LOG_TARGETS {
            assert!(
                directive.contains(&format!("{target}=debug")),
                "{target} missing from {directive}"
            );
        }
        // And spot-checked against the filter rather than the string,
        // for the binary crate and the renderer.
        assert!(
            enabled_under(&directive, || tracing::enabled!(
                target: "ryll",
                tracing::Level::DEBUG
            )),
            "{directive}"
        );
        assert!(
            enabled_under(&directive, || tracing::enabled!(
                target: "shakenfist_spice_renderer",
                tracing::Level::DEBUG
            )),
            "{directive}"
        );
    }

    #[test]
    fn the_verbose_directive_parses_as_a_filter() {
        // A syntactically wrong directive would fail at startup
        // rather than here, where `EnvFilter::new` is what runs.
        let directive = verbose_directive();
        assert!(
            tracing_subscriber::EnvFilter::builder()
                .parse(&directive)
                .is_ok(),
            "{directive}"
        );
    }

    #[test]
    fn rust_log_debug_still_admits_dependencies() {
        // The escape hatch: an operator who asks for everything gets
        // everything, dependencies included, and that is deliberate.
        for verbose in [false, true] {
            let chosen = log_directive(verbose, Some("debug"));
            assert_eq!(chosen.directive, "debug", "verbose={verbose}");
            assert!(chosen.from_rust_log, "verbose={verbose}");
            assert!(chosen.rejected.is_none(), "verbose={verbose}");
            assert!(
                enabled_under(&chosen.directive, || tracing::enabled!(
                    target: "dav_server",
                    tracing::Level::DEBUG
                )),
                "verbose={verbose}"
            );
        }
    }

    #[test]
    fn an_empty_rust_log_is_treated_as_unset() {
        for value in ["", "   "] {
            let chosen = log_directive(true, Some(value));
            assert_eq!(chosen.directive, verbose_directive(), "{value:?}");
            assert!(chosen.rejected.is_none(), "{value:?}");
            assert!(!chosen.from_rust_log, "{value:?}");
        }
    }

    #[test]
    fn an_unparseable_rust_log_falls_back_and_is_reported() {
        let chosen = log_directive(false, Some("ryll=nonsense"));
        assert_eq!(chosen.directive, "info");
        assert!(
            !chosen.from_rust_log,
            "a rejected value is not the directive in force"
        );
        let (value, error) = chosen.rejected.expect("the bad value should be reported");
        assert_eq!(value, "ryll=nonsense");
        assert!(!error.is_empty(), "the parse error should be carried too");
    }

    /// The cancel bridge installed by `run_web` mirrors the inline
    /// pattern in `run_headless`: a 100 ms poll loop that flips a
    /// per-attempt `Arc<AtomicBool>` once the process-global
    /// shutdown flag is set. Verify the bridge stays pending while
    /// the flag is false and propagates within ~500 ms once raised.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_bridge_observes_shutdown_flag() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        // Use a private static so the test never touches the
        // process-wide SHUTDOWN_REQUESTED flag.
        static TEST_FLAG: AtomicBool = AtomicBool::new(false);
        TEST_FLAG.store(false, Ordering::SeqCst);

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = cancel.clone();
        let handle =
            tokio::spawn(async move { shutdown_to_cancel_bridge(&TEST_FLAG, cancel_clone).await });

        // Bridge should not flip cancel while the flag is false.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !handle.is_finished(),
            "cancel bridge completed before flag was raised"
        );
        assert!(
            !cancel.load(Ordering::Relaxed),
            "cancel was flipped before the flag was raised"
        );

        // Raise the flag; bridge should flip cancel and exit.
        TEST_FLAG.store(true, Ordering::SeqCst);
        let res = tokio::time::timeout(Duration::from_millis(500), handle).await;
        assert!(
            res.is_ok(),
            "cancel bridge did not return within 500 ms after flag was raised"
        );
        assert!(
            cancel.load(Ordering::Relaxed),
            "cancel was not flipped after the flag was raised"
        );

        TEST_FLAG.store(false, Ordering::SeqCst);
    }
}
