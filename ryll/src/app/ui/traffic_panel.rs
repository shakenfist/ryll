use std::time::{Duration, Instant};

use eframe::egui;

use crate::bugreport::{format_size, TrafficBuffers, TrafficDirection, TrafficViewEntry};

/// Maximum entries shown in the traffic viewer.
const TRAFFIC_VIEWER_MAX_ENTRIES: usize = 200;

/// How often the traffic viewer refreshes from the ring buffers.
const TRAFFIC_VIEWER_REFRESH_MS: u64 = 250;

/// State of the traffic viewer side panel.
pub(in crate::app) struct TrafficViewer {
    open: bool,
    entries: Vec<TrafficViewEntry>,
    last_refresh: Instant,
    paused: bool,
    filter_main: bool,
    filter_display: bool,
    filter_inputs: bool,
    filter_cursor: bool,
    filter_usbredir: bool,
    filter_webdav: bool,
    filter_playback: bool,
}

impl TrafficViewer {
    pub(in crate::app) fn new() -> Self {
        Self {
            open: false,
            entries: Vec::new(),
            last_refresh: Instant::now(),
            paused: false,
            filter_main: true,
            filter_display: true,
            filter_inputs: true,
            filter_cursor: true,
            filter_usbredir: true,
            filter_webdav: true,
            filter_playback: true,
        }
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

                    // Channel filters
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.filter_main, "Main");
                        ui.checkbox(&mut self.filter_display, "Display");
                        ui.checkbox(&mut self.filter_inputs, "Inputs");
                        ui.checkbox(&mut self.filter_cursor, "Cursor");
                        ui.checkbox(&mut self.filter_usbredir, "USB");
                        ui.checkbox(&mut self.filter_webdav, "WebDAV");
                        ui.checkbox(&mut self.filter_playback, "Playback");
                    });
                    ui.separator();

                    // Scrollable message list
                    let stick = !self.paused;
                    let now_elapsed = traffic.elapsed();
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(stick)
                        .show(ui, |ui| {
                            for entry in &self.entries {
                                // Apply channel filter
                                let visible = match entry.channel {
                                    "main" => self.filter_main,
                                    "display" => self.filter_display,
                                    "inputs" => self.filter_inputs,
                                    "cursor" => self.filter_cursor,
                                    "usbredir" => self.filter_usbredir,
                                    "webdav" => self.filter_webdav,
                                    "playback" => self.filter_playback,
                                    _ => true,
                                };
                                if !visible {
                                    continue;
                                }

                                let relative =
                                    entry.timestamp.as_secs_f64() - now_elapsed.as_secs_f64();
                                let dir = match entry.direction {
                                    TrafficDirection::Sent => "\u{2192}",
                                    TrafficDirection::Received => "\u{2190}",
                                };
                                let channel_color = match entry.channel {
                                    "main" => egui::Color32::from_rgb(120, 160, 255),
                                    "display" => egui::Color32::from_rgb(100, 200, 100),
                                    "inputs" => egui::Color32::from_rgb(255, 180, 80),
                                    "cursor" => egui::Color32::from_rgb(200, 130, 255),
                                    "usbredir" => egui::Color32::from_rgb(255, 100, 100),
                                    "webdav" => egui::Color32::from_rgb(100, 200, 200),
                                    _ => egui::Color32::GRAY,
                                };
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
        for (name, on) in [
            ("main", v.filter_main),
            ("display", v.filter_display),
            ("inputs", v.filter_inputs),
            ("cursor", v.filter_cursor),
            ("usbredir", v.filter_usbredir),
            ("webdav", v.filter_webdav),
            ("playback", v.filter_playback),
        ] {
            assert!(on, "the {name} filter starts on, so nothing is hidden");
        }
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
