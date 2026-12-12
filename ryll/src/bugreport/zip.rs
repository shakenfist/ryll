//! Writing a bug report out as a zip file: the one entry writer every
//! report goes through, the five entry points that drive it, and the
//! filename sanitiser two of them share.
//!
//! The caller owns the destination filename; everything after that is the
//! same for every kind of report, so the entry order lives here.
//!
//! Most of the ZIP-writing API (`BugReport::write_zip*`,
//! `write_notification`, etc.) is only reachable from the eframe
//! GUI's "save bug report" affordance.  When ryll is built with
//! `--no-default-features` the GUI is gated out and the unused
//! methods produce dead-code warnings.  Suppress those at the
//! module level only on slim builds so the code stays compiled
//! (and therefore type-checked) without poisoning `-D warnings`.

#![cfg_attr(not(feature = "gui"), allow(dead_code))]

use std::sync::Mutex;

use super::{
    filename_timestamp, BugReport, BugReportType, DisconnectCause, NotificationSnapshotState,
    TriggerTimestamps,
};
use crate::notifications::NotificationStore;
use crate::snapshot::AppSnapshot;
use crate::traffic::TrafficBuffers;
use shakenfist_spice_renderer::metrics::RuntimeMetrics;
use shakenfist_spice_renderer::snapshots::ChannelSnapshots;

/// Make `s` safe to embed in a filename: colons, slashes,
/// backslashes and spaces become hyphens, and anything else
/// outside `[A-Za-z0-9_.-]` becomes an underscore.
fn sanitise_for_filename(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            ':' | '/' | '\\' | ' ' => '-',
            c if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' => c,
            _ => '_',
        })
        .collect::<String>()
}

impl BugReport {
    /// Write this report's zip entries to `path`, followed by any
    /// `extra` entries in the order given.
    ///
    /// The caller owns the destination filename and the creation of
    /// its parent directory; everything after that is the same for
    /// every kind of report, so the entry order lives here.
    fn write_entries(&self, path: &std::path::Path, extra: &[(&str, &[u8])]) -> anyhow::Result<()> {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        use zip::ZipWriter;

        // `extra` names must not collide with the fixed entries below.
        // The zip crate accepts a duplicate name and writes a second
        // entry, leaving `by_name` to pick one of them and extraction
        // order to decide which wins. No caller can reach that today --
        // `write_disconnect` passes one literal -- but `extra` is a
        // slice so that a second one needs no redesign, and this is the
        // invariant that extension point has to carry. This list has
        // to stay in step with the entries written below; going stale
        // weakens the check but cannot make it fire wrongly.
        const FIXED_ENTRIES: [&str; 9] = [
            "metadata.json",
            "session.json",
            "channel-state.json",
            "traffic.pcap",
            "screenshot.png",
            "screenshot-region.png",
            "window-screenshot.png",
            "notifications.json",
            "runtime-metrics.json",
        ];
        debug_assert!(
            !extra.iter().any(|(name, _)| FIXED_ENTRIES.contains(name)),
            "an extra zip entry duplicates a fixed entry name"
        );

        let file = std::fs::File::create(path)?;
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

        zip.start_file("metadata.json", opts)?;
        zip.write_all(self.metadata_json.as_bytes())?;

        zip.start_file("session.json", opts)?;
        zip.write_all(self.session_json.as_bytes())?;

        zip.start_file("channel-state.json", opts)?;
        zip.write_all(self.channel_state_json.as_bytes())?;

        if let Some(ref pcap) = self.pcap_bytes {
            zip.start_file("traffic.pcap", opts)?;
            zip.write_all(pcap)?;
        }

        // All three PNG fields are `None` on the three automatic
        // paths, so the next three blocks write nothing there rather
        // than being dead code. `assemble` fills the two screenshot
        // fields only for `BugReportType::Display`, and starts
        // `window_screenshot_png` at `None` for every type: the only
        // thing that fills it is `set_window_screenshot`, which needs
        // `&mut self` and is reached only from the GUI, where it puts
        // `window-screenshot.png` in a `Ui` report. The automatic
        // writers hold their report in an immutable local, so none of
        // them can reach that setter.
        if let Some(ref png) = self.screenshot_png {
            zip.start_file("screenshot.png", opts)?;
            zip.write_all(png)?;
        }

        if let Some(ref png) = self.screenshot_region_png {
            zip.start_file("screenshot-region.png", opts)?;
            zip.write_all(png)?;
        }

        if let Some(ref png) = self.window_screenshot_png {
            zip.start_file("window-screenshot.png", opts)?;
            zip.write_all(png)?;
        }

        zip.start_file("notifications.json", opts)?;
        zip.write_all(self.notifications_json.as_bytes())?;

        let metrics_json = serde_json::to_string_pretty(&self.runtime_metrics)?;
        zip.start_file("runtime-metrics.json", opts)?;
        zip.write_all(metrics_json.as_bytes())?;

        for (name, bytes) in extra {
            zip.start_file(*name, opts)?;
            zip.write_all(bytes)?;
        }

        zip.finish()?;
        Ok(())
    }

    /// Write the bug report as a zip file to `dir`.
    /// Creates `dir` if it does not exist.
    /// Returns the path of the written file.
    pub fn write_zip(&self, dir: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
        std::fs::create_dir_all(dir)?;

        let filename = format!("ryll-bugreport-{}.zip", filename_timestamp());
        let path = dir.join(&filename);
        self.write_entries(&path, &[])?;
        Ok(path)
    }

    /// Write the bug report as a zip file to `dir` using a caller-
    /// supplied `filename` instead of the default timestamp-based name.
    ///
    /// Creates `dir` if it does not exist.
    /// Returns the path of the written file.
    ///
    /// Used by the auto-snapshot task so it can embed the session
    /// uptime in the filename (see `auto_snapshot_filename()`).
    pub fn write_zip_named(
        &self,
        dir: &std::path::Path,
        filename: &str,
    ) -> anyhow::Result<std::path::PathBuf> {
        std::fs::create_dir_all(dir)?;

        let path = dir.join(filename);
        self.write_entries(&path, &[])?;
        Ok(path)
    }

    /// Auto-generate a bug report for a just-seen gap, write it to
    /// `dir`, and return the path.  Used by --pedantic mode; shares
    /// all the assemble-and-write plumbing with the manual F12 flow.
    ///
    /// The output filename encodes the gap_key (colons replaced with
    /// hyphens) so users can identify which gap produced which zip
    /// without opening it:
    /// `ryll-pedantic-display-unimpl-draw_rop3-2026-04-22T...zip`
    #[allow(clippy::too_many_arguments)]
    pub fn write_pedantic(
        dir: &std::path::Path,
        gap_key: &str,
        target: &str,
        traffic: &TrafficBuffers,
        channel_snapshots: &ChannelSnapshots,
        app_snapshot: &Mutex<AppSnapshot>,
        notifications: &Mutex<NotificationStore>,
        runtime_metrics: RuntimeMetrics,
        trigger: Option<TriggerTimestamps>,
    ) -> anyhow::Result<std::path::PathBuf> {
        // Pedantic reports never carry a precomputed PNG — the
        // observer fires inside a protocol handler, not the GUI,
        // and pedantic reports use the non-Display branch of
        // `BugReportType` anyway.
        let report = Self::assemble(
            BugReportType::Pedantic {
                gap_key: gap_key.to_string(),
            },
            format!("pedantic: {}", gap_key),
            None,
            target,
            traffic,
            channel_snapshots,
            app_snapshot,
            notifications,
            None,
            runtime_metrics,
            trigger,
            None,
        )?;

        std::fs::create_dir_all(dir)?;

        // Encode the gap_key into the filename so it's human-readable
        // without opening the zip.
        let safe_key = sanitise_for_filename(gap_key);
        let filename = format!("ryll-pedantic-{}-{}.zip", safe_key, filename_timestamp());
        let path = dir.join(&filename);
        report.write_entries(&path, &[])?;
        Ok(path)
    }

    /// Auto-generate a bug report for a channel disconnect,
    /// write it to `dir`, and return the path. Used by the
    /// app's disconnect-snapshot hook so the next disconnect
    /// captures the run-up to the failure rather than
    /// post-reconnect noise.
    ///
    /// Mirrors `write_pedantic` for the assemble-and-write
    /// plumbing, plus a new `disconnect-cause.json` carrying the
    /// structured `DisconnectCause` record. The pcap section is
    /// the channel that fired the disconnect (per
    /// `BugReportType::Disconnect::channel_name`); if the channel
    /// is "error" or otherwise unknown, the main-channel pcap
    /// is included as a fallback.
    #[allow(clippy::too_many_arguments)]
    pub fn write_disconnect(
        dir: &std::path::Path,
        cause: DisconnectCause,
        target: &str,
        traffic: &TrafficBuffers,
        channel_snapshots: &ChannelSnapshots,
        app_snapshot: &Mutex<AppSnapshot>,
        notifications: &Mutex<NotificationStore>,
        runtime_metrics: RuntimeMetrics,
    ) -> anyhow::Result<std::path::PathBuf> {
        let description = format!(
            "auto: connection lost on {} ({})",
            cause.channel, cause.error_message
        );
        let report = Self::assemble(
            BugReportType::Disconnect {
                channel: cause.channel.clone(),
            },
            description,
            None,
            target,
            traffic,
            channel_snapshots,
            app_snapshot,
            notifications,
            None,
            runtime_metrics,
            None,
            None,
        )?;

        std::fs::create_dir_all(dir)?;

        let safe_channel = sanitise_for_filename(&cause.channel);
        let filename = format!(
            "ryll-disconnect-{}-{}.zip",
            safe_channel,
            filename_timestamp()
        );
        let path = dir.join(&filename);

        let cause_json = serde_json::to_string_pretty(&cause)?;
        report.write_entries(&path, &[("disconnect-cause.json", cause_json.as_bytes())])?;
        Ok(path)
    }

    /// Write a bug-report zip triggered by the user clicking
    /// "File bug report" on a notification entry.
    /// The `traffic` argument is either a live snapshot
    /// captured at notification-fire time (`AtFire`) or the
    /// current `TrafficBuffers` (`PostEventOnly`); the
    /// `snapshot_state` argument records which case applies
    /// so the maintainer reading the zip knows whether the
    /// pcap contains the run-up to the event.
    ///
    /// Mirrors `write_disconnect`'s zip-writing shape and
    /// uses `BugReport::assemble` under the hood so
    /// metadata / session / channel-state / notifications /
    /// runtime-metrics are all the standard shape.
    #[allow(clippy::too_many_arguments)]
    pub fn write_notification(
        dir: &std::path::Path,
        notification: &shakenfist_spice_renderer::NotificationEntry,
        snapshot_state: NotificationSnapshotState,
        target: &str,
        traffic: &TrafficBuffers,
        channel_snapshots: &ChannelSnapshots,
        app_snapshot: &Mutex<AppSnapshot>,
        notifications: &Mutex<NotificationStore>,
        runtime_metrics: RuntimeMetrics,
    ) -> anyhow::Result<std::path::PathBuf> {
        use shakenfist_spice_protocol::NotifySeverity;

        let sev_label = match notification.severity {
            NotifySeverity::Info => "info",
            NotifySeverity::Warn => "warn",
            NotifySeverity::Error => "error",
        };
        let description = format!("notification: [{}] {}", sev_label, notification.message);

        let report = Self::assemble(
            BugReportType::Notification {
                notification_id: notification.id,
                snapshot_state,
            },
            description,
            None,
            target,
            traffic,
            channel_snapshots,
            app_snapshot,
            notifications,
            None,
            runtime_metrics,
            None,
            None,
        )?;

        std::fs::create_dir_all(dir)?;

        let snapshot_tag = match snapshot_state {
            NotificationSnapshotState::AtFire => "atfire",
            NotificationSnapshotState::PostEventOnly => "postevent",
        };
        let filename = format!(
            "ryll-notification-{}-{}-{}.zip",
            notification.id,
            snapshot_tag,
            filename_timestamp(),
        );
        let path = dir.join(&filename);
        report.write_entries(&path, &[])?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shakenfist_spice_renderer::metrics::{ProcessMetrics, ThreadMetrics};

    use crate::testsupport::{
        entry_names, entry_text, expected_entries, stub_metrics, temp_dir, TestSources,
    };
    use serde_json::json;
    use std::collections::BTreeMap;

    // No writer test reaches the `_` arm: `write_disconnect` and
    // `write_pedantic` between them only exercise the hyphen arm. Both
    // of their inputs are internal constants today -- a gap key is a
    // `&'static str` from the gap registry, and a disconnect channel
    // comes from `ChannelType::name()`, also `&'static str` -- so the
    // arm is defence in depth against a future caller rather than a
    // live sanitisation boundary. Pin the whole mapping here anyway,
    // now that both writers share one copy of it. A server-derived key
    // would want a length cap as well as this mapping; there is none.
    #[test]
    fn sanitise_for_filename_maps_every_character_class() {
        // Separators and spaces become hyphens, so nothing the caller
        // supplies can introduce a path component.
        assert_eq!(sanitise_for_filename("a:b/c\\d e"), "a-b-c-d-e");
        // Letters, digits, underscore, hyphen and dot pass through.
        assert_eq!(sanitise_for_filename("Ab9_-."), "Ab9_-.");
        // A dot passes through, so `..` survives -- harmless only
        // because every separator has already become a hyphen, leaving
        // it nothing to traverse with.
        assert_eq!(sanitise_for_filename("../etc"), "..-etc");
        // Everything else becomes an underscore: non-ASCII, control
        // characters, and percent-encoding or shell punctuation.
        assert_eq!(sanitise_for_filename("caf\u{e9}"), "caf_");
        assert_eq!(sanitise_for_filename("a\tb\nc\0d"), "a_b_c_d");
        assert_eq!(sanitise_for_filename("%2e%2e"), "_2e_2e");
        assert_eq!(sanitise_for_filename("a;b|c$(d)"), "a_b_c__d_");
        // Empty in, empty out.
        assert_eq!(sanitise_for_filename(""), "");
    }

    #[test]
    fn test_write_zip_named_uses_given_filename_and_entry_list() {
        let src = TestSources::new();

        let mut report = BugReport::assemble(
            BugReportType::AutoSnapshot,
            "named zip".to_string(),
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

        // A literal rather than a call to `auto_snapshot_filename`:
        // `mod auto_snapshot` is gated on the `gui` feature, and what
        // this test pins is that the zip lands at whatever name it was
        // given, which a literal pins just as well. The generator's own
        // format has its own tests in auto_snapshot.rs.
        let filename = "ryll-auto-snapshot-2026-05-18T20-37-42Z-T+47.3s.zip";

        // First the list a real auto-snapshot carries. The production
        // caller in auto_snapshot.rs writes the report it was handed and
        // never reaches `set_window_screenshot`, so no PNG appears: the
        // two screenshot fields are `Display`-only and this is not a
        // `Display` report.
        let path = report.write_zip_named(tmp.path(), filename).unwrap();
        assert_eq!(path, tmp.path().join(filename));
        assert!(path.exists(), "named zip does not exist: {:?}", path);

        assert_eq!(
            entry_names(&path),
            expected_entries(&[
                "metadata.json",
                "session.json",
                "channel-state.json",
                "traffic.pcap",
                "notifications.json",
                "runtime-metrics.json",
            ])
        );

        // Then set a window screenshot and write again, so the optional
        // PNG slot's position between channel-state.json and
        // notifications.json is pinned too. Only the GUI reaches this
        // setter in production, and only for a `Ui` report, but the
        // position is the writer's to keep whatever fills it.
        report.set_window_screenshot(b"\x89PNG".to_vec());
        let path = report.write_zip_named(tmp.path(), filename).unwrap();

        assert_eq!(
            entry_names(&path),
            expected_entries(&[
                "metadata.json",
                "session.json",
                "channel-state.json",
                "traffic.pcap",
                "window-screenshot.png",
                "notifications.json",
                "runtime-metrics.json",
            ])
        );
    }

    #[test]
    fn test_write_notification_entry_list_and_filename() {
        use crate::notifications::{NotificationEntry, NotificationSource};
        use shakenfist_spice_protocol::NotifySeverity;

        let src = TestSources::new();
        let entry = NotificationEntry::new(NotifySeverity::Warn, NotificationSource::Gap, "a-gap");

        let tmp = temp_dir();

        for (state, tag) in [
            (NotificationSnapshotState::AtFire, "atfire"),
            (NotificationSnapshotState::PostEventOnly, "postevent"),
        ] {
            let path = BugReport::write_notification(
                tmp.path(),
                &entry,
                state,
                "10.0.0.1:5900",
                &src.traffic,
                &src.snapshots,
                &src.app_snapshot,
                &src.notifications,
                stub_metrics(),
            )
            .unwrap();

            let filename = path.file_name().unwrap().to_string_lossy().into_owned();
            let prefix = format!("ryll-notification-{}-{}-", entry.id, tag);
            assert!(
                filename.starts_with(&prefix) && filename.ends_with(".zip"),
                "unexpected filename: {}",
                filename
            );

            let names = entry_names(&path);
            // Automatic reports never carry a PNG entry.
            assert_eq!(
                names,
                expected_entries(&[
                    "metadata.json",
                    "session.json",
                    "channel-state.json",
                    "traffic.pcap",
                    "notifications.json",
                    "runtime-metrics.json",
                ])
            );
        }
    }

    // Round-trip sanity: the metadata.json inside the zip still
    // contains both new fields once it survives ZipWriter + serde.
    #[test]
    fn test_bug_report_zip_metadata_has_trigger_fields() {
        let src = TestSources::new();

        let report = BugReport::assemble(
            BugReportType::Input,
            "zip round-trip".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            stub_metrics(),
            Some(TriggerTimestamps {
                triggered_at: "2021-06-06T06:06:06Z".to_string(),
                triggered_uptime_secs: 12.25,
            }),
            None,
        )
        .unwrap();

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();

        let meta_str = entry_text(&path, "metadata.json");
        let meta: serde_json::Value = serde_json::from_str(&meta_str).unwrap();
        assert_eq!(
            meta["triggered_at"].as_str().unwrap(),
            "2021-06-06T06:06:06Z"
        );
        assert_eq!(meta["triggered_uptime_secs"].as_f64().unwrap(), 12.25);
    }

    #[test]
    fn test_bug_report_runtime_metrics_in_zip() {
        // Verify that runtime-metrics.json is present in the ZIP and
        // contains the expected JSON shape when a stub metrics value
        // is injected (no actual 2-second sleep).
        let src = TestSources::new();

        let metrics = RuntimeMetrics::unavailable("stub metrics for testing");
        let report = BugReport::assemble(
            BugReportType::Connection,
            "runtime metrics test".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            metrics,
            None,
            None,
        )
        .unwrap();

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();

        let names = entry_names(&path);

        // runtime-metrics.json must be present.
        assert!(
            names.contains(&"runtime-metrics.json".to_string()),
            "runtime-metrics.json missing from ZIP; found: {:?}",
            names
        );

        // Verify the expected JSON shape.
        {
            let metrics_str = entry_text(&path, "runtime-metrics.json");
            let v: serde_json::Value = serde_json::from_str(&metrics_str).unwrap();
            assert_eq!(v["available"], false);
            assert_eq!(v["reason"], "stub metrics for testing");
        }
    }

    #[test]
    fn test_bug_report_populated_runtime_metrics_in_zip() {
        // A populated sample reaches the ZIP with its process and
        // per-thread fields intact. `RuntimeMetrics` is
        // `#[serde(untagged)]`, so a variant that stopped flattening
        // would still serialise, just with a variant name wrapped round
        // it; the test above covers only `Unavailable`.
        let src = TestSources::new();

        let metrics = RuntimeMetrics::Linux {
            sample_window_ms: 2000,
            process: ProcessMetrics {
                cpu_percent: 12.5,
                rss_kb: 65536,
                vm_size_kb: 131072,
                uptime_secs: 47.25,
            },
            threads: vec![
                ThreadMetrics {
                    tid: 1234,
                    name: "ryll".to_string(),
                    cpu_percent: 7.5,
                },
                ThreadMetrics {
                    tid: 1235,
                    name: "display-0".to_string(),
                    cpu_percent: 5.0,
                },
            ],
            platform: "linux".to_string(),
        };
        let report = BugReport::assemble(
            BugReportType::Connection,
            "populated runtime metrics test".to_string(),
            None,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            None,
            metrics,
            None,
            None,
        )
        .unwrap();

        let tmp = temp_dir();
        let path = report.write_zip(tmp.path()).unwrap();

        let metrics_str = entry_text(&path, "runtime-metrics.json");
        let v: serde_json::Value = serde_json::from_str(&metrics_str).unwrap();
        assert_eq!(
            v,
            json!({
                "sample_window_ms": 2000,
                "process": {
                    "cpu_percent": 12.5,
                    "rss_kb": 65536,
                    "vm_size_kb": 131072,
                    "uptime_secs": 47.25,
                },
                "threads": [
                    { "tid": 1234, "name": "ryll", "cpu_percent": 7.5 },
                    { "tid": 1235, "name": "display-0", "cpu_percent": 5.0 },
                ],
                "platform": "linux",
            }),
            "the populated payload reached the ZIP reshaped: {metrics_str}",
        );
    }

    #[test]
    fn test_write_pedantic_produces_zip() {
        let src = TestSources::new();
        let metrics = stub_metrics();

        let tmp = temp_dir();

        let path = BugReport::write_pedantic(
            tmp.path(),
            "display:unimpl:draw_rop3",
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            metrics,
            None,
        )
        .unwrap();

        // The returned path must exist and have a .zip extension.
        assert!(path.exists(), "pedantic zip does not exist: {:?}", path);
        assert_eq!(
            path.extension().and_then(|e| e.to_str()),
            Some("zip"),
            "expected .zip extension, got {:?}",
            path
        );

        // The filename should encode the gap_key.
        let filename = path.file_name().unwrap().to_string_lossy();
        assert!(
            filename.starts_with("ryll-pedantic-display-unimpl-draw_rop3-"),
            "filename does not encode gap_key: {}",
            filename
        );

        // Verify the zip contains expected files.
        let names = entry_names(&path);
        // Pedantic reports do not include a screenshot.
        assert_eq!(
            names,
            expected_entries(&[
                "metadata.json",
                "session.json",
                "channel-state.json",
                "traffic.pcap",
                "notifications.json",
                "runtime-metrics.json",
            ])
        );

        // Verify metadata identifies this as a Pedantic report.
        {
            let meta_str = entry_text(&path, "metadata.json");
            assert!(
                meta_str.contains("\"description\": \"pedantic: display:unimpl:draw_rop3\""),
                "metadata missing expected description: {}",
                meta_str
            );
        }
    }

    #[test]
    fn bug_report_zip_includes_notifications_json() {
        use crate::notifications::{NotificationEntry, NotificationSource};
        use shakenfist_spice_protocol::{ChannelType, NotifySeverity};

        let src = TestSources::new();

        // Push two distinct entries into the store.
        {
            let mut s = src.notifications.lock().unwrap();
            s.push(NotificationEntry::new(
                NotifySeverity::Warn,
                NotificationSource::Gap,
                "first-gap-key",
            ));
            s.push(NotificationEntry::new(
                NotifySeverity::Info,
                NotificationSource::Spice {
                    channel: ChannelType::Main,
                    what: 0,
                },
                "second-spice-message",
            ));
        }

        let report = BugReport::assemble(
            BugReportType::Connection,
            "notifications zip test".to_string(),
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

        // Read the zip back, find notifications.json, deserialise.
        let json = entry_text(&path, "notifications.json");
        let entries: Vec<NotificationEntry> = serde_json::from_str(&json).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].message, "first-gap-key");
        assert_eq!(entries[1].message, "second-spice-message");
    }

    #[test]
    fn test_write_disconnect_produces_zip_with_cause_json() {
        let src = TestSources::new();
        {
            let mut s = src.snapshots.main.lock().unwrap();
            s.bytes_in = 4096;
        }
        let metrics = stub_metrics();

        let cause = DisconnectCause {
            channel: "main".to_string(),
            error_message: "test disconnect".to_string(),
            error_kind: None,
            disconnect_kind: "KeepaliveTimeout".to_string(),
            keepalive_timeout_fired: true,
            session_uptime_secs: 10.0,
            per_channel: DisconnectCause::collect_per_channel(&src.snapshots, &BTreeMap::new()),
        };

        let tmp = temp_dir();

        let path = BugReport::write_disconnect(
            tmp.path(),
            cause,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            metrics,
        )
        .unwrap();

        assert!(path.exists(), "disconnect zip does not exist: {:?}", path);
        let filename = path.file_name().unwrap().to_string_lossy();
        assert!(
            filename.starts_with("ryll-disconnect-main-"),
            "filename does not encode channel: {}",
            filename
        );

        let names = entry_names(&path);
        assert_eq!(
            names,
            expected_entries(&[
                "metadata.json",
                "session.json",
                "channel-state.json",
                "traffic.pcap",
                "notifications.json",
                "runtime-metrics.json",
                "disconnect-cause.json",
            ])
        );

        // disconnect-cause.json should round-trip the fields we set,
        // including keepalive_timeout_fired and the per-channel map.
        let json = entry_text(&path, "disconnect-cause.json");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["channel"], "main");
        assert_eq!(parsed["error_message"], "test disconnect");
        assert_eq!(parsed["keepalive_timeout_fired"], true);
        assert_eq!(parsed["disconnect_kind"], "KeepaliveTimeout");
        assert_eq!(parsed["per_channel"]["main"]["state"], "open");
        assert_eq!(parsed["per_channel"]["webdav"]["state"], "no_traffic");
        assert_eq!(parsed["session_uptime_secs"], 10.0);
        assert_eq!(parsed["per_channel"]["main"]["bytes_in"], 4096);
        assert!(parsed["per_channel"]
            .as_object()
            .unwrap()
            .contains_key("playback"));
        assert!(parsed["per_channel"]
            .as_object()
            .unwrap()
            .contains_key("webdav"));
    }

    #[test]
    fn test_write_disconnect_sanitises_channel_in_filename() {
        let src = TestSources::new();

        let cause = DisconnectCause {
            channel: "weird/name with:colons".to_string(),
            error_message: "x".to_string(),
            error_kind: Some("ConnectionReset".to_string()),
            disconnect_kind: "Error".to_string(),
            keepalive_timeout_fired: false,
            session_uptime_secs: 0.0,
            per_channel: DisconnectCause::collect_per_channel(&src.snapshots, &BTreeMap::new()),
        };

        let tmp = temp_dir();

        let path = BugReport::write_disconnect(
            tmp.path(),
            cause,
            "10.0.0.1:5900",
            &src.traffic,
            &src.snapshots,
            &src.app_snapshot,
            &src.notifications,
            stub_metrics(),
        )
        .unwrap();

        let filename = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            !filename.contains('/') && !filename.contains(':') && !filename.contains(' '),
            "filename was not sanitised: {}",
            filename
        );
        assert!(filename.starts_with("ryll-disconnect-weird-name-with-colons-"));
    }
}
