//! The state a device side panel keeps about its channel.
//!
//! The USB and shared-folders panels are the same panel twice: each
//! has an open flag, a command sender that belongs to one session, a
//! channel-ready flag, the time its device or share was attached, and
//! an error with the time it was recorded so it can expire. Each also
//! had its own copy of the rules about them -- which fields a new
//! session clears, which a channel drop leaves alone, how long an
//! error stays on screen, how to render an elapsed time -- written out
//! twice and held in step by nothing (#833).
//!
//! `ChannelPanel` holds that state and those rules once. The panels
//! keep their own fields for what is actually theirs: the redirected
//! device, the shared directory, the file pickers.
//!
//! The clear-versus-carry split is the part worth having in one place.
//! It was named as these panels' main future-bug risk when they were
//! given their own types, and it is subtle in the same way twice:
//! `reset_for_session` clears the error because a new guest never had
//! the old guest's failure, while `channel_disconnected` keeps it
//! because it is the best account the panel can still give of why the
//! channel went away.

use std::time::{Duration, Instant};

use tokio::sync::mpsc;

/// How long an error stays on screen before it clears itself.
///
/// One number for both panels: it was written out twice, and a
/// difference between the two copies would have been invisible.
pub(in crate::app) const ERROR_DISPLAY: Duration = Duration::from_secs(10);

/// Has an error been on screen long enough to take away?
///
/// Pure, and taking the age rather than reading the clock, so the
/// boundary is testable: `Instant::now() - ERROR_DISPLAY` is already
/// older than the window by the time the comparison runs, so a test
/// written against the clock cannot put a value exactly on it.
fn error_expired(age: Duration) -> bool {
    age > ERROR_DISPLAY
}

/// A panel's channel state: its sender, its readiness, its attachment
/// time and its error.
pub(in crate::app) struct ChannelPanel<C> {
    /// Whether the user wants the panel on screen. Not the session's
    /// business, so no session transition touches it.
    open: bool,
    /// The command sender for the current session, if there is one.
    tx: Option<mpsc::Sender<C>>,
    /// Whether this panel's channel is up.
    channel_ready: bool,
    /// When the device was attached or the share started, for the
    /// elapsed timer.
    connected_at: Option<Instant>,
    /// The error on screen, and when it was recorded so `expire_error`
    /// can take it away again.
    error_message: Option<String>,
    error_time: Option<Instant>,
}

impl<C> ChannelPanel<C> {
    pub(in crate::app) fn new(tx: mpsc::Sender<C>) -> Self {
        Self {
            open: false,
            tx: Some(tx),
            channel_ready: false,
            connected_at: None,
            error_message: None,
            error_time: None,
        }
    }

    pub(in crate::app) fn is_open(&self) -> bool {
        self.open
    }

    pub(in crate::app) fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    pub(in crate::app) fn is_ready(&self) -> bool {
        self.channel_ready
    }

    pub(in crate::app) fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// Whether anything is attached, which is also whether the
    /// elapsed timer is running.
    ///
    /// Test-only: production asks `wants_repaint` or `attached_for`
    /// instead, and an accessor with no production caller is dead
    /// code, which `make lint` rejects. The panels' own tests are in
    /// other modules and so cannot reach the field directly.
    #[cfg(test)]
    pub(in crate::app) fn is_attached(&self) -> bool {
        self.connected_at.is_some()
    }

    /// Whether this panel wants a repaint soon: it has an elapsed
    /// timer to advance or an error to expire.
    pub(in crate::app) fn wants_repaint(&self) -> bool {
        self.connected_at.is_some() || self.error_time.is_some()
    }

    /// How long the current attachment has lasted, as minutes and
    /// seconds. Zero when nothing is attached, which is what both
    /// panels did with their own copy of this.
    pub(in crate::app) fn attached_for(&self) -> (u64, u64) {
        let elapsed = self.connected_at.map_or(0, |t| t.elapsed().as_secs());
        (elapsed / 60, elapsed % 60)
    }

    /// The channel connected.
    pub(in crate::app) fn channel_connected(&mut self) {
        self.channel_ready = true;
    }

    /// Record an error, and start the clock that expires it.
    pub(in crate::app) fn record_error(&mut self, err: String) {
        self.error_message = Some(err);
        self.error_time = Some(Instant::now());
    }

    /// Take the error away: the user dismissed it, or a new command
    /// supersedes it.
    pub(in crate::app) fn clear_error(&mut self) {
        self.error_message = None;
        self.error_time = None;
    }

    /// Take the error away once it has been on screen long enough.
    /// Called from `show`, once per frame.
    pub(in crate::app) fn expire_error(&mut self) {
        if let Some(error_time) = self.error_time {
            if error_expired(error_time.elapsed()) {
                self.clear_error();
            }
        }
    }

    /// Something was attached: a device redirected, a directory
    /// shared. Starts the elapsed timer.
    pub(in crate::app) fn attached(&mut self) {
        self.connected_at = Some(Instant::now());
    }

    /// Whatever was attached is gone, but the channel is still up.
    pub(in crate::app) fn detached(&mut self) {
        self.connected_at = None;
    }

    /// The command sender for this session, if the panel has one.
    pub(in crate::app) fn sender(&self) -> Option<&mpsc::Sender<C>> {
        self.tx.as_ref()
    }

    /// The channel went away, so nothing is attached any more.
    ///
    /// Deliberately leaves the error alone, unlike
    /// `reset_for_session`: whatever it holds is the best explanation
    /// the panel can still offer for the channel having dropped.
    pub(in crate::app) fn channel_disconnected(&mut self) {
        self.channel_ready = false;
        self.connected_at = None;
    }

    /// A new session: take its command sender and forget the previous
    /// session's channel, attachment and error. `open` is carried
    /// across, because whether the user wants the panel on screen is
    /// not the session's business.
    pub(in crate::app) fn reset_for_session(&mut self, tx: mpsc::Sender<C>) {
        self.tx = Some(tx);
        self.channel_ready = false;
        self.connected_at = None;
        self.clear_error();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A panel with a live sender, and the receiver that keeps that
    /// sender's channel open for as long as the test needs it.
    fn panel() -> (ChannelPanel<u8>, mpsc::Receiver<u8>) {
        let (tx, rx) = mpsc::channel(1);
        (ChannelPanel::new(tx), rx)
    }

    #[test]
    fn new_starts_closed_with_nothing_attached() {
        let (p, _rx) = panel();
        assert!(!p.is_open());
        assert!(!p.is_ready());
        assert!(!p.is_attached());
        assert_eq!(p.error_message(), None);
        assert!(p.sender().is_some());
    }

    #[test]
    fn set_open_is_what_the_menu_drives() {
        let (mut p, _rx) = panel();
        p.set_open(true);
        assert!(p.is_open());
        p.set_open(false);
        assert!(!p.is_open());
    }

    #[test]
    fn an_error_is_recorded_and_can_be_dismissed() {
        let (mut p, _rx) = panel();
        p.record_error("endpoint stalled".to_string());
        assert_eq!(p.error_message(), Some("endpoint stalled"));
        p.clear_error();
        assert_eq!(p.error_message(), None);
    }

    #[test]
    fn an_error_expires_once_it_has_been_up_long_enough() {
        let (mut p, _rx) = panel();
        p.record_error("endpoint stalled".to_string());

        p.expire_error();
        assert_eq!(
            p.error_message(),
            Some("endpoint stalled"),
            "a fresh error must survive the frame it was recorded in",
        );

        // Backdate it past the display window rather than sleeping
        // for it.
        p.error_time = Some(Instant::now() - ERROR_DISPLAY - Duration::from_millis(1));
        p.expire_error();
        assert_eq!(p.error_message(), None);
    }

    #[test]
    fn the_error_window_is_ten_seconds_for_both_panels() {
        // The number the panels used to hold one copy of each. It is
        // pinned rather than left implicit because it is the only
        // thing that decides how long a user has to read a failure
        // before it vanishes, and because a drift between the two
        // copies would have been invisible.
        assert_eq!(ERROR_DISPLAY, Duration::from_secs(10));
    }

    #[test]
    fn an_error_expires_strictly_after_the_window() {
        // The boundary itself, which is why `error_expired` is pure:
        // an error that has been up for exactly the window is still
        // shown, and one a tick older is not.
        assert!(!error_expired(Duration::ZERO));
        assert!(!error_expired(ERROR_DISPLAY - Duration::from_nanos(1)));
        assert!(
            !error_expired(ERROR_DISPLAY),
            "the comparison is strictly greater, so the boundary keeps \
             the error",
        );
        assert!(error_expired(ERROR_DISPLAY + Duration::from_nanos(1)));
    }

    #[test]
    fn channel_disconnected_keeps_the_error_that_explains_it() {
        // The documented difference from `reset_for_session`, and the
        // reason this split is worth holding in one place: it is
        // subtle, and it was written out twice.
        let (mut p, _rx) = panel();
        p.channel_connected();
        p.attached();
        p.record_error("endpoint stalled".to_string());

        p.channel_disconnected();

        assert_eq!(p.error_message(), Some("endpoint stalled"));
        assert!(!p.is_ready());
        assert!(!p.is_attached());
    }

    #[test]
    fn reset_for_session_clears_the_error_channel_disconnected_kept() {
        let (mut p, _rx) = panel();
        p.channel_connected();
        p.attached();
        p.record_error("endpoint stalled".to_string());
        p.channel_disconnected();
        assert_eq!(p.error_message(), Some("endpoint stalled"));

        let (tx2, _rx2) = mpsc::channel(1);
        p.reset_for_session(tx2);

        assert_eq!(p.error_message(), None);
        assert!(!p.is_ready());
        assert!(!p.is_attached());
    }

    #[test]
    fn reset_for_session_carries_the_panel_being_on_screen() {
        let (mut p, _rx) = panel();
        p.set_open(true);
        let (tx2, _rx2) = mpsc::channel(1);
        p.reset_for_session(tx2);
        assert!(
            p.is_open(),
            "whether the user wants this panel up is not the \
             session's business",
        );
    }

    #[test]
    fn reset_for_session_installs_the_new_sender() {
        let (mut p, rx) = panel();
        drop(rx);
        let (tx2, mut rx2) = mpsc::channel(1);
        p.reset_for_session(tx2);
        p.sender()
            .expect("a sender after reset")
            .try_send(7)
            .expect("the new session's receiver is the one listening");
        assert_eq!(rx2.try_recv().ok(), Some(7));
    }

    #[test]
    fn nothing_attached_means_a_zero_timer() {
        let (mut p, _rx) = panel();
        assert_eq!(p.attached_for(), (0, 0));
        p.attached();
        assert_eq!(p.attached_for(), (0, 0), "just attached");
        p.detached();
        assert!(!p.is_attached());
    }

    #[test]
    fn an_attachment_is_reported_as_minutes_and_seconds() {
        let (mut p, _rx) = panel();
        p.attached();
        p.connected_at = Some(Instant::now() - Duration::from_secs(125));
        assert_eq!(p.attached_for(), (2, 5));
    }

    #[test]
    fn a_repaint_is_wanted_while_a_timer_runs_or_an_error_shows() {
        let (mut p, _rx) = panel();
        assert!(!p.wants_repaint(), "an idle panel costs no frames");

        p.attached();
        assert!(p.wants_repaint(), "the elapsed timer has to advance");
        p.detached();
        assert!(!p.wants_repaint());

        p.record_error("endpoint stalled".to_string());
        assert!(p.wants_repaint(), "the error has to expire by itself");
        p.clear_error();
        assert!(!p.wants_repaint());
    }
}
