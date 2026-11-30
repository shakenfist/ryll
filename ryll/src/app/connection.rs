use eframe::egui;
use shakenfist_spice_renderer::snapshots::ChannelSnapshots;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, oneshot, Notify};
use tracing::{error, info, warn};

use crate::auto_snapshot::AutoSnapshotState;
use crate::clipboard_arboard::ArboardClipboard;
use crate::input_egui::HeldKeys;
use crate::notifications::NotificationSource;
use crate::reconnect_policy::{ReconnectPolicy, MAX_RECONNECT_ATTEMPTS};
use crate::settings;
use crate::traffic::TrafficBuffers;
use shakenfist_spice_protocol::NotifySeverity;
use shakenfist_spice_renderer::channels::DisplaySize;
use shakenfist_spice_renderer::{
    ByteCounter, ChannelEvent, ClipboardBackend, InputEvent, SessionState, SessionStateRx,
    UsbCommand, WebdavCommand, MOUSE_MODE_UNKNOWN,
};

use super::agent_state::AgentState;
use super::reconnect::{modal_variant_notification, server_notice, ModalVariant, ReconnectState};
use super::stats::{BandwidthTracker, LatencyTracker, Statistics};
use super::trigger_snapshot::RegionSelectEnd;
use super::ui_state::UiStateTracker;
use super::{RyllApp, EVENT_CHANNEL_SIZE, INPUT_CHANNEL_SIZE};

/// How many retiring auto-snapshot threads may be outstanding before
/// a new session declines to spawn another.
///
/// Nothing joins these threads — every retire runs on the eframe UI
/// thread — so this cap, not a join, is what bounds thread growth
/// under a server repeating `SPICE_MSG_MAIN_INIT`. A retiring thread
/// exits within one 500 ms poll unless it is inside a zip write, so
/// four outstanding means the host is already far behind; refusing the
/// spawn costs the new session its auto-snapshots (logged at warn)
/// rather than letting threads accumulate.
///
/// `MIN_SESSION_RESPAWN_INTERVAL` makes reaching this cap unlikely in
/// the first place; the two bounds are deliberately independent, since
/// the rate limit is about how fast respawns are requested and this is
/// about how fast the previous ones actually finish.
pub(super) const MAX_RETIRING_AUTO_SNAPSHOT_THREADS: usize = 4;

/// Whether `retiring` outstanding auto-snapshot threads means the next
/// respawn must be refused.
///
/// The count is taken *after* the outgoing handle has joined the
/// retiring set, so the comparison is `>=`: the cap is the number of
/// threads permitted to be outstanding, and reaching it is what the
/// constant's doc comment describes as the host already being far
/// behind. Comparing `>` instead admitted a fifth thread and then
/// logged `5 ... (cap 4)`, which is how the off-by-one was found.
///
/// Pure so the boundary can be tested without a `RyllApp`.
pub(super) fn retiring_cap_reached(retiring: usize) -> bool {
    retiring >= MAX_RETIRING_AUTO_SNAPSHOT_THREADS
}

/// Build the per-connection tokio runtime, honouring the
/// `--debug-single-thread-runtime` flag. The current_thread
/// flavour runs every spawned task on the calling thread,
/// which lets us tell a real blocking call (still hangs
/// because there's nowhere else to make progress) from a
/// multi-threaded scheduler / Waker-registration anomaly
/// (does not hang). Used by both the initial-connect and
/// reconnect spawn sites.
pub(super) fn build_connection_runtime(single_thread: bool) -> tokio::runtime::Runtime {
    if single_thread {
        info!("app: building current_thread tokio runtime (debug single-thread mode)");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to build current_thread tokio runtime")
    } else {
        tokio::runtime::Runtime::new().expect("failed to build multi-threaded tokio runtime")
    }
}

/// The per-session values [`RyllApp::reconnect`] has just built, so
/// that the reset takes one argument rather than nine and cannot be
/// called with half of them.
pub(super) struct FreshSession {
    pub(super) event_rx: mpsc::Receiver<ChannelEvent>,
    pub(super) session_state: SessionStateRx,
    pub(super) input_tx: mpsc::Sender<InputEvent>,
    pub(super) resize_tx: Arc<mpsc::Sender<DisplaySize>>,
    pub(super) usb_tx: mpsc::Sender<UsbCommand>,
    pub(super) webdav_tx: mpsc::Sender<WebdavCommand>,
    pub(super) traffic: Arc<TrafficBuffers>,
    pub(super) channel_snapshots: ChannelSnapshots,
    pub(super) byte_counter: Arc<ByteCounter>,
}

impl RyllApp {
    /// Put every session-scoped field back to its just-started state.
    ///
    /// `self` is destructured exhaustively and **without a `..` rest
    /// pattern**, so a field added to `RyllApp` does not compile until
    /// it has been classified here: reset below, or named in the
    /// carried-across list with the reason it survives a reconnect.
    /// That is the whole point of the function, and the reason it is
    /// one long match rather than a tidy call per group. The error is
    /// `E0027`, "pattern does not mention field", and rustc's third
    /// suggestion for it is to "always ignore missing fields here" by
    /// adding `..`. Taking that suggestion turns the guard off for
    /// every field after it; classify the field instead.
    ///
    /// What it replaced was a hand-maintained list of 34 assignments
    /// inside `reconnect`, parallel to the 100 fields `RyllApp::new`
    /// initialises with nothing tying the two together. A field added
    /// to `new` and forgotten there kept the previous session's value,
    /// in silence (#834). The panel sub-structs are already built
    /// this way: `usb` and `webdav` know how to reset themselves, so
    /// this delegates to them rather than naming their fields here,
    /// and a field added to a panel is that panel's to classify.
    ///
    /// Some fields are neither reset nor carried but *replaced
    /// elsewhere in `reconnect`*: the cancel flag, the failure
    /// channel and the auto-snapshot handles belong to the thread
    /// spawn, which is further down that function. They are listed
    /// with that as their reason, so the classification stays
    /// complete.
    fn reset_for_session(&mut self, fresh: FreshSession) {
        // Read before `fresh.traffic` is moved below: the key and
        // UI-state trackers stamp their entries relative to the
        // session's start, which is the new traffic buffer's.
        let session_start = fresh.traffic.session_start();

        let RyllApp {
            // ── Reset: this session's own state ──────────────────
            event_rx,
            session_state,
            input_tx,
            resize_tx,
            last_sent_resize,
            pending_guest_size,
            surfaces,
            textures,
            cursor_pos,
            cursor_visible,
            cursor_image,
            cursor_texture,
            surface_rect,
            stats,
            last_cadence_key,
            connected,
            error_message,
            mouse_mode,
            pointer,
            last_modifiers,
            held_keys,
            ui_state,
            forwarded_buttons,
            wheel,
            pending_resize,
            last_auto_resize,
            pending_resolution_notify,
            last_notified_resolution,
            bandwidth,
            ping_interval,
            input_rtt,
            channel_ends,
            pending_disconnect_report,
            usb,
            webdav,
            traffic,
            channel_snapshots,
            recent_image_ready_lag_us,
            recent_display_mark_lag_us,
            agent_state,
            paste_hint_shown,
            last_seen_events_dropped,

            // ── Carried: the user's choices ──────────────────────
            // Settings and window state the user set deliberately. A
            // reconnect is not a reason to undo any of them.
            cadence_enabled: _,
            obey_guest_size: _,
            enable_paste: _,
            paste_char_delay_ms: _,
            gaps_popup_open: _,
            // Keyboard state for the menu. A reconnect neither opens
            // nor closes it, and the popup id belongs to the widget,
            // not to the session.
            menu_keyboard: _,
            // The grab follows the mouse mode and the pointer, both
            // of which are re-established by the new session.
            pointer_grab: _,
            show_notifications_panel: _,
            notifications_panel_was_open_last_frame: _,
            traffic_viewer: _,
            screenshot_requested: _,
            // Volume slider position and mute state are host-side
            // (the cpal output gain), not session state; the same
            // `Arc` is handed to the new connection task. See the
            // `vol_for_conn` binding in `reconnect`.
            volume_control: _,
            // A paste failure is the host clipboard's or the guest
            // agent's, and the user dismisses it from the dialog.
            paste_error_message: _,
            cached_clipboard: _,

            // ── Carried: the reconnect machinery itself ──────────
            // `reconnect` is called *by* this state machine, from a
            // `Pending` tick or the modal's button, so resetting any
            // of it here would cancel the attempt being made.
            reconnect_state: _,
            awaiting_reconnect_outcome: _,
            last_modal_at: _,
            // Cleared by the next `SessionInitialized` instead
            // (`events.rs`), and self-expiring within
            // `SERVER_NOTICE_WINDOW` either way.
            last_main_notice: _,
            // Lifetime counters and latches, reported in
            // `session.json` or fired once per run.
            auto_reconnect_count: _,
            auto_snapshot_startup_notified: _,
            last_flap_notification_ts: _,
            // The ticket and its wall-clock expiry are the same
            // across reconnects, so the pre-expiry warning is once
            // per run rather than once per session.
            ticket_expiry_warned: _,
            // The cross-session guards: how recently a session was
            // accepted and a disconnect report written. Both exist
            // to rate-limit across exactly this boundary.
            last_session_initialized_at: _,
            last_disconnect_report_at: _,
            // The id of the session that has just ended. A report
            // written in the gap should name it; the next
            // `SessionInitialized` replaces it.
            current_session_id: _,

            // ── Carried: spans the whole run ─────────────────────
            // The bell history, its snapshots and the shared
            // `AppSnapshot` outlive any one session by design: a
            // reconnect cluster is what the user reads them for.
            notifications: _,
            notification_snapshots: _,
            app_snapshot: _,
            // One capture file per run, so the count of frames
            // dropped into it is the run's too.
            capture: _,
            video_drop_count: _,
            // A bug report being composed. The dialog stays up
            // across a reconnect, and its region selection has
            // already been ended by `end_region_select` at the top
            // of `reconnect`.
            show_bug_dialog: _,
            bug_report_type: _,
            bug_description: _,
            pending_trigger: _,
            window_shot: _,
            pending_bug_report: _,
            region_select_active: _,
            region_drag_start: _,
            region_drag_end: _,

            // ── Carried: fixed at startup ────────────────────────
            // Command line, configuration and host handles. The
            // connection is rebuilt from these, so by definition
            // they outlive it.
            config: _,
            target: _,
            monitors: _,
            reconnect_virtual_disks: _,
            reconnect_share_dir: _,
            bug_report_dir: _,
            egui_ctx: _,
            app_focused: _,
            debug_single_thread_runtime: _,
            h264: _,
            image_cache_cap_bytes: _,
            glz_dictionary_cap_bytes: _,
            preferred_compression: _,
            auto_snapshot_interval: _,
            auto_snapshot_cap: _,

            // ── Replaced further down `reconnect` ────────────────
            // These belong to the thread spawn: the cancel flag is
            // taken at the top of `reconnect` and the new one stored
            // with the spawn, the failure channel is created there,
            // and the auto-snapshot handles are retired by
            // `signal_auto_snapshot_retire` and respawned on the
            // next `SessionInitialized`.
            connection_cancel: _,
            connection_failure_rx: _,
            pending_connection_failure: _,
            auto_snapshot_cancel: _,
            auto_snapshot_thread: _,
            auto_snapshot_retiring: _,
        } = self;

        *event_rx = fresh.event_rx;
        *session_state = fresh.session_state;
        *input_tx = Some(fresh.input_tx);
        *resize_tx = Some(fresh.resize_tx);
        *last_sent_resize = None;
        *pending_guest_size = None;
        surfaces.surfaces.clear();
        textures.clear();
        *cursor_pos = (0, 0);
        *cursor_visible = true;
        *cursor_image = None;
        *cursor_texture = None;
        *surface_rect = egui::Rect::NOTHING;
        *stats = Statistics::default();
        *last_cadence_key = Instant::now();
        *connected = false;
        *error_message = None;
        *mouse_mode = MOUSE_MODE_UNKNOWN;
        pointer.reset();
        *last_modifiers = None;
        *held_keys = HeldKeys::new(session_start);
        *ui_state = UiStateTracker::new(session_start);
        *forwarded_buttons = 0;
        wheel.reset();
        *pending_resize = None;
        *last_auto_resize = None;
        *pending_resolution_notify = None;
        *last_notified_resolution = None;
        // The three status-bar sparklines, which are per-session
        // because `Statistics` above is: a reconnect is the moment an
        // operator looks at the PING and RTT traces to see whether the
        // new link is healthy, and `LATENCY_HISTORY_LEN` samples of
        // the old one arrive at a few hertz, so they would sit in the
        // trace for minutes.
        *bandwidth = BandwidthTracker::new(fresh.byte_counter);
        *ping_interval = LatencyTracker::new();
        *input_rtt = LatencyTracker::new();
        // The same for the two render-lag rings behind
        // `session.json`'s min/max/mean, which would otherwise
        // average two sessions' samples together.
        recent_image_ready_lag_us.clear();
        recent_display_mark_lag_us.clear();
        channel_ends.clear();
        *pending_disconnect_report = None;
        usb.reset_for_session(fresh.usb_tx);
        webdav.reset_for_session(fresh.webdav_tx);
        *traffic = fresh.traffic;
        // A fresh `ChannelSnapshots` is every channel's snapshot at
        // its `Default`, so nothing has to be cleared through it --
        // the main channel's `keepalive_timeout_fired` included, which
        // the old list cleared on the snapshots it was about to
        // discard.
        *channel_snapshots = fresh.channel_snapshots;
        *agent_state = AgentState::Unknown;
        *paste_hint_shown = false;
        // The new session's drop counter starts at zero.
        *last_seen_events_dropped = 0;
    }
}

impl RyllApp {
    pub(super) fn reconnect(&mut self) {
        // The surfaces are cleared below, which would leave a region
        // selection running with nothing to select from: its overlay
        // is drawn over the surface, so it vanishes, while guest
        // input and F8/F11/F12 stay suppressed. Write the report now,
        // while the submit-time surface still exists.
        self.end_region_select(RegionSelectEnd::Reconnecting);
        // Signal the previous attempt (if any) to exit before
        // spawning the next. The previous run_connection sees the
        // flag in its 100 ms select branch and breaks out, which
        // drops its tokio runtime when the spawned thread returns.
        if let Some(prev) = self.connection_cancel.take() {
            prev.store(true, Ordering::Relaxed);
        }
        // The auto-snapshot task about to be replaced holds Arcs to
        // the `traffic` / `channel_snapshots` this function is about
        // to swap out, so its remaining zips would describe a session
        // that no longer exists. Signal now; the respawn moves the
        // handle to the retiring set without waiting for it.
        self.signal_auto_snapshot_retire();

        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_SIZE);
        // A fresh state for the new session, subscribed before it is
        // spawned. Keeping the old receivers would leave this app
        // reading a finished session's last mouse mode.
        let session_state = SessionState::new();
        let (input_tx, input_rx) = mpsc::channel(INPUT_CHANNEL_SIZE);
        let (usb_tx, usb_rx) = mpsc::channel(16);
        let (webdav_tx, webdav_rx) = mpsc::channel(16);
        let (resize_tx, resize_rx) = mpsc::channel(32);
        let resize_tx = Arc::new(resize_tx);

        let byte_counter = Arc::new(ByteCounter::new());
        let traffic = Arc::new(TrafficBuffers::new());
        let channel_snapshots = ChannelSnapshots::new();

        // Every session-scoped field goes back to its just-started
        // value in one place, which the compiler holds to the whole
        // field list. `volume_control` is one of the fields that
        // deliberately survives -- see the `vol_for_conn` binding
        // below for the rationale, and `reset_for_session` for the
        // other fifty-odd.
        self.reset_for_session(FreshSession {
            event_rx,
            session_state: session_state.subscribe(),
            input_tx,
            resize_tx,
            usb_tx,
            webdav_tx,
            traffic: traffic.clone(),
            channel_snapshots,
            byte_counter: byte_counter.clone(),
        });

        let repaint_notify = Arc::new(Notify::new());
        let connection_config: shakenfist_spice_protocol::ConnectionConfig = (&self.config).into();
        let event_tx_clone = event_tx.clone();
        let ctx = self.egui_ctx.clone();
        let bridge_ctx = self.egui_ctx.clone();
        let bridge_notify = repaint_notify.clone();
        let conn_notify = repaint_notify.clone();
        let capture_clone: Option<Arc<dyn shakenfist_spice_renderer::CaptureSink>> = self
            .capture
            .clone()
            .map(|c| c as Arc<dyn shakenfist_spice_renderer::CaptureSink>);
        let counter_clone = byte_counter;
        let traffic_clone: Arc<dyn shakenfist_spice_renderer::TrafficSink> =
            traffic as Arc<dyn shakenfist_spice_renderer::TrafficSink>;
        let snaps_for_conn = self.channel_snapshots.clone();
        let monitors = self.monitors;
        let virtual_disks = self.reconnect_virtual_disks.clone();
        let share_dir = self.reconnect_share_dir.clone();
        // Volume slider position and mute state are host-side
        // state (the cpal output gain), not session state. Hand
        // the *existing* Arc<VolumeControl> to the new connection
        // task so the user's prior choices survive the swap; the
        // old playback channel's clone drops as that task exits.
        let vol_for_conn = self.volume_control.clone();
        let enable_paste = self.enable_paste;
        let log_config_clone = settings::log_config();
        let connection_cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_conn = connection_cancel.clone();
        self.connection_cancel = Some(connection_cancel);
        let focused_for_conn = self.app_focused.clone();
        let single_thread_for_conn = self.debug_single_thread_runtime;
        let h264 = self.h264;
        let image_cache_cap_bytes = self.image_cache_cap_bytes;
        let glz_dictionary_cap_bytes = self.glz_dictionary_cap_bytes;
        let preferred_compression = self.preferred_compression;
        let (failure_tx, failure_rx) = oneshot::channel();
        self.connection_failure_rx = Some(failure_rx);
        self.pending_connection_failure = None;
        // Read here rather than in the closure: the platform queries
        // answer for the UI thread only. See `lock_keys::host_lock_keys`.
        let host_locks = crate::lock_keys::host_lock_keys();

        std::thread::spawn(move || {
            let runtime = build_connection_runtime(single_thread_for_conn);
            runtime.block_on(async {
                // Repaint bridge: wake egui whenever a channel handler
                // signals notify_one() after pushing a ChannelEvent.
                tokio::spawn(async move {
                    loop {
                        bridge_notify.notified().await;
                        bridge_ctx.request_repaint();
                    }
                });

                let clipboard: Option<Arc<dyn ClipboardBackend>> = Some(Arc::new(
                    crate::clipboard_arboard::FocusGatedClipboard::new(
                        Arc::new(ArboardClipboard::new()),
                        focused_for_conn,
                    ),
                ));
                if let Err(e) = shakenfist_spice_renderer::run_connection(
                    connection_config,
                    event_tx_clone,
                    session_state,
                    conn_notify,
                    input_rx,
                    usb_rx,
                    webdav_rx,
                    virtual_disks,
                    share_dir,
                    capture_clone,
                    counter_clone,
                    traffic_clone,
                    snaps_for_conn,
                    monitors,
                    resize_rx,
                    vol_for_conn,
                    enable_paste,
                    log_config_clone,
                    // The host keyboard's locks, so the guest's are
                    // not overwritten with a guess at connect (#523).
                    host_locks,
                    cancel_for_conn,
                    clipboard,
                    shakenfist_spice_renderer::PlaybackOutput::Local,
                    h264,
                    image_cache_cap_bytes,
                    glz_dictionary_cap_bytes,
                    preferred_compression,
                )
                .await
                {
                    // `{:#}`: the dial and TLS errors carry their
                    // cause as anyhow context, which `{}` drops.
                    let message = format!("{e:#}");
                    error!("app: connection error: {}", message);
                    // The receiver is gone if a newer attempt has
                    // superseded this one, which is fine.
                    let _ = failure_tx.send(message);
                }
            });
            ctx.request_repaint();
        });

        info!("app: reconnecting...");
    }

    /// Driven by the disconnect modal's Reconnect button. Counts
    /// as user intervention: clears the cluster-reset window so a
    /// failed manual attempt re-arms the full 3-attempt budget
    /// rather than going straight back to Modal.
    pub(super) fn reconnect_manual(&mut self) {
        // Surface the click in the bell history so the user has visible
        // confirmation that the button registered before the connection
        // actually completes.
        self.push_connection_event(NotifySeverity::Info, "Reconnecting (manual)…".to_string());
        self.reconnect_state = ReconnectState::Idle;
        self.awaiting_reconnect_outcome = false;
        self.last_modal_at = None;
        self.reconnect();
    }

    /// Ask the running auto-snapshot task to retire, without waiting
    /// for it.
    ///
    /// Called on every critical disconnect. Until this existed the
    /// cancel flag was only raised by the *next* `SessionInitialized`,
    /// so a server that accepted one session and then refused every
    /// reconnect left the last task writing full-size zips of a frozen
    /// pcap for as long as ryll stayed open. Nothing anywhere joins
    /// these threads — every caller runs on the egui UI thread and an
    /// in-flight zip write can take seconds; `retire_auto_snapshot_task`
    /// bounds them by counting instead.
    fn signal_auto_snapshot_retire(&self) {
        if let Some(cancel) = &self.auto_snapshot_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Drop the handles of any retiring auto-snapshot threads that
    /// have finished.
    ///
    /// `is_finished` never blocks, so this is safe to call from the
    /// UI thread. Dropping a `JoinHandle` detaches rather than waits,
    /// so the only thing reaping buys is an accurate count for
    /// [`MAX_RETIRING_AUTO_SNAPSHOT_THREADS`] — which is the point:
    /// without it the cap would eventually refuse a respawn on the
    /// strength of threads that exited long ago.
    fn reap_auto_snapshot_threads(&mut self) {
        self.auto_snapshot_retiring
            .retain(|handle| !handle.is_finished());
    }

    /// Ask the running auto-snapshot task to retire and move its
    /// handle to the retiring set, without waiting for it.
    ///
    /// Called immediately before a respawn. Returns `false` when too
    /// many previous threads are still winding down, in which case the
    /// caller must not spawn another: that cap is what bounds thread
    /// growth now that nothing joins. A no-op returning `true` when
    /// the mode is disabled or nothing is running.
    pub(super) fn retire_auto_snapshot_task(&mut self) -> bool {
        self.signal_auto_snapshot_retire();
        self.auto_snapshot_cancel = None;
        self.reap_auto_snapshot_threads();
        if let Some(handle) = self.auto_snapshot_thread.take() {
            self.auto_snapshot_retiring.push(handle);
        }
        if retiring_cap_reached(self.auto_snapshot_retiring.len()) {
            warn!(
                "app: {} auto-snapshot threads are still retiring (cap {}); \
                 not spawning another for this session",
                self.auto_snapshot_retiring.len(),
                MAX_RETIRING_AUTO_SNAPSHOT_THREADS,
            );
            return false;
        }
        true
    }

    /// Spawn the auto-snapshot interval task for the session just
    /// initialized, retiring the outgoing one first.
    ///
    /// Returns whether it spawned: `false` when the retire refused,
    /// which is the caller's cue to stop rather than carry on as if a
    /// task were running.
    pub(super) fn spawn_auto_snapshot_task(&mut self, interval_secs: u64) -> bool {
        // Retire the outgoing task before spawning, so at
        // most one auto-snapshot thread is *running* at any
        // moment. Nothing is joined — this is the UI thread
        // — so the retire can refuse when too many previous
        // threads are still winding down; honour that rather
        // than spawning anyway.
        if !self.retire_auto_snapshot_task() {
            return false;
        }
        let output_dir = self.manual_bug_report_dir().join("auto-snapshots");
        let cap = self.auto_snapshot_cap;
        let byte_cap = crate::auto_snapshot::DEFAULT_AUTO_SNAPSHOT_BYTE_CAP;
        let cancel = Arc::new(AtomicBool::new(false));
        self.auto_snapshot_cancel = Some(cancel.clone());

        // One-shot startup notification — fire only on
        // the first session so reconnects don't spam.
        // Both budgets are quoted: the count alone tells
        // the operator nothing about how much disk the
        // mode is authorised to use.
        if !self.auto_snapshot_startup_notified {
            self.auto_snapshot_startup_notified = true;
            self.push_notification(
                NotifySeverity::Info,
                NotificationSource::Internal,
                format!(
                    "Auto-snapshot mode enabled \
                     — every {}s, max {} snapshots / {} MiB, \
                     saving to {}",
                    interval_secs,
                    cap,
                    byte_cap / (1024 * 1024),
                    output_dir.display(),
                ),
            );
        }

        let state = AutoSnapshotState {
            traffic: self.traffic.clone(),
            channel_snapshots: self.channel_snapshots.clone(),
            app_snapshot: self.app_snapshot.clone(),
            notifications: self.notifications.clone(),
            target: self.target.clone(),
            output_dir,
            interval: Duration::from_secs(interval_secs),
            cap,
            byte_cap,
            cancel,
        };
        let handle = std::thread::spawn(move || {
            // A runtime that will not build means an
            // opt-in diagnostic feature does not start;
            // it is not grounds to abort ryll. The
            // previous `.expect()` here panicked the
            // auto-snapshot thread, losing the mode for
            // the session without saying why.
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    warn!(
                        "auto-snapshot: cannot build tokio runtime, mode \
                         inactive for this session: {}",
                        e
                    );
                    return;
                }
            };
            rt.block_on(crate::auto_snapshot::run_auto_snapshot_loop(state));
        });
        self.auto_snapshot_thread = Some(handle);
        true
    }

    /// Forget the session that has just ended: clear surfaces and
    /// cursor so the next paint shows a clean canvas, and tell the
    /// auto-snapshot task to stop capturing a dead session.
    fn clear_ended_session(&mut self) {
        self.connected = false;
        self.signal_auto_snapshot_retire();
        // As in `reconnect`: end any region selection while the surface
        // it was started over still exists, rather than leave it running
        // over an empty canvas until a reconnect or Escape ends it.
        self.end_region_select(RegionSelectEnd::Disconnected);
        self.surfaces.surfaces.clear();
        self.textures.clear();
        self.cursor_image = None;
        self.cursor_texture = None;
    }

    /// The server sent the main channel's `DISCONNECTING`, so it ended
    /// the session on purpose. Show the `ServerEnded` modal rather than
    /// auto-reconnecting, which against a server where the newest
    /// client wins would take the session straight back from the
    /// client that has just been given it. The display and inputs
    /// channels the server closes next are then ignored, because the
    /// state machine keeps the modal (`ReconnectState::on_disconnect`).
    /// Callers write the disconnect snapshot first, as for
    /// `handle_critical_disconnect`.
    pub(super) fn handle_server_ended(&mut self) {
        let now = Instant::now();
        // Taken, so that it cannot explain a later session's end.
        let notice = server_notice(self.last_main_notice.take().as_ref(), now);
        self.clear_ended_session();
        let policy = self.reconnect_policy();
        let Some(new_state) =
            self.reconnect_state
                .on_server_ended(notice, policy, SystemTime::now())
        else {
            return;
        };
        info!("app: the server ended the session; not reconnecting");
        self.awaiting_reconnect_outcome = false;
        self.last_modal_at = Some(now);
        if let ReconnectState::Modal(variant) = &new_state {
            let (severity, message) = modal_variant_notification(variant);
            self.push_connection_event(severity, message);
        }
        self.reconnect_state = new_state;
    }

    /// Drive the `ReconnectState` machine in response to a critical
    /// disconnect (Main/Display/Inputs going down, or any
    /// `ChannelEvent::Error`). Callers are responsible for writing
    /// the disconnect snapshot before invoking this — keeping the
    /// snapshot at the call site avoids double-writing when the
    /// `Disconnected` handler has already snapshotted for the
    /// channel-storm path.
    pub(super) fn handle_critical_disconnect(&mut self, message: String) {
        let awaiting = self.awaiting_reconnect_outcome;
        let now = Instant::now();
        let now_wall = SystemTime::now();
        let policy = self.reconnect_policy();
        let new_state = self.reconnect_state.on_disconnect(
            awaiting,
            self.last_modal_at,
            now,
            now_wall,
            policy,
            message.clone(),
        );

        // Even if the state machine ignores the event, the
        // connection itself has gone.
        self.clear_ended_session();

        let Some(new_state) = new_state else {
            // Duplicate storm event — state unchanged, no-op.
            return;
        };

        if awaiting {
            self.awaiting_reconnect_outcome = false;
        }

        if let ReconnectState::Pending { attempt, .. } = &new_state {
            self.auto_reconnect_count = self.auto_reconnect_count.saturating_add(1);
            if *attempt == 1 {
                // Initial disconnect — announce the start of the auto-retry cycle.
                self.push_connection_event(
                    NotifySeverity::Warn,
                    "Connection lost — reconnecting…".to_string(),
                );
            } else {
                // attempt > 1: the previous attempt just failed. Recorded under
                // NotificationSource::Connection.
                self.push_connection_event(
                    NotifySeverity::Warn,
                    format!("Reconnect attempt {} failed: {}", attempt - 1, message),
                );
            }
        }
        if let ReconnectState::Modal(variant) = &new_state {
            self.last_modal_at = Some(now);
            // The transition into Modal{Generic} via the
            // awaiting-outcome path is itself an attempt failure —
            // the user's three retries have been spent.
            if awaiting && matches!(variant, ModalVariant::Generic { .. }) {
                self.push_connection_event(
                    NotifySeverity::Warn,
                    format!(
                        "Reconnect attempt {} failed: {}",
                        MAX_RECONNECT_ATTEMPTS, message,
                    ),
                );
            }
            // Also surface the Modal entry itself as a connection event so the
            // bell history records the cycle's terminal state. The modal pops
            // in parallel; users who dismiss it reflexively still see the
            // event in the notification log.
            let (severity, modal_msg) = modal_variant_notification(variant);
            self.push_connection_event(severity, modal_msg);
            // Clock-skew check: when we land in Generic Modal,
            // the ticket should have been good (otherwise we'd
            // have taken the OneShotConsumed/TicketExpired path).
            // If `ticket-valid-until` is set and still in the
            // future, the 3 failures are suspicious — log a hook
            // so future investigations have something to grep.
            if let (ModalVariant::Generic { .. }, Some(expiry)) =
                (variant, policy.ticket_valid_until)
            {
                if now_wall < expiry {
                    warn!(
                        "app: 3 reconnect attempts failed but ticket-valid-until \
                         is still in the future ({:?}); possible clock skew or \
                         server-side issue independent of ticket expiry",
                        expiry
                    );
                }
            }
        }

        self.reconnect_state = new_state;
    }

    /// Derive the `ReconnectPolicy` from the active `.vv`
    /// config. Read at every disconnect / tick — cheap, and
    /// avoids caching state that would have to be re-synced if
    /// Config ever became mutable.
    pub(super) fn reconnect_policy(&self) -> ReconnectPolicy {
        ReconnectPolicy {
            ticket_is_single_use: self.config.ticket_is_single_use,
            ticket_valid_until: self.config.ticket_valid_until,
        }
    }

    /// The current attempt's connection task returned an error: it
    /// could not set a session up. Before this existed the error was
    /// only logged, which left a failed first connect showing
    /// "Connecting..." and a failed auto-retry showing "Reconnecting…"
    /// for as long as ryll stayed open.
    pub(super) fn handle_connection_failed(&mut self, message: String) {
        self.push_connection_event(
            NotifySeverity::Error,
            format!("Connection attempt failed: {}", message),
        );

        // The server ended the session while this attempt was still
        // linking channels, which is why it failed. The modal saying so
        // stays: see `ReconnectState::on_connect_failed`.
        let Some(new_state) = self.reconnect_state.on_connect_failed(message.clone()) else {
            info!("app: connection attempt failed after the server ended the session");
            return;
        };

        if self.connected || self.awaiting_reconnect_outcome {
            // Either a session was set up before the failure (a
            // secondary channel would not open), so this is a
            // disconnect and the ticket policy applies, or this was an
            // auto-retry, whose budget the state machine keeps.
            self.maybe_write_disconnect_snapshot("connect", &message, "ConnectFailed");
            self.handle_critical_disconnect(message);
            return;
        }

        // A first attempt or a manual Reconnect that never reached a
        // session. That is usually a mistyped port or a server that is
        // down rather than a ryll bug, and the zip would hold no
        // traffic, so only write one when the user asked for bug
        // reports or a capture.
        if self.bug_report_dir.is_some() || self.capture.is_some() {
            self.maybe_write_disconnect_snapshot("connect", &message, "ConnectFailed");
        }

        // Routing this through `handle_critical_disconnect` would retry
        // silently in the background and, for a `delete-this-file=1`
        // ticket, claim the ticket was consumed by a session that never
        // existed. Say what happened instead.
        self.reconnect_state = new_state;
        self.last_modal_at = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::{retiring_cap_reached, MAX_RETIRING_AUTO_SNAPSHOT_THREADS};

    /// The count passed to `retiring_cap_reached` already includes the
    /// handle the retire just pushed, so the cap is reached at the
    /// constant and not one past it. `>` instead of `>=` admitted a
    /// fifth thread and then logged `5 ... (cap 4)`; see issue #716.
    #[test]
    fn cap_is_reached_at_the_constant_not_one_past_it() {
        const CAP: usize = MAX_RETIRING_AUTO_SNAPSHOT_THREADS;
        assert_eq!(CAP, 4);

        // Below the cap a respawn is permitted.
        assert!(!retiring_cap_reached(0));
        assert!(!retiring_cap_reached(CAP - 1));

        // At the cap it is refused, so the warn can never name a
        // count larger than the cap it quotes.
        assert!(retiring_cap_reached(CAP));

        // And past it, for the reap-raced case.
        assert!(retiring_cap_reached(CAP + 1));
    }
}
