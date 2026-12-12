//! The `--pedantic` observer: configuration, the per-session report cap and
//! the closure that writes a bug report whenever a gap is first seen.

use std::sync::{Arc, Mutex};

use super::BugReport;
use crate::notifications::SharedNotifications;
use crate::snapshot::AppSnapshot;
use crate::traffic::TrafficBuffers;
use shakenfist_spice_renderer::snapshots::ChannelSnapshots;

/// Configuration bundle passed from main.rs into the
/// app constructors when --pedantic is enabled.
#[derive(Debug, Clone)]
pub(crate) struct PedanticConfig {
    pub dir: std::path::PathBuf,
}

/// Cap on the number of pedantic reports per session.
/// Prevents disk-fill if the dedupe key set explodes for
/// some reason.
pub(crate) const PEDANTIC_REPORT_CAP: usize = 50;

impl BugReport {
    /// Build the --pedantic observer closure and register it
    /// with the warn_once registry. Called from
    /// `app::RyllApp::new` (GUI) and `app::run_headless`
    /// after the live handles are built; rely on
    /// `register_gap_observer`'s replay semantics to cover
    /// the window between session start and observer
    /// registration (empirically empty on the current code
    /// paths; replay catches anything that slips in).
    ///
    /// Spawns a tokio task per new gap so the firing thread
    /// (usually a channel task) never blocks on disk I/O or
    /// metrics sampling.
    pub(crate) fn register_pedantic_observer(
        config: PedanticConfig,
        target: String,
        traffic: Arc<TrafficBuffers>,
        channel_snapshots: ChannelSnapshots, // cheap Clone (4 Arcs)
        app_snapshot: Arc<Mutex<AppSnapshot>>,
        notifications: SharedNotifications,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = Arc::new(config.dir);
        let host = Arc::new(target);
        let counter = Arc::new(AtomicUsize::new(0));

        let dir_for_log = dir.clone();

        shakenfist_spice_protocol::logging::register_gap_observer(Arc::new(
            move |key: &'static str| {
                let n = counter.fetch_add(1, Ordering::SeqCst);
                if n >= PEDANTIC_REPORT_CAP {
                    return;
                }
                let dir = dir.clone();
                let host = host.clone();
                let traffic = traffic.clone();
                let snaps = channel_snapshots.clone();
                let app_snap = app_snapshot.clone();
                let notifs = notifications.clone();
                let key_str = key.to_string();
                tokio::spawn(async move {
                    // metrics::sample blocks for its sample window; run it on a
                    // dedicated thread so the tokio executor is not stalled.
                    let metrics = tokio::task::spawn_blocking(|| {
                        shakenfist_spice_renderer::metrics::sample(std::time::Duration::from_secs(
                            1,
                        ))
                    })
                    .await
                    .unwrap_or_else(|_| {
                        shakenfist_spice_renderer::metrics::RuntimeMetrics::unavailable(
                            "spawn_blocking panicked during metrics sample",
                        )
                    });
                    // Pedantic observers fire synchronously on the
                    // gap event, so trigger-time and submit-time are
                    // the same moment; None lets `assemble()` default
                    // the triggered_* metadata fields to submit time.
                    match BugReport::write_pedantic(
                        &dir, &key_str, &host, &traffic, &snaps, &app_snap, &notifs, metrics, None,
                    ) {
                        Ok(path) => tracing::info!("pedantic: wrote {}", path.display()),
                        Err(e) => {
                            tracing::warn!("pedantic: write failed for {}: {}", key_str, e)
                        }
                    }
                });
            },
        ));

        tracing::info!(
            "pedantic mode enabled; reports will land in {}",
            dir_for_log.display()
        );
    }
}
