use std::path::PathBuf;
use std::time::Duration;

use eframe::egui;
use shakenfist_spice_renderer::WebdavCommand;
use tokio::sync::mpsc;
use tracing::{error, info};

use super::channel_panel::ChannelPanel;

/// State of the "Shared Folders" side panel, and the WebDAV command
/// sender it drives.
///
/// `channel` holds what this panel shares with the USB panel -- the
/// open flag, the session's sender, the channel-ready flag, the
/// elapsed timer and the error pair -- including the rules about when
/// each of those is cleared. See `channel_panel`.
///
/// What is left here is the share itself. `reset_for_session` is the
/// only place that clears it, so a field added here is added in front
/// of the code that has to decide whether a new session keeps it:
///
/// * Cleared for the new session: `shared_dir` and `sharing_active`.
///   The share belonged to the channel that went away.
/// * Carried across: `read_only`, which describes the share that has
///   just been forgotten and is read only while `sharing_active`, so
///   clearing `sharing_active` is what makes it unreachable rather
///   than resetting it; and `pick_dir_rx` with `pick_dir_readonly`,
///   which belong to a directory picker the user may still have open
///   in front of them.
///
/// `channel_disconnected` clears the same share fields, and leaves the
/// error alone so the panel can still say why the channel dropped.
pub(in crate::app) struct WebdavPanel {
    channel: ChannelPanel<WebdavCommand>,
    shared_dir: Option<String>,
    read_only: bool,
    sharing_active: bool,
    pick_dir_rx: Option<std::sync::mpsc::Receiver<Option<PathBuf>>>,
    pick_dir_readonly: bool,
}

impl WebdavPanel {
    pub(in crate::app) fn new(tx: mpsc::Sender<WebdavCommand>) -> Self {
        Self {
            channel: ChannelPanel::new(tx),
            shared_dir: None,
            read_only: false,
            sharing_active: false,
            pick_dir_rx: None,
            pick_dir_readonly: false,
        }
    }

    pub(in crate::app) fn is_open(&self) -> bool {
        self.channel.is_open()
    }

    // There is no `toggle` to go with these: the traffic viewer has
    // one because F11 flips it, and this panel has no hotkey, so one
    // here would be dead code, which `make lint` rejects.
    pub(in crate::app) fn set_open(&mut self, open: bool) {
        self.channel.set_open(open);
    }

    /// A new session: take its command sender and forget the previous
    /// session's share. The struct comment says what survives.
    pub(in crate::app) fn reset_for_session(&mut self, tx: mpsc::Sender<WebdavCommand>) {
        self.channel.reset_for_session(tx);
        self.forget_share();
    }

    /// The WebDAV channel connected.
    pub(in crate::app) fn channel_connected(&mut self) {
        info!("app: WebDAV channel connected");
        self.channel.channel_connected();
    }

    /// WebDAV folder sharing started.
    pub(in crate::app) fn sharing_started(&mut self, path: String, read_only: bool) {
        info!("app: WebDAV sharing started: {} (ro={})", path, read_only);
        self.shared_dir = Some(path);
        self.read_only = read_only;
        self.sharing_active = true;
        self.channel.attached();
    }

    /// WebDAV folder sharing stopped.
    pub(in crate::app) fn sharing_stopped(&mut self) {
        info!("app: WebDAV sharing stopped");
        self.forget_share();
    }

    /// The WebDAV channel reported an error.
    pub(in crate::app) fn channel_error(&mut self, err: String) {
        error!("app: WebDAV error: {}", err);
        self.channel.record_error(err);
    }

    /// The WebDAV channel went away, so there is no share any more.
    /// Unlike `reset_for_session` this leaves the error alone:
    /// whatever it holds is the best explanation the panel can offer
    /// for the channel having dropped.
    pub(in crate::app) fn channel_disconnected(&mut self) {
        self.channel.channel_disconnected();
        self.forget_share();
    }

    /// Forget the share, whatever became of it. `read_only` is left
    /// as it was for the reason the struct comment gives.
    fn forget_share(&mut self) {
        self.shared_dir = None;
        self.sharing_active = false;
        self.channel.detached();
    }

    pub(in crate::app) fn show(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // ── WebDAV Folders panel ─────────────────────────
        //
        // Split into `draw_*` helpers in the same shape as
        // `UsbPanel::show`, which this panel is otherwise
        // near-identical to: the two are read side by side whenever
        // one of them changes, and the asymmetry was accidental
        // rather than meaningful (#835).
        if self.channel.is_open() {
            // The picker's result can itself be the command, so
            // polling comes before the panel is drawn and the draw
            // may override it, exactly as it did when this was one
            // function.
            let mut webdav_action = self.poll_state(ctx);

            egui::Panel::right("webdav_panel")
                .default_size(300.0)
                .show(ui, |ui| {
                    self.draw_header(ui);
                    self.draw_channel_status(ui);
                    if let Some(cmd) = self.draw_active_share(ui) {
                        webdav_action = Some(cmd);
                    }
                    self.draw_error_message(ui);
                    self.draw_share_controls(ui);
                });

            // Execute the WebDAV action outside the closure, which
            // holds the panel for as long as it is drawn.
            if let Some(cmd) = webdav_action {
                self.send(cmd);
            }
        }
    }

    /// Advance everything that happens whether or not the user
    /// touches the panel: the directory picker's result, the error
    /// expiry, and the repaint those need.
    ///
    /// Returns the command the picker asked for, if the user chose a
    /// directory in it.
    fn poll_state(&mut self, ctx: &egui::Context) -> Option<WebdavCommand> {
        // Poll directory picker result
        let mut picked_dir = None;
        if let Some(ref rx) = self.pick_dir_rx {
            if let Ok(result) = rx.try_recv() {
                picked_dir = Some(result);
            }
        }
        if picked_dir.is_some() {
            self.pick_dir_rx = None;
        }

        self.channel.expire_error();

        // Request repaint for elapsed timer and error auto-clear
        if self.channel.wants_repaint() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        // A directory the user picked is a share command; a
        // cancelled picker, or a path that is no longer a directory,
        // is not.
        match picked_dir {
            Some(Some(path)) if path.is_dir() => Some(WebdavCommand::ShareDirectory {
                path,
                read_only: self.pick_dir_readonly,
            }),
            _ => None,
        }
    }

    fn draw_header(&self, ui: &mut egui::Ui) {
        ui.heading("Shared Folders");
        ui.separator();
    }

    fn draw_channel_status(&self, ui: &mut egui::Ui) {
        // Channel status
        if self.channel.is_ready() {
            ui.label("Channel: Ready");
        } else {
            ui.colored_label(egui::Color32::GRAY, "Channel: Not available");
        }
    }

    /// Draw the active share with its elapsed timer, and return the
    /// command its button asked for.
    fn draw_active_share(&self, ui: &mut egui::Ui) -> Option<WebdavCommand> {
        if !self.sharing_active {
            return None;
        }
        let dir = self.shared_dir.as_ref()?;

        ui.separator();
        let (mins, secs) = self.channel.attached_for();
        let ro = if self.read_only { " [RO]" } else { "" };
        ui.label(format!("Sharing: {}{} ({}m {}s)", dir, ro, mins, secs));
        if ui.button("Stop Sharing").clicked() {
            return Some(WebdavCommand::StopSharing);
        }
        None
    }

    fn draw_error_message(&mut self, ui: &mut egui::Ui) {
        // Error display
        if let Some(msg) = self.channel.error_message().map(str::to_owned) {
            ui.separator();
            ui.colored_label(egui::Color32::RED, msg);
            ui.horizontal(|ui| {
                if ui.small_button("Dismiss").clicked() {
                    self.channel.clear_error();
                }
            });
        }
    }

    fn draw_share_controls(&mut self, ui: &mut egui::Ui) {
        // Share controls (when not sharing)
        if self.sharing_active {
            return;
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.pick_dir_readonly, "Read-only");
            let picker_active = self.pick_dir_rx.is_some();
            let enabled = self.channel.is_ready() && !picker_active;
            if ui
                .add_enabled(enabled, egui::Button::new("Share Directory..."))
                .clicked()
            {
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let result = rfd::FileDialog::new()
                        .set_title("Select directory to share")
                        .pick_folder();
                    let _ = tx.send(result);
                });
                self.pick_dir_rx = Some(rx);
            }
        });
    }

    /// Send a command to the channel, replacing any error on screen
    /// with the one that stopped it going out.
    fn send(&mut self, cmd: WebdavCommand) {
        self.channel.clear_error();
        let failed = self.channel.sender().and_then(|tx| tx.try_send(cmd).err());
        if let Some(e) = failed {
            self.channel
                .record_error(format!("Failed to send command: {}", e));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── WebdavPanel state transitions ───────────────────
    //
    // Same contract as the USB panel, and the same reason for
    // pinning it: the struct comment says what `reset_for_session`
    // clears and what it carries across, and that
    // `channel_disconnected` deliberately keeps the error fields.
    // `read_only` is the interesting one -- it is read only while
    // `sharing_active`, so clearing `sharing_active` is what makes
    // it unreachable, and resetting it as well would be a change in
    // meaning rather than tidying.
    //
    // Private fields are read directly: an accessor existing only
    // for a test would be unused in production and `make lint`
    // rejects dead code.

    /// A panel with a live sender, and the receiver that keeps that
    /// sender's channel open for as long as the test needs it.
    fn panel() -> (WebdavPanel, mpsc::Receiver<WebdavCommand>) {
        let (tx, rx) = mpsc::channel(1);
        (WebdavPanel::new(tx), rx)
    }

    #[test]
    fn new_starts_closed_with_nothing_shared() {
        let (p, _rx) = panel();
        assert!(!p.is_open());
        assert!(!p.channel.is_ready());
        assert!(p.shared_dir.is_none());
        assert!(!p.sharing_active);
        assert!(!p.read_only);
        assert_eq!(p.channel.error_message(), None);
    }

    #[test]
    fn sharing_started_records_the_path_and_its_mode() {
        let (mut p, _rx) = panel();
        p.sharing_started("/home/user/share".to_string(), true);
        assert_eq!(p.shared_dir.as_deref(), Some("/home/user/share"));
        assert!(p.sharing_active);
        assert!(p.read_only);
        assert!(p.channel.is_attached());
    }

    #[test]
    fn sharing_stopped_leaves_read_only_alone() {
        // `read_only` describes the share that has just been
        // forgotten. `sharing_active` going false is what puts it
        // out of reach, so resetting it here would say something
        // different about a share nobody can see.
        let (mut p, _rx) = panel();
        p.sharing_started("/home/user/share".to_string(), true);
        p.sharing_stopped();
        assert!(p.shared_dir.is_none());
        assert!(!p.sharing_active);
        assert!(!p.channel.is_attached());
        assert!(p.read_only, "it still describes the share that ended");
    }

    #[test]
    fn channel_disconnected_keeps_the_error_that_explains_it() {
        let (mut p, _rx) = panel();
        p.channel_connected();
        p.sharing_started("/home/user/share".to_string(), false);
        p.channel_error("permission denied".to_string());

        p.channel_disconnected();

        assert_eq!(p.channel.error_message(), Some("permission denied"));
        assert!(p.channel.wants_repaint());
        assert!(!p.channel.is_ready());
        assert!(p.shared_dir.is_none());
        assert!(!p.sharing_active);
        assert!(!p.channel.is_attached());
    }

    #[test]
    fn reset_for_session_clears_every_field_the_comment_lists() {
        // Everything a new session must not see, on both
        // halves of the panel.
        let (mut p, _rx) = panel();
        p.channel_connected();
        p.sharing_started("/home/user/share".to_string(), true);
        p.channel_error("permission denied".to_string());

        let (tx2, _rx2) = mpsc::channel(1);
        p.reset_for_session(tx2);

        assert!(!p.channel.is_ready());
        assert!(p.shared_dir.is_none());
        assert!(!p.sharing_active);
        assert!(!p.channel.is_attached());
        assert_eq!(p.channel.error_message(), None);
        assert!(!p.channel.wants_repaint());
    }

    #[test]
    fn reset_for_session_carries_across_what_is_not_the_sessions_business() {
        let (mut p, _rx) = panel();
        p.set_open(true);
        p.sharing_started("/home/user/share".to_string(), true);
        p.pick_dir_readonly = true;

        let (tx2, _rx2) = mpsc::channel(1);
        p.reset_for_session(tx2);

        assert!(p.is_open(), "whether the panel is on screen is the user's");
        assert!(p.read_only, "see sharing_stopped_leaves_read_only_alone");
        assert!(
            p.pick_dir_readonly,
            "it belongs to a directory picker the user may still have open",
        );
    }
    // ── What the directory picker's result becomes (#835) ──
    //
    // `poll_state` is the half of the old 118-line `show` that is
    // logic rather than drawing, and splitting it out is what makes
    // it reachable from a test at all: it decides whether what came
    // back from the picker thread is a command, and it was never
    // covered.

    /// A panel whose picker has already returned `result`.
    fn panel_with_picked(result: Option<PathBuf>) -> (WebdavPanel, mpsc::Receiver<WebdavCommand>) {
        let (mut p, rx) = panel();
        let (tx, prx) = std::sync::mpsc::channel();
        tx.send(result).expect("the receiver is still held");
        p.pick_dir_rx = Some(prx);
        (p, rx)
    }

    #[test]
    fn a_picked_directory_becomes_a_share_command() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut p, _rx) = panel_with_picked(Some(dir.path().to_path_buf()));
        p.pick_dir_readonly = true;

        let action = p.poll_state(&egui::Context::default());

        match action {
            Some(WebdavCommand::ShareDirectory { path, read_only }) => {
                assert_eq!(path, dir.path());
                assert!(read_only, "the checkbox beside the button decides this");
            }
            Some(WebdavCommand::StopSharing) => {
                panic!("expected a share command, got a stop")
            }
            None => panic!("expected a share command, got nothing"),
        }
        assert!(
            p.pick_dir_rx.is_none(),
            "the picker is finished with, so it must not be polled again",
        );
    }

    #[test]
    fn a_cancelled_picker_shares_nothing() {
        let (mut p, _rx) = panel_with_picked(None);
        assert!(p.poll_state(&egui::Context::default()).is_none());
        assert!(p.pick_dir_rx.is_none(), "cancelling finishes it too");
    }

    #[test]
    fn a_path_that_is_not_a_directory_shares_nothing() {
        // The picker can only return a directory, but the path can
        // stop being one between the pick and this poll.
        let dir = tempfile::tempdir().expect("tempdir");
        let gone = dir.path().join("deleted");
        let (mut p, _rx) = panel_with_picked(Some(gone));
        assert!(p.poll_state(&egui::Context::default()).is_none());
    }

    #[test]
    fn polling_an_idle_panel_asks_for_no_repaint() {
        // Nothing attached and no error, so the panel costs no
        // frames while it sits there.
        let (mut p, _rx) = panel();
        assert!(p.poll_state(&egui::Context::default()).is_none());
        assert!(!p.channel.wants_repaint());
    }
}
