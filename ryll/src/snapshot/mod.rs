//! Application and UI state snapshots included in bug reports.
//!
//! `AppSnapshot` is the top-level view of the application that a bug report
//! serialises, alongside the surface, UI and keyboard state it carries.
//!
//! Only `AppSnapshot` itself is reachable from a `--no-default-features`
//! build.  Everything else here is filled in by `app/` and `input_egui`,
//! both gated on the `gui` feature, so a slim build compiles types that
//! nothing constructs.  Suppress that at the module level only on slim
//! builds, so the code stays compiled and therefore type-checked without
//! poisoning `-D warnings`.  The attribute descends into `keyboard`, so
//! that file needs none of its own.

#![cfg_attr(not(feature = "gui"), allow(dead_code))]

mod keyboard;

// All but `KeyboardSnapshot` are read only through `input_egui`, so on a
// slim build this is an unused re-export rather than dead code, which
// `allow(dead_code)` does not cover.
#[cfg_attr(not(feature = "gui"), allow(unused_imports))]
pub use keyboard::{
    HeldKeyRecord, KeyLogEntry, KeyLogEvent, KeyModifiers, KeyOutcome, KeyboardSnapshot,
    SentScancodes,
};

use serde::Serialize;

/// Summary of an active display surface.
#[derive(Debug, Clone, Serialize)]
pub struct SurfaceInfo {
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
}

/// Snapshot of application-level state.
#[derive(Debug, Clone, Serialize)]
pub struct AppSnapshot {
    pub fps: f64,
    pub bandwidth_history: Vec<f32>,
    pub bandwidth_current: f32,
    /// Most recent inter-PING interval observed on the main
    /// channel, in milliseconds.  `None` until the second PING
    /// arrives.  This is the server's ping cadence plus any stall,
    /// not a round trip: see `last_input_rtt_ms` for that.
    pub last_ping_interval_ms: Option<f64>,
    /// Most recent inputs-channel round trip, from a pointer message
    /// to the server's `MOUSE_MOTION_ACK` for it, in milliseconds.
    /// `None` until the pointer has moved.
    pub last_input_rtt_ms: Option<f64>,
    pub frames_received: u64,
    pub surfaces: Vec<SurfaceInfo>,
    pub cursor_pos: (u16, u16),
    pub cursor_visible: bool,
    pub mouse_mode: u32,
    pub connected: bool,
    pub uptime_secs: f64,
    /// Number of auto-reconnect attempts (Pending entries) the
    /// session has accumulated. 0 for a session that never lost
    /// its connection; rising values indicate a rocky session.
    pub auto_reconnect_count: u32,
    /// "Video not keeping up" diagnostic: number of display frames
    /// dropped because the H.264 encoder task's bounded queue was full
    /// when `CaptureSession::frame()` tried to enqueue. Cumulative
    /// since session start; zero when `--capture` is not in use. A
    /// non-zero value implicates encoder CPU (or downstream MP4 write
    /// speed) rather than decode or socket-read when triaging a "video
    /// not keeping up" report. See
    /// `docs/diagnostics.md` ("Diagnosing video not keeping up").
    pub video_drop_count: u64,
    /// "Video not keeping up" diagnostic: min / max / mean
    /// microseconds of mpsc-queue lag between the display channel
    /// emitting `ImageReady*` events and the egui frame loop
    /// processing them. Computed over a bounded recent window (cap
    /// `RECENT_LAG_RING_CAP` in `ryll/src/app/stats.rs`). A high mean here when the
    /// decode and socket-fill metrics look healthy implicates the egui
    /// loop / GUI thread as the bottleneck. Within-batch samples are
    /// correlated; `max` is the most informative single number. See
    /// `docs/diagnostics.md` ("Diagnosing video not keeping up").
    pub image_ready_lag_recent_min_us: u32,
    pub image_ready_lag_recent_max_us: u32,
    pub image_ready_lag_recent_mean_us: u32,
    /// Same shape but for `DisplayMark` events (per-frame
    /// boundary). Lower cadence than `image_ready_*` so the
    /// recent window covers a longer real-time interval.
    pub display_mark_lag_recent_min_us: u32,
    pub display_mark_lag_recent_max_us: u32,
    pub display_mark_lag_recent_mean_us: u32,
    /// Auto-snapshot counters. The two lifetime counters are 0 and
    /// the on-disk reading is `None` when `--auto-snapshot-interval`
    /// is not set.
    ///
    /// `auto_snapshots_saved` and `auto_snapshots_pruned` are
    /// monotonic lifetime counters for this session's writes and
    /// deletions, so a 0 in either is a true zero: nothing has been
    /// written, nothing has been deleted.
    ///
    /// `auto_snapshots_on_disk` is not a counter: it is the number of
    /// zips the last *listing* of the directory found, so it is
    /// bounded by `--auto-snapshot-cap` and includes any zip left by
    /// an earlier run against the same directory. It is `Option`
    /// for the same reason [`AppSnapshot::audio_volume_percent`] is:
    /// a measurement nobody has taken must not read as a measurement
    /// that came back zero. `None` means no listing has ever
    /// succeeded -- the mode is off, or every listing so far failed
    /// (an unreadable directory, EMFILE) -- and serialises as null.
    /// The stats panel renders `"Auto-snapshot: {on_disk}/{cap}"`
    /// when the mode is active, with `?` for the numerator while the
    /// reading is `None`; the line is hidden when the mode is
    /// disabled.
    pub auto_snapshots_saved: u64,
    pub auto_snapshots_pruned: u64,
    pub auto_snapshots_on_disk: Option<u64>,
    /// ryll's own output volume (0–100) from the status-bar
    /// slider. Applied on top of whatever the guest sends, so a
    /// silent-audio report needs it to rule ryll itself out.
    /// `None` where no GUI maintains the snapshot (headless
    /// --pedantic reports), so an absent value cannot be
    /// mistaken for a volume of zero.
    pub audio_volume_percent: Option<u8>,
    /// Whether the status-bar mute button is engaged. `None`
    /// under the same conditions as `audio_volume_percent`.
    pub audio_muted: Option<bool>,
    /// The GUI's keyboard state and its recent key events, for a guest
    /// key left held down. `None` where no GUI maintains the snapshot,
    /// as for `audio_volume_percent`.
    pub keyboard: Option<KeyboardSnapshot>,
    /// What ryll's own interface was showing: its open panels, menus
    /// and dialogs, egui's claim on input, and their recent openings
    /// and closings. `None` where no GUI maintains the snapshot, as for
    /// `audio_volume_percent`.
    pub ui: Option<UiSnapshot>,
}

impl Default for AppSnapshot {
    fn default() -> Self {
        AppSnapshot {
            fps: 0.0,
            bandwidth_history: Vec::new(),
            bandwidth_current: 0.0,
            last_ping_interval_ms: None,
            last_input_rtt_ms: None,
            frames_received: 0,
            surfaces: Vec::new(),
            cursor_pos: (0, 0),
            cursor_visible: true,
            mouse_mode: 0,
            connected: false,
            uptime_secs: 0.0,
            auto_reconnect_count: 0,
            video_drop_count: 0,
            image_ready_lag_recent_min_us: 0,
            image_ready_lag_recent_max_us: 0,
            image_ready_lag_recent_mean_us: 0,
            display_mark_lag_recent_min_us: 0,
            display_mark_lag_recent_max_us: 0,
            display_mark_lag_recent_mean_us: 0,
            auto_snapshots_saved: 0,
            auto_snapshots_pruned: 0,
            auto_snapshots_on_disk: None,
            audio_volume_percent: None,
            audio_muted: None,
            keyboard: None,
            ui: None,
        }
    }
}

/// What ryll's own interface was showing, for a report about ryll
/// rather than the guest (#562).
///
/// The guest-surface screenshot can't show a panel or menu that ryll
/// draws over it, and nothing else in a report says one was open. This
/// records which were open and since when, and each opening and closing,
/// on the session clock the key log and the pcap use, so a panel that
/// opened unasked can be lined up with the key event before it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UiSnapshot {
    /// Times anything below changed since the session started.
    pub updates_seen: u64,
    /// The interface as of its latest change.
    pub now: UiState,
    /// The interface in the frame a bug report was last started (F12 or
    /// the ☰ menu's Report), before its dialog was drawn. `now` shows the
    /// dialog itself; this shows what the report is about.
    pub at_report_trigger: Option<UiState>,
    /// The most recent openings and closings, oldest first.
    pub recent_changes: Vec<UiChange>,
}

/// The interface in one frame.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct UiState {
    /// Seconds since session start: when the interface last changed,
    /// for `now`, or when the report was started, for
    /// `at_report_trigger`.
    pub at_secs: f64,
    /// The panels, menus and dialogs open, in a fixed order.
    pub open: Vec<OpenUiElement>,
    /// egui has a focused widget, so a key press goes to egui first. ryll
    /// drops egui's focus every frame unless the bug report dialog is
    /// open (#535), so this should be false otherwise.
    pub egui_wants_keyboard: bool,
    /// egui claims the pointer: over a window or panel, or dragging.
    pub egui_wants_pointer: bool,
    /// egui's id for the focused widget, if any.
    pub focused_widget: Option<String>,
}

/// One open panel, menu or dialog.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct OpenUiElement {
    pub element: &'static str,
    /// Seconds since session start when it was first seen open.
    pub opened_at_secs: f64,
}

/// A panel, menu or dialog opening or closing.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct UiChange {
    pub at_secs: f64,
    pub element: &'static str,
    pub open: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_app_snapshot_serialises() {
        let mut snap = AppSnapshot {
            fps: 59.9,
            connected: true,
            video_drop_count: 13,
            // Render-latency aggregates.
            image_ready_lag_recent_min_us: 50,
            image_ready_lag_recent_max_us: 9000,
            image_ready_lag_recent_mean_us: 750,
            display_mark_lag_recent_min_us: 80,
            display_mark_lag_recent_max_us: 12000,
            display_mark_lag_recent_mean_us: 1100,
            // Auto-snapshot bookkeeping. The reported case of issue
            // #433 verbatim: 96 written, 76 pruned, 20 on disk. The
            // report is where an operator cross-checks the stats-bar
            // line, so all three have to reach the JSON.
            auto_snapshots_saved: 96,
            auto_snapshots_pruned: 76,
            auto_snapshots_on_disk: Some(20),
            audio_volume_percent: Some(35),
            audio_muted: Some(true),
            ..Default::default()
        };
        snap.surfaces.push(SurfaceInfo {
            surface_id: 0,
            width: 1920,
            height: 1080,
        });
        let json = serde_json::to_string_pretty(&snap).unwrap();
        assert!(json.contains("\"fps\": 59.9"));
        assert!(json.contains("\"connected\": true"));
        assert!(json.contains("\"surface_id\": 0"));
        // Encoder-queue drop counter.
        assert!(json.contains("\"video_drop_count\": 13"));
        // Render-latency aggregates.
        assert!(json.contains("\"image_ready_lag_recent_min_us\": 50"));
        assert!(json.contains("\"image_ready_lag_recent_max_us\": 9000"));
        assert!(json.contains("\"image_ready_lag_recent_mean_us\": 750"));
        assert!(json.contains("\"display_mark_lag_recent_min_us\": 80"));
        assert!(json.contains("\"display_mark_lag_recent_max_us\": 12000"));
        assert!(json.contains("\"display_mark_lag_recent_mean_us\": 1100"));
        // Auto-snapshot bookkeeping, all three fields.
        assert!(json.contains("\"auto_snapshots_saved\": 96"));
        assert!(json.contains("\"auto_snapshots_pruned\": 76"));
        assert!(json.contains("\"auto_snapshots_on_disk\": 20"));
        // ryll-side volume and mute.
        assert!(json.contains("\"audio_volume_percent\": 35"));
        assert!(json.contains("\"audio_muted\": true"));

        // An on-disk count no listing has established serialises as
        // null, never as 0: a reader of the report cannot otherwise
        // tell "the directory is empty" from "nothing could read the
        // directory". Same reading as the volume below, and the same
        // reason the stats bar renders `?/{cap}` for it.
        let unmeasured = serde_json::to_value(AppSnapshot::default()).unwrap();
        assert!(unmeasured["auto_snapshots_on_disk"].is_null());
        // The two lifetime counters are genuine zeros, not absences.
        assert_eq!(unmeasured["auto_snapshots_saved"], 0);
        assert_eq!(unmeasured["auto_snapshots_pruned"], 0);

        // Unrecorded volume serialises as null, never as zero.
        let empty = serde_json::to_value(AppSnapshot::default()).unwrap();
        assert!(empty["audio_volume_percent"].is_null());
        assert!(empty["audio_muted"].is_null());
    }

    #[test]
    fn ui_snapshot_is_null_where_no_gui_keeps_it() {
        let empty = serde_json::to_value(AppSnapshot::default()).unwrap();
        assert!(empty["ui"].is_null());
    }
}
