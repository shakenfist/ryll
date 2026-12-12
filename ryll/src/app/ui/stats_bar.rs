use std::time::Instant;

use eframe::egui;
use shakenfist_spice_protocol::NotifySeverity;

use crate::app::reconnect::ReconnectState;
use crate::app::trigger_snapshot::REGION_SELECT_PENDING;
use crate::app::RyllApp;
use crate::bugreport::BugReportType;
use crate::input_egui::HostShortcut;
use crate::notifications::{self as notifications, NotificationSource};
use crate::reconnect_policy::MAX_RECONNECT_ATTEMPTS;
use crate::snapshot::AppSnapshot;
use crate::streaming_state::{self, StreamingState};

/// The stats-bar auto-snapshot line and its hover text: zips on disk
/// over the retention cap, with this session's write and prune counts
/// behind the pointer.
///
/// The two numbers in the label have to be the same quantity, because
/// the `/` reads as a ratio. `auto_snapshots_saved` is a monotonic
/// lifetime counter and `--auto-snapshot-cap` is an on-disk retention
/// cap, so rendering one over the other gave a numerator any session
/// outliving `cap * interval` exceeded: an operator reported `97/20`
/// and reasonably read it as pruning having failed, when the directory
/// held exactly 20 files. `auto_snapshots_on_disk` is what the last
/// listing of the directory counted, which is the quantity the cap
/// bounds.
///
/// A `None` numerator renders as `?`, not as 0. The field is only
/// written by a listing that succeeded -- the startup seed or a
/// prune -- so `None` means no listing has ever managed to read the
/// directory. A directory whose mode bits allow a write but not a
/// `read_dir` stays in that state for the whole session: writes keep
/// landing, every prune returns `None`, and `0/20` over 20 real zips
/// would be the same fabricated number as the `97/20` this line was
/// changed to stop showing, arrived at from the third direction. The
/// `warn` from the failed listing is where the operator finds out
/// why.
///
/// Takes the whole [`AppSnapshot`] rather than the numbers, so the
/// choice of *which* field reaches the numerator -- the thing that
/// regressed -- is made here where a test can see it, instead of at
/// the call site in `draw_stats_bar`, which no test can reach because
/// nothing in the tree constructs a `RyllApp`.
fn auto_snapshot_label(snap: &AppSnapshot, cap: usize) -> (String, String) {
    // "listing", not "prune": between session start and the first
    // successful write+prune the number comes from the startup seed,
    // so naming the prune would name an event that has not happened
    // for the first full interval -- a small instance of the same
    // mismatch this line exists to fix.
    let on_disk = match snap.auto_snapshots_on_disk {
        Some(n) => n.to_string(),
        None => "?".to_string(),
    };
    (
        format!("Auto-snapshot: {}/{}", on_disk, cap),
        match snap.auto_snapshots_on_disk {
            Some(n) => format!(
                "{} zips on disk as of the last directory listing, \
                 which the cap bounds. {} written and {} pruned this \
                 session.",
                n, snap.auto_snapshots_saved, snap.auto_snapshots_pruned
            ),
            None => format!(
                "No listing of the output directory has succeeded yet, \
                 so the number of zips on disk is unknown -- see the \
                 log for why. {} written and {} pruned this session.",
                snap.auto_snapshots_saved, snap.auto_snapshots_pruned
            ),
        },
    )
}

impl RyllApp {
    pub(in crate::app) fn draw_stats_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let streaming_state = self.classify_streaming_state();

        // Statistics panel (bottom) — rendered before CentralPanel
        // so egui reserves its space correctly.
        let is_maximized = ctx.input(|i| {
            i.viewport().maximized.unwrap_or(false) || i.viewport().fullscreen.unwrap_or(false)
        });

        let stats_frame = egui::Frame::NONE
            .inner_margin(egui::Margin::symmetric(4, 2))
            .fill(ctx.style_of(ctx.theme()).visuals.panel_fill);
        // egui 0.35: `TopBottomPanel`/`SidePanel` were unified into
        // `Panel`, and `show_animated(ctx, bool, …)` became
        // `show_collapsible(ui, &mut bool, …)`. The bool is taken by
        // `&mut` so the panel can flip it; we recompute it from
        // `is_maximized` every frame, so a flip is harmless.
        let mut show_stats = !is_maximized;
        egui::Panel::bottom("stats")
            .frame(stats_frame)
            .show_collapsible(ui, &mut show_stats, |ui| {
                ui.horizontal(|ui| {
                    self.draw_stats_metrics(ui);

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        self.draw_volume_controls(ui);
                        self.draw_streaming_indicator(ui, &streaming_state);
                        self.draw_agent_indicator(ui);
                        self.draw_bandwidth_sparkline(ui);
                        self.draw_notification_bell(ui);
                        self.draw_panel_menu(ui);
                    });
                });
            });
    }

    // Compute the live streaming-state classification once per frame.
    // The result drives the status-bar indicator below; a fired
    // notification (Flapping + cool-down elapsed) is pushed before we
    // render so the bell can pick it up on the same frame.
    fn classify_streaming_state(&mut self) -> StreamingState {
        let snap = self
            .channel_snapshots
            .display
            .lock()
            .expect("lock poisoned");
        // `classify` borrows the snapshot; nothing is copied out of
        // it here. The per-stream detail the tooltip wants is read
        // back under the lock inside `on_hover_ui` below, on the
        // frames the pointer is actually over the indicator —
        // cloning `streams_active` (two heap Strings per stream)
        // every frame to serve a tooltip almost nobody is looking
        // at was pure waste on the UI thread.
        let (state, notif) = streaming_state::classify(
            &snap,
            Instant::now(),
            self.traffic.session_start(),
            self.last_flap_notification_ts,
        );
        drop(snap);
        if let Some(notification) = notif {
            self.last_flap_notification_ts = Some(Instant::now());
            self.push_notification(
                NotifySeverity::Warn,
                NotificationSource::Internal,
                notification.message,
            );
        }
        state
    }

    fn draw_stats_metrics(&mut self, ui: &mut egui::Ui) {
        if !self.input_rtt.history.is_empty() {
            ui.label(format!("RTT: {}", self.input_rtt.label()))
                .on_hover_text(
                    "Round trip on the inputs channel, from a pointer move \
                     to the server's acknowledgement. Measured only while \
                     the pointer moves.",
                );
            ui.separator();
        }
        if !self.ping_interval.history.is_empty() {
            ui.label(format!("PING interval: {}", self.ping_interval.label()));
        }
        if self.ping_interval.history.len() >= 2 {
            let max_val = self
                .ping_interval
                .history
                .iter()
                .cloned()
                .fold(1.0f32, f32::max);
            let sparkline_w = 80.0;
            let sparkline_h = 12.0;
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(sparkline_w, sparkline_h), egui::Sense::hover());
            let painter = ui.painter_at(rect);
            let n = self.ping_interval.history.len();
            let bar_w = sparkline_w / n as f32;
            for (i, &val) in self.ping_interval.history.iter().enumerate() {
                let h = (val / max_val) * sparkline_h;
                let x = rect.min.x + i as f32 * bar_w;
                let bar = egui::Rect::from_min_max(
                    egui::pos2(x, rect.max.y - h),
                    egui::pos2(x + bar_w - 0.5, rect.max.y),
                );
                painter.rect_filled(bar, 0.0, egui::Color32::from_rgb(180, 140, 80));
            }
        }
        if !self.ping_interval.history.is_empty() {
            ui.separator();
        }

        // Sliding-window FPS from DisplayMark timestamps. A
        // single-entry window yields elapsed == 0.0 and shows
        // no label, like the empty window.
        if let (Some(oldest), Some(newest)) = (
            self.stats.frame_times.first(),
            self.stats.frame_times.last(),
        ) {
            let elapsed = newest.duration_since(*oldest).as_secs_f64();
            if elapsed > 0.0 {
                let fps = (self.stats.frame_times.len() - 1) as f64 / elapsed;
                ui.label(format!("FPS: {:.1}", fps));
            }
        }

        if self.cadence_enabled {
            ui.separator();
            ui.label("Cadence: ON");
        }

        // Show the auto-snapshot counter only when the mode is
        // active (hiding the line avoids visual noise in normal
        // sessions).
        if let Some(_interval_secs) = self.auto_snapshot_interval {
            // `into_inner` rather than a zeroed fallback: a poisoned
            // mutex means some other thread panicked, not that the
            // directory is empty, and `Auto-snapshot: 0/20` is exactly
            // the dishonest number this line was changed to stop
            // showing. The data behind a poisoned lock is still the
            // last value written to it.
            let (label, hover) = {
                let snap = self
                    .app_snapshot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                auto_snapshot_label(&snap, self.auto_snapshot_cap)
            };
            ui.separator();
            ui.label(label).on_hover_text(hover);
        }

        if let ReconnectState::Pending { attempt, .. } = &self.reconnect_state {
            ui.separator();
            ui.colored_label(
                egui::Color32::from_rgb(220, 160, 60),
                format!("Reconnecting… ({}/{})", attempt, MAX_RECONNECT_ATTEMPTS),
            );
        }

        if let Some(desc) = self.usb.device_description() {
            ui.separator();
            ui.label(format!("USB: {}", desc));
        }
    }

    fn draw_volume_controls(&mut self, ui: &mut egui::Ui) {
        let vol = &self.volume_control;
        let mut muted = vol.muted();
        if ui.small_button(if muted { "🔇" } else { "🔊" }).clicked() {
            muted = !muted;
            vol.set_muted(muted);
        }
        let mut v = vol.volume() as f32;
        let slider = egui::Slider::new(&mut v, 0.0..=100.0).show_value(false);
        if ui
            .add_sized([80.0, ui.available_height()], slider)
            .changed()
        {
            vol.set_volume(v as u8);
        }
    }

    fn draw_streaming_indicator(&mut self, ui: &mut egui::Ui, streaming_state: &StreamingState) {
        // Live streaming indicator. Sits to the left of the
        // volume controls (which stay rightmost as the
        // operator-action zone) and to the right of the
        // bandwidth sparkline. Glyph: ▶ (U+25B6) — a Unicode
        // triangle that egui's default font renders cleanly on
        // every platform we ship to. 📹 is a colour emoji and
        // renders as a tofu box in egui's monochrome font; ▶
        // keeps the visual cue (something "playing") without
        // the font problem.
        let icon_colour = match &streaming_state {
            StreamingState::Off => egui::Color32::from_rgb(120, 120, 120),
            StreamingState::Active => egui::Color32::from_rgb(60, 180, 60),
            StreamingState::RecentlyDestroyed { .. } => egui::Color32::from_rgb(220, 160, 60),
            StreamingState::Flapping { .. } => egui::Color32::from_rgb(220, 60, 60),
        };
        let icon_text = egui::RichText::new("\u{25B6}").color(icon_colour);
        let icon_resp = ui.label(icon_text);
        // Every string below is built inside the hover
        // closure, which egui only runs on the frames the
        // tooltip is actually shown.
        icon_resp.on_hover_ui(|ui| match &streaming_state {
            StreamingState::Off => {
                ui.label("No streams active");
            }
            StreamingState::Active => {
                let snap = self
                    .channel_snapshots
                    .display
                    .lock()
                    .expect("lock poisoned");
                let active = &snap.streams_active;
                ui.label(format!(
                    "{} active stream{}",
                    active.len(),
                    if active.len() == 1 { "" } else { "s" },
                ));
                let now_secs = self.traffic.elapsed().as_secs_f64();
                for s in active {
                    let codec = match s.codec_type {
                        1 => "MJPEG".to_string(),
                        2 => "VP8".to_string(),
                        3 => "H264".to_string(),
                        4 => "VP9".to_string(),
                        5 => "H265".to_string(),
                        other => format!("codec{}", other),
                    };
                    let lifetime = (now_secs - s.created_at_secs).max(0.0);
                    // `frames` counts painted frames, so a
                    // stream whose dest rect encloses no
                    // pixels reads as zero while frames
                    // arrive. Say where they went.
                    let dropped = if s.frames_dropped_empty_dest > 0 {
                        format!(" dropped={}", s.frames_dropped_empty_dest)
                    } else {
                        String::new()
                    };
                    ui.label(format!(
                        "codec={} {}x{} frames={}{} lifetime={:.0}s",
                        codec,
                        s.stream_width,
                        s.stream_height,
                        s.frames_decoded_ok,
                        dropped,
                        lifetime,
                    ));
                }
            }
            StreamingState::RecentlyDestroyed { secs_since } => {
                ui.label(format!("Last stream destroyed {:.1}s ago", secs_since));
            }
            StreamingState::Flapping {
                destroys_in_window,
                window_secs,
                mean_lifetime_secs,
            } => {
                ui.label(format!(
                    "Streams flapping: {} destroys in {:.0} s, \
                     mean lifetime {:.1} s",
                    destroys_in_window, window_secs, mean_lifetime_secs,
                ));
            }
        });
    }

    fn draw_agent_indicator(&mut self, ui: &mut egui::Ui) {
        // Guest agent indicator: what clipboard sharing and
        // guest resizing depend on (#537).
        ui.separator();
        let agent = self.agent_state;
        ui.label(egui::RichText::new("Agent").color(agent.indicator_colour()))
            .on_hover_text(agent.tooltip());

        ui.separator();
    }

    fn draw_bandwidth_sparkline(&mut self, ui: &mut egui::Ui) {
        ui.allocate_ui_with_layout(
            egui::vec2(75.0, ui.available_height()),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.label(self.bandwidth.label());
            },
        );
        if self.bandwidth.history.len() >= 2 {
            let max_val = self
                .bandwidth
                .history
                .iter()
                .cloned()
                .fold(1.0f32, f32::max);
            let sparkline_w = 80.0;
            let sparkline_h = 12.0;
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(sparkline_w, sparkline_h), egui::Sense::hover());
            let painter = ui.painter_at(rect);
            let n = self.bandwidth.history.len();
            let bar_w = sparkline_w / n as f32;
            for (i, &val) in self.bandwidth.history.iter().enumerate() {
                let h = (val / max_val) * sparkline_h;
                let x = rect.min.x + i as f32 * bar_w;
                let bar = egui::Rect::from_min_max(
                    egui::pos2(x, rect.max.y - h),
                    egui::pos2(x + bar_w - 0.5, rect.max.y),
                );
                painter.rect_filled(bar, 0.0, egui::Color32::from_rgb(80, 180, 80));
            }
        }
    }

    fn draw_notification_bell(&mut self, ui: &mut egui::Ui) {
        // Bell notification button
        let (unread_count, bell_severity) = self
            .notifications
            .lock()
            .map(|s| (s.unread_count(), s.highest_bell_severity()))
            .unwrap_or((0, None));

        let mut bell_text = egui::RichText::new("\u{1F514}");
        if let Some(sev) = bell_severity {
            let (_, colour) = notifications::severity_visuals(sev);
            if let Some(c) = colour {
                bell_text = bell_text.color(c);
            }
        }
        let bell_button = ui.add(egui::Button::new(bell_text));
        let bell_button = if unread_count > 0 {
            bell_button.on_hover_text(format!(
                "{} unread notification{}",
                unread_count,
                if unread_count == 1 { "" } else { "s" },
            ))
        } else {
            bell_button
        };
        if bell_button.clicked() {
            self.show_notifications_panel = !self.show_notifications_panel;
        }
    }

    fn draw_panel_menu(&mut self, ui: &mut egui::Ui) {
        ui.separator();
        let menu = ui.menu_button("☰", |ui| {
            ui.checkbox(&mut self.obey_guest_size, "Obey guest size hints");
            ui.separator();
            let mut traffic_open = self.traffic_viewer.is_open();
            if ui.checkbox(&mut traffic_open, "Traffic").changed() {
                self.traffic_viewer.set_open(traffic_open);
            }
            let mut usb_open = self.usb.is_open();
            if ui.checkbox(&mut usb_open, "USB").changed() {
                self.usb.set_open(usb_open);
            }
            let mut webdav_open = self.webdav.is_open();
            if ui.checkbox(&mut webdav_open, "Folders").changed() {
                self.webdav.set_open(webdav_open);
            }
            // The protocol-gap window used to be reached from a
            // `Gaps: N` status-bar button, which the notifications
            // work replaced with the bell. The bell shows gap
            // notifications as they arrive; this window shows the
            // sorted table of distinct `warn_once` keys for the
            // session, which nothing else surfaces.
            ui.checkbox(&mut self.gaps_popup_open, "Protocol gaps");
            // Disabled during region selection, as
            // their F8 and F12 shortcuts are.
            let menu_enabled = !self.region_select_active;
            if ui
                .add_enabled(
                    menu_enabled,
                    egui::Button::new("Screenshot")
                        .shortcut_text(HostShortcut::Screenshot.key().name()),
                )
                .on_disabled_hover_text(REGION_SELECT_PENDING)
                .clicked()
            {
                // Opened next frame, after that frame's
                // input is forwarded.
                self.screenshot_requested = true;
                ui.ctx().request_repaint();
                ui.close();
            }
            if ui
                .add_enabled(
                    menu_enabled,
                    egui::Button::new("Report").shortcut_text(HostShortcut::BugReport.key().name()),
                )
                .on_disabled_hover_text(REGION_SELECT_PENDING)
                .clicked()
            {
                self.open_bug_dialog(BugReportType::Display, String::new());
                ui.close();
            }
            if self.enable_paste {
                ui.separator();
                let label = egui::Button::new("Paste").shortcut_text("Ctrl+Alt+V");
                let enabled = !self.agent_state.connected();
                let response = ui.add_enabled(enabled, label);
                if response.clicked() {
                    self.trigger_paste();
                    ui.close();
                }
                if !enabled {
                    response.on_disabled_hover_text("vdagent is connected — use Ctrl+V instead");
                }
            }
        });

        self.menu_keyboard.attach(ui.ctx(), &menu.response);
    }
}

#[cfg(test)]
mod tests {
    use super::{auto_snapshot_label, AppSnapshot};

    fn snapshot(saved: u64, pruned: u64, on_disk: Option<u64>) -> AppSnapshot {
        AppSnapshot {
            auto_snapshots_saved: saved,
            auto_snapshots_pruned: pruned,
            auto_snapshots_on_disk: on_disk,
            ..AppSnapshot::default()
        }
    }

    /// The numerator is the zips on disk, so it is bounded by the cap
    /// it is rendered over.
    ///
    /// The reported case, verbatim: `saved: 96, pruned: 76` with 20
    /// files on disk, which the old `{saved}/{cap}` rendered as
    /// `96/20`. Passing all three counters in is what makes this a
    /// test of the field selection rather than of `format!` -- a
    /// helper that reached for `auto_snapshots_saved` again would
    /// render `96/20` and fail here. See issue #433.
    #[test]
    fn label_shows_zips_on_disk_against_the_cap() {
        let (label, _) = auto_snapshot_label(&snapshot(96, 76, Some(20)), 20);
        assert_eq!(label, "Auto-snapshot: 20/20");

        // Mid-session, below the cap: still the on-disk count, and
        // still not the lifetime saves.
        let (label, _) = auto_snapshot_label(&snapshot(41, 38, Some(3)), 20);
        assert_eq!(label, "Auto-snapshot: 3/20");

        // A directory a listing found empty renders as a real zero.
        let (label, _) = auto_snapshot_label(&snapshot(0, 0, Some(0)), 20);
        assert_eq!(label, "Auto-snapshot: 0/20");
    }

    /// An unmeasured directory renders `?`, never 0.
    ///
    /// The third route to a fabricated `0/{cap}`, after the lifetime
    /// numerator of issue #433 and the overwrite a failed prune used
    /// to perform: a session whose *every* listing failed, which is
    /// what a directory with the write bit but not the read bit
    /// produces. `saved: 96` is passed deliberately -- the writes
    /// succeeded, so the session has plenty of numbers to reach for,
    /// and the only honest answer to "how many are on disk" is still
    /// that nobody knows.
    #[test]
    fn label_shows_a_question_mark_when_no_listing_has_succeeded() {
        let (label, hover) = auto_snapshot_label(&snapshot(96, 0, None), 20);
        assert_eq!(label, "Auto-snapshot: ?/20");
        // The numerator specifically, since the cap in the denominator
        // legitimately contains a 0.
        assert!(
            !label.contains(": 0/"),
            "a 0 numerator is the bug: {}",
            label
        );
        // The hover says why, and still carries the session counters.
        assert!(hover.contains("No listing"), "{}", hover);
        assert!(hover.contains("96 written"), "{}", hover);
    }

    /// The hover text carries the session counters the label dropped,
    /// so the lifetime numbers are still reachable -- they were the
    /// label's numerator before issue #433, and an operator who was
    /// reading them there should not lose them.
    #[test]
    fn hover_text_keeps_the_session_counters() {
        let (_, hover) = auto_snapshot_label(&snapshot(96, 76, Some(20)), 20);
        assert!(hover.contains("20 zips on disk"), "{}", hover);
        assert!(hover.contains("96 written"), "{}", hover);
        assert!(hover.contains("76 pruned"), "{}", hover);
    }

    /// The hover names a listing, not a prune.
    ///
    /// For the first full interval the number comes from the startup
    /// seed, so "as of the last prune" named an event that had not
    /// happened. "Listing" covers the seed and the prune both.
    #[test]
    fn hover_text_attributes_the_number_to_a_listing() {
        let (_, hover) = auto_snapshot_label(&snapshot(0, 0, Some(20)), 20);
        assert!(
            hover.contains("as of the last directory listing"),
            "{}",
            hover
        );
        assert!(
            !hover.contains("prune."),
            "the number can come from the startup seed: {}",
            hover
        );
    }
}
