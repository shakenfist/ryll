//! Assembling a bug report: gathering the session snapshot, the channel
//! state, the screenshots, the notifications and the traffic pcap into a
//! `BugReport` ready to be written out.
//!
//! `new` samples runtime metrics inline, which blocks the calling thread
//! for two seconds; `assemble` is the inner implementation that takes a
//! caller-supplied sample instead.
//!
//! `new` and `set_window_screenshot` are reached only from the eframe
//! GUI's "save bug report" affordance, so a `--no-default-features`
//! build gates their callers out and warns dead code on them.  Suppress
//! that at the module level only on slim builds so the code stays
//! compiled (and therefore type-checked) without poisoning
//! `-D warnings`.

#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use std::sync::Mutex;
use std::time::Duration;

use tracing::debug;

use super::{
    chrono_now, encode_png, encode_region_png, BugReport, BugReportType, ReportMetadata,
    ReportRegion, TriggerTimestamps,
};
use crate::notifications::NotificationStore;
use crate::snapshot::AppSnapshot;
use crate::traffic::{report_pcap_budget, TrafficBuffers, REPORT_OVERHEAD_BYTES};
use shakenfist_spice_renderer::metrics::RuntimeMetrics;
use shakenfist_spice_renderer::snapshots::ChannelSnapshots;

impl BugReport {
    /// Assemble a bug report from the available data.
    ///
    /// Note: this function samples runtime metrics over a 2-second
    /// window before assembling the rest of the report, and that
    /// sample blocks the calling thread outright.  Callers must run
    /// it somewhere a two-second stall is harmless: the tokio paths
    /// wrap it in `spawn_blocking`, and the GUI submit path samples
    /// on its own worker thread and calls `assemble` directly
    /// rather than coming through here.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        report_type: BugReportType,
        description: String,
        region: Option<ReportRegion>,
        target: &str,
        traffic: &TrafficBuffers,
        channel_snapshots: &ChannelSnapshots,
        app_snapshot: &Mutex<AppSnapshot>,
        notifications: &Mutex<NotificationStore>,
        surface_pixels: Option<(&[u8], u32, u32)>,
        trigger: Option<TriggerTimestamps>,
        precomputed_screenshot_png: Option<Vec<u8>>,
    ) -> anyhow::Result<Self> {
        // 0. Sample runtime metrics first (blocks for 2 seconds).
        //    This runs before the rest of the report is assembled so
        //    the CPU% numbers reflect the system state at the moment
        //    the user triggered the report, not after all the JSON
        //    serialisation work has run.
        let runtime_metrics = shakenfist_spice_renderer::metrics::sample(Duration::from_secs(2));
        Self::assemble(
            report_type,
            description,
            region,
            target,
            traffic,
            channel_snapshots,
            app_snapshot,
            notifications,
            surface_pixels,
            runtime_metrics,
            trigger,
            precomputed_screenshot_png,
        )
    }

    /// Assemble a bug report with a caller-supplied `RuntimeMetrics`.
    ///
    /// This is the inner implementation used by `new()` (which
    /// samples real metrics inline), by callers that took the
    /// sample on another thread first (the GUI submit path), and by
    /// tests (which inject a stub to avoid a 2-second sleep).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble(
        report_type: BugReportType,
        description: String,
        region: Option<ReportRegion>,
        target: &str,
        traffic: &TrafficBuffers,
        channel_snapshots: &ChannelSnapshots,
        app_snapshot: &Mutex<AppSnapshot>,
        notifications: &Mutex<NotificationStore>,
        surface_pixels: Option<(&[u8], u32, u32)>,
        runtime_metrics: RuntimeMetrics,
        trigger: Option<TriggerTimestamps>,
        precomputed_screenshot_png: Option<Vec<u8>>,
    ) -> anyhow::Result<Self> {
        // 1. Session snapshot (AppSnapshot)
        let mut session = app_snapshot.lock().expect("lock poisoned").clone();
        session.uptime_secs = traffic.elapsed().as_secs_f64();
        let session_json = serde_json::to_string_pretty(&session)?;

        // 2. Channel state snapshot — pick the channel from
        // report_type.channel_name() and delegate the
        // lock/clone/serialise to ChannelSnapshots'
        // snapshot_json_for helper. Special cases:
        //   - Usb: no dedicated snapshot (pcap only); emit "{}".
        //   - AutoSnapshot: channel_name() returns "all", which
        //     snapshot_json_for handles by merging every channel's
        //     state into a single JSON object — gives the full
        //     session picture in one zip.
        // TODO: Connection reports (BugReportType::Connection) today only
        // include MainSnapshot. UsbredirSnapshot and WebdavSnapshot
        // carry diagnostic fields too, so a Connection report could also
        // surface those when a usbredir/webdav channel disconnect was
        // implicated. Whether to do so is a UI decision deferred to the
        // operator. (PlaybackSnapshot has its own report type, Audio.)
        let channel_state_json = match &report_type {
            BugReportType::Usb => "{}".to_string(),
            _ => {
                let name = report_type.channel_name();
                channel_snapshots
                    .snapshot_json_for(name)
                    .unwrap_or_else(|| {
                        // Defensive: channel_name() can return
                        // "display" / "main" / etc. as
                        // fallbacks; snapshot_json_for covers
                        // all of those. This arm fires only
                        // if a future channel_name() variant
                        // returns an unknown name.
                        channel_snapshots
                            .snapshot_json_for("display")
                            .expect("display snapshot must exist")
                    })?
            }
        };

        // 3. Notifications snapshot
        let notifications_snapshot = notifications
            .lock()
            .map(|s| s.snapshot())
            .unwrap_or_default();
        let notifications_json = serde_json::to_string_pretty(&notifications_snapshot)?;

        let channel_name = report_type.channel_name();

        // 4. PNG screenshot (display reports only). Prefer a
        //    precomputed PNG from the trigger-time encoder thread
        //    over re-encoding the live surface at submit time; fall
        //    back to a live encode when the background thread was
        //    never spawned (e.g. pedantic observer path) or hasn't
        //    produced bytes yet.
        //
        //    Non-Display submissions drop the precomputed PNG on
        //    the floor. The policy is to always *capture* on dialog
        //    open and only *include* the PNG when the user actually
        //    submits a Display report.
        let screenshot_png = if report_type == BugReportType::Display {
            if let Some(bytes) = precomputed_screenshot_png {
                Some(bytes)
            } else if let Some((pixels, w, h)) = surface_pixels {
                Some(encode_png(pixels, w, h)?)
            } else {
                None
            }
        } else {
            None
        };

        // 4b. Region crop PNG (Display reports with a non-empty
        //     region only). Cropped from the submit-time surface
        //     pixels, deliberately *not* from the precomputed
        //     trigger PNG — the trigger surface may have been a
        //     different size, and the region coordinates are in
        //     submit-time surface space.
        let screenshot_region_png = if report_type == BugReportType::Display {
            match (&region, surface_pixels) {
                (Some(r), Some((pixels, w, h))) => encode_region_png(pixels, w, h, r)?,
                _ => None,
            }
        } else {
            None
        };

        // 5. Pcap traffic for the affected channel, last, so it gets
        //    what the other files leave of REPORT_TARGET_BYTES. The
        //    newest traffic is kept. AutoSnapshot uses channel_name
        //    "all" → all six channels merged into one pcap stream.
        let metrics_json_len = serde_json::to_string_pretty(&runtime_metrics)?.len();
        let other_bytes = session_json.len()
            + channel_state_json.len()
            + notifications_json.len()
            + metrics_json_len
            + screenshot_png.as_ref().map_or(0, Vec::len)
            + screenshot_region_png.as_ref().map_or(0, Vec::len)
            + REPORT_OVERHEAD_BYTES;
        let pcap_budget = report_pcap_budget(other_bytes);
        let drained = if channel_name == "all" {
            traffic.drain_all_pcap_within(pcap_budget)
        } else {
            traffic.drain_channel_pcap_within(channel_name, pcap_budget)
        };
        let (pcap_bytes, traffic_capture) = match drained {
            Some((bytes, summary)) => {
                if summary.truncated {
                    debug!(
                        "bugreport: kept the newest {} bytes of {} traffic, leaving out {} older packets",
                        summary.written_bytes, channel_name, summary.packets_omitted
                    );
                }
                (Some(bytes), Some(summary))
            }
            None => (None, None),
        };

        // 6. Report metadata. When the caller did not supply explicit
        //    trigger timestamps, substitute the submit-time values so
        //    downstream tooling can treat the fields as always present.
        //    Single `chrono_now()` call means the fallback string is
        //    byte-identical to `timestamp`.
        let submit_iso = chrono_now();
        let submit_uptime = session.uptime_secs;
        let (triggered_at, triggered_uptime_secs) = match trigger {
            Some(t) => (t.triggered_at, t.triggered_uptime_secs),
            None => (submit_iso.clone(), submit_uptime),
        };
        let metadata = ReportMetadata {
            ryll_version: env!("CARGO_PKG_VERSION").to_string(),
            ryll_git_sha: env!("RYLL_GIT_SHA").to_string(),
            platform_os: std::env::consts::OS.to_string(),
            platform_arch: std::env::consts::ARCH.to_string(),
            channel: channel_name.to_string(),
            report_type,
            description,
            region,
            timestamp: submit_iso,
            target: target.to_string(),
            session_uptime_secs: submit_uptime,
            triggered_at,
            triggered_uptime_secs,
            traffic_capture,
        };
        let metadata_json = serde_json::to_string_pretty(&metadata)?;

        Ok(BugReport {
            metadata_json,
            session_json,
            channel_state_json,
            pcap_bytes,
            screenshot_png,
            screenshot_region_png,
            window_screenshot_png: None,
            runtime_metrics,
            notifications_json,
        })
    }

    /// Add a PNG of ryll's whole window, written as
    /// `window-screenshot.png`.
    pub(crate) fn set_window_screenshot(&mut self, png: Vec<u8>) {
        self.window_screenshot_png = Some(png);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{OpenUiElement, UiChange, UiSnapshot, UiState};
    use crate::testsupport::{
        entry_names, entry_text, expected_entries, stub_metrics, temp_dir, zip_entry_bytes,
        TestSources,
    };
    use serde_json::json;

    #[test]
    fn test_bug_report_assemble_display() {
        let src = TestSources::new();

        // 2x2 red RGBA pixels
        let pixels = vec![
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];

        let report = BugReport::assemble(
            BugReportType::Display,
            "corruption test".to_string(),
            Some(ReportRegion {
                left: 0,
                top: 0,
                right: 2,
                bottom: 2,
            }),
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            Some((&pixels, 2, 2)),
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        // Write zip to a temp directory
        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();
        assert!(path.exists());

        // Open and verify contents
        let names = entry_names(&path);
        assert_eq!(
            names,
            expected_entries(&[
                "metadata.json",
                "session.json",
                "channel-state.json",
                "traffic.pcap",
                "screenshot.png",
                "screenshot-region.png",
                "notifications.json",
                "runtime-metrics.json",
            ])
        );

        // Verify metadata contains expected fields
        {
            let meta_str = entry_text(&path, "metadata.json");
            assert!(meta_str.contains("\"report_type\": \"Display\""));
            assert!(meta_str.contains("\"description\": \"corruption test\""));
        }

        // Verify screenshot starts with PNG magic
        {
            let png_bytes = zip_entry_bytes(&path, "screenshot.png");
            assert_eq!(&png_bytes[..4], b"\x89PNG");
        }
    }

    // When no explicit TriggerTimestamps are supplied, assemble()
    // must default the new fields to the submit-time values so
    // downstream tooling can treat them as always present.
    #[test]
    fn test_bug_report_assemble_defaults_trigger_to_submit() {
        let src = TestSources::new();

        let report = BugReport::assemble(
            BugReportType::Input,
            "no trigger supplied".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        let meta: serde_json::Value = serde_json::from_str(&report.metadata_json).unwrap();
        let submit_iso = meta["timestamp"].as_str().unwrap();
        let submit_uptime = meta["session_uptime_secs"].as_f64().unwrap();
        assert_eq!(meta["triggered_at"].as_str().unwrap(), submit_iso);
        assert_eq!(
            meta["triggered_uptime_secs"].as_f64().unwrap(),
            submit_uptime
        );
    }

    // An explicit TriggerTimestamps must surface verbatim in the
    // metadata without being overwritten by the submit-time values.
    #[test]
    fn test_bug_report_assemble_propagates_explicit_trigger() {
        let src = TestSources::new();

        let trigger = TriggerTimestamps {
            triggered_at: "2020-01-01T00:00:00Z".to_string(),
            triggered_uptime_secs: 1.5,
        };

        let report = BugReport::assemble(
            BugReportType::Input,
            "explicit trigger".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            Some(trigger),
            None,
        )
        .unwrap();

        let meta: serde_json::Value = serde_json::from_str(&report.metadata_json).unwrap();
        assert_eq!(
            meta["triggered_at"].as_str().unwrap(),
            "2020-01-01T00:00:00Z"
        );
        assert_eq!(meta["triggered_uptime_secs"].as_f64().unwrap(), 1.5);
        // The submit-time fields must not have been clobbered by the
        // explicit trigger values.
        assert_ne!(meta["timestamp"].as_str().unwrap(), "2020-01-01T00:00:00Z");
    }

    // When the caller supplies a precomputed PNG, assemble() must
    // use those bytes verbatim rather than re-encoding the live
    // surface pixels. This is the trigger-snapshot hot path: the
    // background thread produces the PNG and the submit path uses
    // it as-is instead of encoding the potentially-changed surface.
    #[test]
    fn test_bug_report_uses_precomputed_png_when_provided() {
        let src = TestSources::new();

        // Raw 2x2 RGBA that would produce a very different PNG if
        // re-encoded vs. the sentinel bytes we hand in.
        let raw = vec![
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        // Sentinel bytes: not a valid PNG, but we're proving they
        // reach the zip untouched.
        let sentinel = b"sentinel-precomputed-png-bytes".to_vec();

        let report = BugReport::assemble(
            BugReportType::Display,
            "precomputed png path".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            Some((&raw, 2, 2)),
            stub_metrics(),
            None,
            Some(sentinel.clone()),
        )
        .unwrap();

        assert_eq!(report.screenshot_png.as_deref(), Some(sentinel.as_slice()));
    }

    // Regression: when no precomputed PNG is supplied, assemble()
    // still encodes the live surface pixels. This is the fallback
    // path used when the background encoder never ran (pedantic
    // observers, tests) or hasn't finished by submit time.
    #[test]
    fn test_bug_report_falls_back_to_live_encoding_when_no_precomputed_png() {
        let src = TestSources::new();

        let raw = vec![
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];

        let report = BugReport::assemble(
            BugReportType::Display,
            "live encode fallback".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            Some((&raw, 2, 2)),
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        let png = report
            .screenshot_png
            .expect("screenshot.png was not encoded");
        assert_eq!(&png[..4], b"\x89PNG");
    }

    // Non-Display submissions must drop any precomputed PNG on the
    // floor. Policy is "always capture on dialog open, only include
    // the PNG when the submitted type is Display".
    #[test]
    fn test_bug_report_drops_precomputed_png_for_non_display() {
        let src = TestSources::new();

        let sentinel = b"sentinel-precomputed-png-bytes".to_vec();

        let report = BugReport::assemble(
            BugReportType::Input,
            "non-display drops png".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            None,
            Some(sentinel),
        )
        .unwrap();

        assert!(report.screenshot_png.is_none());
    }

    // When a Display report carries a region, the zip gets a
    // second PNG cropped from the submit-time surface.
    #[test]
    fn test_bug_report_writes_region_crop_when_region_present() {
        let src = TestSources::new();

        // 2x2 RGBA — enough to produce a non-empty crop.
        let pixels = vec![
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];

        let report = BugReport::assemble(
            BugReportType::Display,
            "region crop test".to_string(),
            Some(ReportRegion {
                left: 0,
                top: 0,
                right: 2,
                bottom: 2,
            }),
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            Some((&pixels, 2, 2)),
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();

        let names = entry_names(&path);
        assert!(names.contains(&"screenshot.png".to_string()));
        assert!(names.contains(&"screenshot-region.png".to_string()));

        let region_bytes = zip_entry_bytes(&path, "screenshot-region.png");
        assert_eq!(&region_bytes[..4], b"\x89PNG");
    }

    // Display report without a region: only the full screenshot.
    #[test]
    fn test_bug_report_no_region_crop_without_region() {
        let src = TestSources::new();

        let pixels = vec![
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];

        let report = BugReport::assemble(
            BugReportType::Display,
            "no region".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            Some((&pixels, 2, 2)),
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        assert!(report.screenshot_png.is_some());
        assert!(report.screenshot_region_png.is_none());
    }

    // Non-Display reports never carry a region crop, even if a
    // caller wrongly passes a region. Belt-and-braces for the
    // report-type guard in `assemble`.
    #[test]
    fn test_bug_report_no_region_crop_for_non_display() {
        let src = TestSources::new();

        let report = BugReport::assemble(
            BugReportType::Input,
            "buggy caller set a region on an Input report".to_string(),
            Some(ReportRegion {
                left: 0,
                top: 0,
                right: 2,
                bottom: 2,
            }),
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        assert!(report.screenshot_png.is_none());
        assert!(report.screenshot_region_png.is_none());
    }

    #[test]
    fn test_bug_report_assemble_input() {
        let src = TestSources::new();

        let report = BugReport::assemble(
            BugReportType::Input,
            "keyboard not working".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();
        assert!(path.exists());

        let names = entry_names(&path);
        assert!(names.contains(&"metadata.json".to_string()));
        assert!(names.contains(&"session.json".to_string()));
        assert!(names.contains(&"channel-state.json".to_string()));
        // No screenshot for input reports
        assert!(!names.contains(&"screenshot.png".to_string()));
    }

    #[test]
    fn test_bug_report_assemble_ui() {
        let open = UiState {
            at_secs: 41.5,
            open: vec![OpenUiElement {
                element: "notifications_panel",
                opened_at_secs: 40.25,
            }],
            ..Default::default()
        };
        let src = TestSources {
            app_snapshot: Mutex::new(AppSnapshot {
                ui: Some(UiSnapshot {
                    updates_seen: 3,
                    now: open.clone(),
                    at_report_trigger: Some(open),
                    recent_changes: vec![UiChange {
                        at_secs: 40.25,
                        element: "notifications_panel",
                        open: true,
                    }],
                }),
                ..Default::default()
            }),
            ..TestSources::new()
        };
        let guest_png = encode_png(&[0, 0, 0, 255], 1, 1).unwrap();

        let mut report = BugReport::assemble(
            BugReportType::Ui,
            "notifications panel opened unasked".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            None,
            Some(guest_png),
        )
        .unwrap();
        let window_png = encode_png(&[255, 255, 255, 255], 1, 1).unwrap();
        report.set_window_screenshot(window_png.clone());

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();

        let names = entry_names(&path);
        // The whole window, not the guest surface.
        assert!(names.contains(&"window-screenshot.png".to_string()));
        assert!(!names.contains(&"screenshot.png".to_string()));
        let written = zip_entry_bytes(&path, "window-screenshot.png");
        assert_eq!(written, window_png);

        let metadata = entry_text(&path, "metadata.json");
        let metadata: serde_json::Value = serde_json::from_str(&metadata).unwrap();
        assert_eq!(metadata["report_type"], json!("Ui"));
        assert_eq!(metadata["channel"], json!("inputs"));

        let session = entry_text(&path, "session.json");
        let session: serde_json::Value = serde_json::from_str(&session).unwrap();
        let ui = &session["ui"];
        assert_eq!(ui["updates_seen"], json!(3));
        assert_eq!(
            ui["at_report_trigger"]["open"],
            json!([{"element": "notifications_panel", "opened_at_secs": 40.25}])
        );
        assert_eq!(ui["now"]["egui_wants_keyboard"], json!(false));
        assert!(ui["now"]["focused_widget"].is_null());
        assert_eq!(
            ui["recent_changes"],
            json!([{"at_secs": 40.25, "element": "notifications_panel", "open": true}])
        );
    }

    #[test]
    fn test_bug_report_assemble_cursor() {
        let src = TestSources::new();

        let report = BugReport::assemble(
            BugReportType::Cursor,
            "cursor disappeared".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();
        assert!(path.exists());

        let names = entry_names(&path);
        assert!(names.contains(&"metadata.json".to_string()));
        assert!(names.contains(&"channel-state.json".to_string()));
        assert!(!names.contains(&"screenshot.png".to_string()));

        {
            let meta_str = entry_text(&path, "metadata.json");
            assert!(meta_str.contains("\"report_type\": \"Cursor\""));
        }
    }

    #[test]
    fn test_bug_report_assemble_connection() {
        let src = TestSources::new();

        let report = BugReport::assemble(
            BugReportType::Connection,
            "session dropped".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();
        assert!(path.exists());

        let names = entry_names(&path);
        assert!(names.contains(&"metadata.json".to_string()));
        assert!(names.contains(&"channel-state.json".to_string()));
        assert!(!names.contains(&"screenshot.png".to_string()));

        {
            let meta_str = entry_text(&path, "metadata.json");
            assert!(meta_str.contains("\"report_type\": \"Connection\""));
        }
    }

    #[test]
    fn test_bug_report_assemble_audio() {
        let src = TestSources::new();
        {
            let mut playback = src.snapshots.playback.lock().unwrap();
            playback.output_error = Some("no audio output device found".to_string());
            playback.data_packets_received = 42;
        }

        let report = BugReport::assemble(
            BugReportType::Audio,
            "no sound".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            None,
            None,
        )
        .unwrap();

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();

        {
            let meta_str = entry_text(&path, "metadata.json");
            assert!(meta_str.contains("\"report_type\": \"Audio\""));
            assert!(meta_str.contains("\"channel\": \"playback\""));
        }
        {
            // channel-state.json is the playback snapshot, not main's.
            let state_str = entry_text(&path, "channel-state.json");
            let v: serde_json::Value = serde_json::from_str(&state_str).unwrap();
            assert_eq!(v["output_error"], "no audio output device found");
            assert_eq!(v["data_packets_received"], 42);
            assert!(v.get("device_xrun_count").is_some());
        }
    }
}
