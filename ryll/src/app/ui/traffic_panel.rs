use std::time::{Duration, Instant};

use eframe::egui;

use crate::bugreport::format_size;
use crate::traffic::{TrafficBuffers, TrafficDirection, TrafficViewEntry, CHANNELS};

/// Maximum entries shown in the traffic viewer.
const TRAFFIC_VIEWER_MAX_ENTRIES: usize = 200;

/// How often the traffic viewer refreshes from the ring buffers.
const TRAFFIC_VIEWER_REFRESH_MS: u64 = 250;

/// One channel's filter checkbox.
struct ChannelFilter {
    /// The channel name as the ring buffers and the entries spell it.
    channel: &'static str,
    /// What the checkbox is called on screen.
    label: &'static str,
    /// Whether this channel's rows are shown.
    enabled: bool,
}

/// What to call a channel on its checkbox.
///
/// Only the channels in `CHANNELS` can be asked for, so the
/// fallthrough is unreachable in practice; it returns the name rather
/// than panicking because a missing label is not worth a crash, and
/// `every_channel_has_a_label` is what keeps it unreached.
fn channel_label(channel: &str) -> &'static str {
    match channel {
        "main" => "Main",
        "display" => "Display",
        "inputs" => "Inputs",
        "cursor" => "Cursor",
        "usbredir" => "USB",
        "playback" => "Playback",
        _ => "Other",
    }
}

/// The colour a channel's rows are drawn in.
fn channel_color(channel: &str) -> egui::Color32 {
    match channel {
        "main" => egui::Color32::from_rgb(120, 160, 255),
        "display" => egui::Color32::from_rgb(100, 200, 100),
        "inputs" => egui::Color32::from_rgb(255, 180, 80),
        "cursor" => egui::Color32::from_rgb(200, 130, 255),
        "usbredir" => egui::Color32::from_rgb(255, 100, 100),
        "playback" => egui::Color32::from_rgb(100, 200, 200),
        _ => egui::Color32::GRAY,
    }
}

/// State of the traffic viewer side panel.
pub(in crate::app) struct TrafficViewer {
    open: bool,
    entries: Vec<TrafficViewEntry>,
    last_refresh: Instant,
    paused: bool,
    /// One filter per channel that has a ring buffer, in `CHANNELS`
    /// order. Built from that list rather than written out again: the
    /// hand-kept copy this replaces had drifted, offering a "WebDAV"
    /// checkbox and a webdav colour for a channel that records no
    /// traffic, so neither could ever match a row and toggling the
    /// checkbox could not change what was on screen (#838).
    filters: Vec<ChannelFilter>,
}

impl TrafficViewer {
    pub(in crate::app) fn new() -> Self {
        Self {
            open: false,
            entries: Vec::new(),
            last_refresh: Instant::now(),
            paused: false,
            filters: CHANNELS
                .iter()
                .map(|channel| ChannelFilter {
                    channel,
                    label: channel_label(channel),
                    enabled: true,
                })
                .collect(),
        }
    }

    /// Should a row from `channel` be shown?
    ///
    /// A channel with no filter is shown rather than hidden: the
    /// filters cover every channel that can record traffic, so an
    /// unrecognised name means something new arrived that the user
    /// has not been given a way to hide, and showing it is the
    /// failure that is visible rather than silent.
    fn is_visible(&self, channel: &str) -> bool {
        self.filters
            .iter()
            .find(|f| f.channel == channel)
            .is_none_or(|f| f.enabled)
    }

    pub(in crate::app) fn is_open(&self) -> bool {
        self.open
    }

    pub(in crate::app) fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    pub(in crate::app) fn toggle(&mut self) {
        self.open = !self.open;
    }

    pub(in crate::app) fn refresh(&mut self, traffic: &TrafficBuffers) {
        // Refresh traffic viewer entries periodically
        if self.open
            && !self.paused
            && self.last_refresh.elapsed() >= Duration::from_millis(TRAFFIC_VIEWER_REFRESH_MS)
        {
            self.entries = traffic.recent_view_entries(TRAFFIC_VIEWER_MAX_ENTRIES);
            self.last_refresh = Instant::now();
        }
    }

    pub(in crate::app) fn show(&mut self, ui: &mut egui::Ui, traffic: &TrafficBuffers) {
        // Traffic viewer side panel (conditional)
        if self.open {
            egui::Panel::right("traffic_viewer")
                .default_size(350.0)
                .show(ui, |ui| {
                    // Header
                    ui.horizontal(|ui| {
                        ui.heading("Traffic");
                        if ui
                            .small_button(if self.paused { "Resume" } else { "Pause" })
                            .clicked()
                        {
                            self.paused = !self.paused;
                        }
                        ui.label(format!("{} msgs", self.entries.len()));
                    });

                    // Channel filters, one per channel that records
                    // traffic.
                    ui.horizontal(|ui| {
                        for filter in &mut self.filters {
                            ui.checkbox(&mut filter.enabled, filter.label);
                        }
                    });
                    ui.separator();

                    // Scrollable message list
                    let stick = !self.paused;
                    let now_elapsed = traffic.elapsed();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(stick)
                        .show(ui, |ui| {
                            for entry in &self.entries {
                                if !self.is_visible(entry.channel) {
                                    continue;
                                }

                                let relative =
                                    entry.timestamp.as_secs_f64() - now_elapsed.as_secs_f64();
                                let dir = match entry.direction {
                                    TrafficDirection::Sent => "\u{2192}",
                                    TrafficDirection::Received => "\u{2190}",
                                };
                                let channel_color = channel_color(entry.channel);
                                let size_str = format_size(entry.wire_size);

                                ui.horizontal(|ui| {
                                    ui.monospace(format!("{:>7.1}s", relative));
                                    ui.colored_label(
                                        channel_color,
                                        format!("{:<8}", entry.channel),
                                    );
                                    ui.monospace(dir);
                                    ui.label(entry.message_name);
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.monospace(size_str);
                                        },
                                    );
                                });
                            }
                        });
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── TrafficViewer refresh gating ────────────────────
    //
    // `refresh` is called once per frame and has to do nothing
    // almost every time. Three conditions stop it: the panel being
    // closed, the user having pressed Pause, and the 250 ms interval
    // not having elapsed. Pause is the one with a user-visible
    // promise behind it -- the list is meant to hold still while the
    // user reads it -- so each condition gets its own test rather
    // than being covered incidentally by the happy path.
    //
    // Private fields are read and written directly: an accessor
    // existing only for a test would be unused in production and
    // `make lint` rejects dead code.

    /// Buffers holding one recorded message, so a refresh that runs
    /// is distinguishable from one that does not.
    fn traffic_with_one_entry() -> TrafficBuffers {
        let traffic = TrafficBuffers::new();
        traffic.record_received("main", 1, "TEST", &[0u8; 16]);
        traffic
    }

    /// A viewer whose refresh interval has already elapsed, so only
    /// the `open` and `paused` conditions are left to decide.
    fn viewer_due_for_refresh() -> TrafficViewer {
        let mut v = TrafficViewer::new();
        v.last_refresh = Instant::now() - Duration::from_secs(1);
        v
    }

    #[test]
    fn new_starts_closed_running_and_unfiltered() {
        let v = TrafficViewer::new();
        assert!(!v.is_open());
        assert!(!v.paused);
        assert!(v.entries.is_empty());
        for filter in &v.filters {
            assert!(
                filter.enabled,
                "the {} filter starts on, so nothing is hidden",
                filter.channel,
            );
        }
    }

    // ── Filters against the channels that record (#838) ─
    //
    // The viewer used to list its channels a second time, by hand,
    // and the copy had drifted: a "WebDAV" checkbox and a webdav
    // colour existed for a channel with no ring buffer, so no row
    // could ever carry that name and the checkbox could not change
    // anything on screen. These tests tie the filters to `CHANNELS`
    // in both directions, which is what stops a filter for a channel
    // that records nothing being added again -- and what makes a
    // filter appear by itself for a channel that starts recording.

    #[test]
    fn there_is_one_filter_per_recording_channel() {
        let v = TrafficViewer::new();
        let filtered: Vec<&str> = v.filters.iter().map(|f| f.channel).collect();
        assert_eq!(
            filtered,
            CHANNELS.to_vec(),
            "every channel with a ring buffer gets a checkbox, in that \
             order, and no channel without one does",
        );
    }

    #[test]
    fn no_filter_names_a_channel_that_cannot_record() {
        // The direction the WebDAV checkbox failed: it offered to
        // filter traffic that nothing records.
        let v = TrafficViewer::new();
        for filter in &v.filters {
            assert!(
                CHANNELS.contains(&filter.channel),
                "the {} filter has no ring buffer behind it, so it \
                 cannot affect any row",
                filter.channel,
            );
        }
    }

    #[test]
    fn every_channel_has_a_label() {
        for channel in CHANNELS {
            assert_ne!(
                channel_label(channel),
                "Other",
                "{channel} falls through to the unnamed label",
            );
        }
    }

    #[test]
    fn every_channel_has_its_own_colour() {
        // The colour arms were the second hand-kept copy of the same
        // list: webdav had one and playback did not, so playback's
        // rows were drawn in the unknown-channel grey.
        let mut seen: Vec<egui::Color32> = Vec::new();
        for channel in CHANNELS {
            let color = channel_color(channel);
            assert_ne!(
                color,
                egui::Color32::GRAY,
                "{channel} falls through to the unknown-channel colour",
            );
            assert!(
                !seen.contains(&color),
                "{channel} shares a colour with another channel",
            );
            seen.push(color);
        }
    }

    #[test]
    fn turning_a_filter_off_hides_that_channel_only() {
        let mut v = TrafficViewer::new();
        for filter in &mut v.filters {
            if filter.channel == "display" {
                filter.enabled = false;
            }
        }
        assert!(!v.is_visible("display"));
        assert!(v.is_visible("main"), "the other channels are untouched");
    }

    #[test]
    fn a_channel_with_no_filter_is_shown() {
        // There is no checkbox to hide it with, so hiding it would
        // leave the user unable to see traffic they cannot explain
        // the absence of.
        let v = TrafficViewer::new();
        assert!(v.is_visible("webdav"));
    }

    #[test]
    fn toggle_flips_open() {
        let mut v = TrafficViewer::new();
        v.toggle();
        assert!(v.is_open(), "F11 opens it");
        v.toggle();
        assert!(!v.is_open(), "F11 again closes it");
    }

    #[test]
    fn refresh_fills_the_list_when_open_and_due() {
        let traffic = traffic_with_one_entry();
        let mut v = viewer_due_for_refresh();
        v.set_open(true);
        v.refresh(&traffic);
        assert_eq!(v.entries.len(), 1);
    }

    #[test]
    fn refresh_does_nothing_while_closed() {
        // Nothing is on screen to fill, so a closed viewer must not
        // pay for a snapshot of the ring buffers every frame.
        let traffic = traffic_with_one_entry();
        let mut v = viewer_due_for_refresh();
        v.set_open(false);
        v.refresh(&traffic);
        assert!(v.entries.is_empty());
    }

    #[test]
    fn refresh_does_nothing_while_paused() {
        // Pause is a promise to the user that the list holds still
        // while they read it.
        let traffic = traffic_with_one_entry();
        let mut v = viewer_due_for_refresh();
        v.set_open(true);
        v.paused = true;
        v.refresh(&traffic);
        assert!(v.entries.is_empty());
    }

    #[test]
    fn refresh_does_nothing_before_the_interval_elapses() {
        let traffic = traffic_with_one_entry();
        let mut v = TrafficViewer::new();
        v.set_open(true);
        // `new` stamps `last_refresh` with now, so the interval has
        // not elapsed and this frame is one of the many that skip.
        v.refresh(&traffic);
        assert!(v.entries.is_empty());
    }

    #[test]
    fn refresh_restarts_the_interval_when_it_runs() {
        let traffic = traffic_with_one_entry();
        let mut v = viewer_due_for_refresh();
        v.set_open(true);
        let before = v.last_refresh;
        v.refresh(&traffic);
        assert!(
            v.last_refresh > before,
            "a refresh that ran must restart the interval, or every \
             frame after it would refresh too",
        );
    }
}
