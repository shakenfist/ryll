mod agent_queue;
pub mod cursor;
pub mod display;
pub mod inputs;
mod jpeg_alpha;
pub mod main_channel;
pub mod playback;
#[cfg(test)]
mod properties;
pub(crate) mod stream_compose;
#[cfg(any(test, feature = "harness"))]
pub mod test_support;
#[cfg(feature = "usbredir")]
pub mod usbredir;
pub mod volume;
mod watchdog;
#[cfg(feature = "webdav")]
pub mod webdav;

pub use cursor::CursorChannel;
pub use display::DisplayChannel;
#[allow(unused_imports)] // PasteKey is part of translate_paste's public return type
pub use inputs::{translate_paste, InputsChannel, PasteError, PasteKey};
pub use main_channel::{align_monitor_dimension, DisplaySize, MainChannel};
pub use playback::PlaybackChannel;
#[cfg(feature = "usbredir")]
pub use usbredir::UsbredirChannel;
pub use volume::VolumeControl;
#[cfg(feature = "webdav")]
pub use webdav::WebdavChannel;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Notify};
use tracing::{info, warn};

use crate::notification::NotificationEntry;
use shakenfist_spice_protocol::ChannelType;

/// A caller-chosen correlation token carried in every control-socket
/// request and echoed in the matching response.  Lives here (rather
/// than in `control::protocol`) so that channel events can carry one
/// on every platform — the control module itself is Unix-only.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Int(i64),
    Str(String),
}

/// Largest message body, in bytes, any channel will buffer before
/// disconnecting (shakenfist/ryll#181). The biggest legitimate message is a
/// display draw carrying an uncompressed pixmap, so this is the largest
/// pixmap the display channel will decode (`MAX_IMAGE_PIXELS` of RGBA, the
/// shared decode limit) plus 1 MiB for the draw's other
/// fields; a cap any tighter would drop sessions that send uncompressed
/// images the renderer would otherwise accept. The other channels carry
/// far smaller messages, so this one shared cap is loose for them.
pub(crate) const MAX_MESSAGE_BODY: usize =
    shakenfist_spice_compression::limits::MAX_IMAGE_PIXELS * 4 + 1024 * 1024;

/// Where every channel hands a `ChannelEvent` to the renderer.
///
/// An event only reaches the screen if the renderer is woken after it is
/// queued. The queue and the wake-up used to be two separate fields, paired
/// by hand at every send site, so a newly added event that forgot the
/// wake-up would leave the UI stale with nothing to diagnose. Binding them
/// into one type makes the wake-up part of sending rather than something a
/// call site has to remember.
#[derive(Clone)]
pub struct EventSink {
    tx: mpsc::Sender<ChannelEvent>,
    repaint: Arc<Notify>,
    send_timeout: Option<Duration>,
    /// Shared by every clone of this sink, so the main channel can report
    /// drops regardless of which clone's `emit` timed out.
    drops: Arc<EventDropCounter>,
}

/// Events discarded because a send timed out; see `EventSink::drop_stats`.
///
/// The last drop is stored as an `Instant` rather than a session-relative
/// time: `EventSink` has no access to the traffic recorder's clock, so the
/// owner converts it (`now - last_drop.elapsed()`) when it builds a snapshot.
#[derive(Debug, Default)]
struct EventDropCounter {
    inner: Mutex<EventDropState>,
}

#[derive(Debug, Default)]
struct EventDropState {
    total: u64,
    by_kind: BTreeMap<&'static str, u64>,
    last_drop: Option<Instant>,
}

/// A point-in-time copy of an `EventSink`'s drop accounting.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EventDropStats {
    /// Total events dropped on send timeout.
    pub total: u64,
    /// Drops per `ChannelEvent::kind()`.
    pub by_kind: BTreeMap<&'static str, u64>,
    /// How long ago the most recent drop happened, if any.
    pub since_last_drop: Option<Duration>,
}

impl EventSink {
    pub fn new(tx: mpsc::Sender<ChannelEvent>, repaint: Arc<Notify>) -> Self {
        EventSink {
            tx,
            repaint,
            send_timeout: None,
            drops: Arc::new(EventDropCounter::default()),
        }
    }

    /// Snapshot of the events this sink (and its clones) dropped on send
    /// timeout. Always empty unless `with_send_timeout` was used.
    pub fn drop_stats(&self) -> EventDropStats {
        let state = self.drops.inner.lock().expect("lock poisoned");
        EventDropStats {
            total: state.total,
            by_kind: state.by_kind.clone(),
            since_last_drop: state.last_drop.map(|t| t.elapsed()),
        }
    }

    /// Abandon a send that blocks for longer than `limit`, warning instead of
    /// hanging. Off by default; see `MAIN_EVENT_SEND_TIMEOUT` in `session.rs`
    /// for why the main channel opts in.
    pub fn with_send_timeout(mut self, limit: Duration) -> Self {
        self.send_timeout = Some(limit);
        self
    }

    /// Queue `event` and wake the renderer. A closed receiver means the
    /// renderer is already shutting down, which is not worth reporting.
    pub async fn emit(&self, event: ChannelEvent) {
        match self.send_timeout {
            None => {
                self.tx.send(event).await.ok();
            }
            Some(limit) => {
                // Computed before `event` is moved into `send`.
                let kind = event.kind();
                if tokio::time::timeout(limit, self.tx.send(event))
                    .await
                    .is_err()
                {
                    {
                        let mut state = self.drops.inner.lock().expect("lock poisoned");
                        state.total = state.total.saturating_add(1);
                        *state.by_kind.entry(kind).or_insert(0) += 1;
                        state.last_drop = Some(Instant::now());
                    }
                    warn!(
                        "channels: {} event dropped: send timed out after {:?}; \
                         renderer event consumer is wedged or starved",
                        kind, limit
                    );
                }
            }
        }
        self.repaint.notify_one();
    }

    /// Queue an event that ends the session, waiting as long as it takes.
    ///
    /// `emit` abandons a send after `send_timeout`, which suits an event the
    /// next one supersedes but not the one saying the session is over. The
    /// GUI learns that the main channel has exited cleanly only from
    /// `Disconnected(Main)`: it drains the queue with `try_recv`, ignores the
    /// queue closing, and is told nothing when `run_connection` returns. Lose
    /// that event and the window sits on a dead session with reconnect never
    /// started.
    ///
    /// So here the deadline only decides when to warn, once, that the
    /// consumer is wedged. A K1-style stall still shows up in the log, which
    /// is why main has a timeout at all, without costing the session. A closed
    /// receiver ends the wait at once and, as in `emit`, is not an error. The
    /// wait has no bound of its own; see the call sites in `main_channel.rs`
    /// for what bounds it, and use this only where the channel is about to
    /// stop anyway, so that blocking starves nothing.
    pub async fn emit_terminal(&self, event: ChannelEvent) {
        let kind = event.kind();
        // `reserve` rather than `send`, so that a wait cut short by the
        // warning deadline does not take the event down with it.
        let permit = match self.send_timeout {
            None => self.tx.reserve().await,
            Some(limit) => {
                let started = Instant::now();
                match tokio::time::timeout(limit, self.tx.reserve()).await {
                    Ok(permit) => permit,
                    Err(_) => {
                        warn!(
                            "channels: {} event blocked for {:?}; renderer event consumer is \
                             wedged or starved; still waiting, as this event ends the session",
                            kind, limit
                        );
                        let permit = self.tx.reserve().await;
                        if permit.is_ok() {
                            info!(
                                "channels: {} event queued after waiting {:?}",
                                kind,
                                started.elapsed()
                            );
                        }
                        permit
                    }
                }
            }
        };
        if let Ok(permit) = permit {
            permit.send(event);
        }
        self.repaint.notify_one();
    }

    /// Wake the renderer without queueing anything, for state published
    /// outside the event queue (see `crate::session_state`). Never blocks,
    /// so it cannot stall the publisher the way a full queue can.
    pub fn wake(&self) {
        self.repaint.notify_one();
    }
}

/// Why a paste-as-keystrokes request typed nothing, or stopped short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PasteFailureKind {
    /// The session was started without paste-as-keystrokes.
    NotEnabled,
    /// Another paste was still being typed, so this one was refused
    /// before typing anything. Nothing is wrong with the text; it can
    /// be sent again once the first paste completes.
    InProgress,
    /// The text has characters with no US-QWERTY scancode.
    Unrepresentable,
    /// The paste was cancelled part-way, because its requester went
    /// away.
    Cancelled,
}

/// Why a channel's connection ended, when it ended without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DisconnectReason {
    /// A read returned no bytes: the server closed the socket.
    ServerClosed,
    /// The server sent the main channel's `DISCONNECTING`. The main
    /// channel reports it twice: when the message arrives, by a send
    /// that gives up on a stalled frontend, and again in place of
    /// whatever then ends its connection (a close, a reset, the
    /// keepalive), by one that does not. A frontend that acts on it
    /// should do so once.
    ServerAnnounced,
    /// The main channel received nothing for its keepalive timeout, so
    /// ryll gave up on the session.
    KeepaliveTimeout,
}

impl DisconnectReason {
    /// A stable name for logs and bug reports.
    pub fn name(&self) -> &'static str {
        match self {
            DisconnectReason::ServerClosed => "ServerClosed",
            DisconnectReason::ServerAnnounced => "ServerAnnounced",
            DisconnectReason::KeepaliveTimeout => "KeepaliveTimeout",
        }
    }
}

/// Events sent from channels to the main application
#[derive(Debug, Clone)]
pub enum ChannelEvent {
    /// Session initialized with session ID
    SessionInitialized(u32),

    /// Channel list received
    ChannelsAvailable(Vec<(ChannelType, u8)>),

    /// Surface created
    SurfaceCreated {
        display_channel_id: u8,
        surface_id: u32,
        width: u32,
        height: u32,
    },

    /// Surface destroyed
    SurfaceDestroyed {
        display_channel_id: u8,
        surface_id: u32,
    },

    /// Image data ready to display.
    ///
    /// `pixels` is tightly packed: row `y` starts at `y * width * 4`,
    /// with no padding between rows and no stride of its own. A
    /// producer that narrows `width` without repacking the buffer
    /// shears the image, because every consumer derives the source
    /// stride from `width` (see [`crate::display::DisplaySurface::blit`]).
    ImageReady {
        display_channel_id: u8,
        surface_id: u32,
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        pixels: Vec<u8>, // RGBA
        #[allow(dead_code)]
        image_id: u64,
        /// Session-relative seconds at the moment the emitting channel called
        /// `event_tx.send`. Used by the app to compute mpsc-queue lag for
        /// renderer-side latency diagnostics. See
        /// `docs/diagnostics.md` ("Diagnosing video not keeping up").
        produced_at_secs: f64,
    },

    /// Image-bearing paint with chroma-keying (DRAW_TRANSPARENT).
    ///
    /// Pixels whose lower-24-bit RGB equals `chroma_rgba[0..3]`
    /// leave the destination untouched.
    ///
    /// `pixels` is tightly packed as in [`ChannelEvent::ImageReady`].
    ImageReadyChroma {
        display_channel_id: u8,
        surface_id: u32,
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        pixels: Vec<u8>, // RGBA
        chroma_rgba: [u8; 4],
        #[allow(dead_code)]
        image_id: u64,
        /// See `ImageReady::produced_at_secs`.
        produced_at_secs: f64,
    },

    /// Image-bearing paint with constant-alpha blending
    /// (DRAW_ALPHA_BLEND).  Straight (non-premultiplied) alpha;
    /// per-pixel source alpha multiplies through the constant.
    ///
    /// `pixels` is tightly packed as in [`ChannelEvent::ImageReady`].
    ImageReadyAlpha {
        display_channel_id: u8,
        surface_id: u32,
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        pixels: Vec<u8>, // RGBA
        alpha: u8,
        #[allow(dead_code)]
        image_id: u64,
        /// See `ImageReady::produced_at_secs`.
        produced_at_secs: f64,
    },

    /// Solid-colour fill of a destination rect.
    ///
    /// Used by DRAW_FILL (with a solid brush), DRAW_BLACKNESS,
    /// and DRAW_WHITENESS. `rect` is `(left, top, right, bottom)`
    /// in surface coordinates; `clip` is the SpiceClip rect list
    /// from the draw message (empty = no extra clipping).
    FillRect {
        display_channel_id: u8,
        surface_id: u32,
        rect: (u32, u32, u32, u32),
        colour: [u8; 4],
        clip: Vec<(u32, u32, u32, u32)>,
        /// See `ImageReady::produced_at_secs`.
        produced_at_secs: f64,
    },

    /// Intra-surface pixel copy (DRAW_COPY_BITS).
    CopyBits {
        display_channel_id: u8,
        surface_id: u32,
        src_x: u32,
        src_y: u32,
        dest_rect: (u32, u32, u32, u32),
        clip: Vec<(u32, u32, u32, u32)>,
        /// See `ImageReady::produced_at_secs`.
        produced_at_secs: f64,
    },

    /// In-place RGB inversion of a rect (DRAW_INVERS).
    Invert {
        display_channel_id: u8,
        surface_id: u32,
        rect: (u32, u32, u32, u32),
        clip: Vec<(u32, u32, u32, u32)>,
        /// See `ImageReady::produced_at_secs`.
        produced_at_secs: f64,
    },

    /// Display mark (frame boundary)
    DisplayMark {
        /// See `ImageReady::produced_at_secs`.
        produced_at_secs: f64,
    },

    /// Cursor position updated
    CursorPosition {
        x: u16,
        y: u16,
        visible: bool,
    },

    /// Cursor image shape updated
    CursorShape(CursorImage),

    MonitorsConfig {
        width: u32,
        height: u32,
    },

    /// The interval between the last two server PINGs on the main
    /// channel, in milliseconds. SPICE gives a client no probe of its
    /// own, so this is the server's ping cadence plus any stall, not a
    /// round trip: about 30 000 against a server that pings every 30 s.
    PingInterval {
        interval_ms: f32,
    },

    /// A round trip on the inputs channel, in milliseconds: from sending
    /// the pointer message that completes a bunch of
    /// `MOTION_ACK_BUNCH`, to the server's `MOUSE_MOTION_ACK` for it.
    /// Only sampled while the pointer moves.
    InputRoundTrip {
        rtt_ms: f32,
    },

    /// Paste-as-keystrokes sequence completed.
    ///
    /// `request_id` is `Some` when the paste was initiated via the
    /// control socket (so subscribers can correlate the completion
    /// back to the originating `paste` request).  It is `None` for
    /// pastes initiated by the `--paste-text` CLI flag.
    PasteCompleted {
        chars: usize,
        elapsed_ms: u64,
        request_id: Option<RequestId>,
    },

    /// Paste-as-keystrokes did not type its text, or not all of it.
    ///
    /// `request_id` mirrors the semantics of `PasteCompleted`. `kind`
    /// says which way it failed, so a frontend can treat a refusal
    /// that needs no action (one paste already typing) differently
    /// from one that does; `reason` is the text to show.
    PasteFailed {
        reason: String,
        kind: PasteFailureKind,
        request_id: Option<RequestId>,
    },

    /// Connection error
    Error {
        channel: ChannelType,
        message: String,
    },

    /// A channel-side notification destined for the host's
    /// notification store. Replaces the old direct
    /// `notifications.lock().push(entry)` calls inside channels
    /// — the host drains the event channel and pushes each
    /// `NotificationEntry` into its store.
    Notification(NotificationEntry),

    /// A USB redirection channel connected successfully
    UsbChannelReady,

    /// A USB device was successfully connected.
    ///
    /// `source` is the device's identity, carried so a frontend can
    /// tell which of the devices it is listing was attached without
    /// comparing display strings — `description` is formatted for a
    /// human and the two sides formatted it differently
    /// (shakenfist/ryll#775, #837).
    UsbDeviceConnected {
        source: DeviceSource,
        description: String,
    },

    /// A USB device was disconnected
    UsbDeviceDisconnected,

    /// A USB device connection attempt failed
    UsbConnectFailed(String),

    /// A WebDAV channel connected successfully
    WebdavChannelReady,

    /// WebDAV folder sharing started
    WebdavSharingStarted {
        path: String,
        read_only: bool,
    },

    /// WebDAV folder sharing stopped
    WebdavSharingStopped,

    /// A WebDAV error occurred
    WebdavError(String),

    /// A channel's connection ended without an error, and why. An I/O
    /// or protocol failure is [`ChannelEvent::Error`] instead.
    Disconnected(ChannelType, DisconnectReason),

    /// A new visual digest was decoded from the primary surface.
    ///
    /// Emitted by the polling task in `crate::digest` when the
    /// `digest-decode` Cargo feature is on.  The control server's
    /// `translate_event` turns this into a `digest_updated` wire
    /// event for any client that subscribed.  Deduplication is by
    /// `frame_counter` on the producer side; consumers always see
    /// each event exactly once per counter change.
    #[cfg(feature = "digest-decode")]
    DigestUpdated {
        frame_counter: u32,
        framebuffer_hash: u32,
        /// Decoded raw events from the digest payload.  Stored as
        /// `serde_json::Value` so the renderer crate does not have
        /// to re-export the digest crate's `Event` type publicly.
        events: serde_json::Value,
    },
}

/// Events sent from the application to the inputs channel
///
/// The key variants carry a **wire-format** scancode, not a logical
/// one: the inputs channel writes the value straight into the SPICE
/// message without touching it. Build them with
/// [`make_scancode`](crate::make_scancode) rather than by hand — the
/// release bit and the byte order of `0xE0`-prefixed codes are both
/// easy to get wrong, and both failures are invisible until a guest
/// is watching.
#[derive(Debug, Clone)]
pub enum InputEvent {
    /// Key pressed. Wire-format scancode; see the type docs.
    KeyDown(u32),

    /// Key released. Wire-format scancode, release bit set; see the
    /// type docs.
    KeyUp(u32),

    /// The client's lock-key state, as SPICE `keyboard_modifiers` bits
    /// (`SCROLL_LOCK`, `NUM_LOCK`, `CAPS_LOCK`). The inputs channel
    /// sends it as `KEY_MODIFIERS`; the server toggles each lock that
    /// differs from its own record. Bits beyond those three are passed
    /// through unchanged, since the protocol owns their meaning.
    KeyModifiers(u16),

    /// Mouse moved (absolute position, client mode)
    MouseMove { x: u32, y: u32 },

    /// Mouse moved (relative delta, server mode)
    MouseMotion { dx: i32, dy: i32 },

    /// Mouse button pressed
    MouseDown { button: u32, x: u32, y: u32 },

    /// Mouse button released
    MouseUp { button: u32, x: u32, y: u32 },

    /// Paste a string as synthetic keystrokes (US-QWERTY).
    ///
    /// `request_id` and `cancel` are `Some` when the paste was
    /// initiated via the control socket.  The `cancel` token is
    /// polled between characters so a client disconnect can abort
    /// the in-progress paste without leaving synthetic key events
    /// running.  Both are `None` for the `--paste-text` CLI path.
    PasteText {
        text: String,
        char_delay_ms: u32,
        /// Correlation token echoed in the resulting
        /// `PasteCompleted` / `PasteFailed` channel event.
        request_id: Option<RequestId>,
        /// Optional cancellation token.  When `Some`, the paste
        /// state machine checks `cancel.is_cancelled()` before
        /// advancing each sub-step and aborts with a
        /// `PasteFailed` event if it fires.
        cancel: Option<tokio_util::sync::CancellationToken>,
    },
}

/// Commands sent from the app to the webdav channel.
pub enum WebdavCommand {
    /// Start sharing a local directory.
    ShareDirectory { path: PathBuf, read_only: bool },
    /// Stop sharing the current directory.
    StopSharing,
}

/// Where a USB device comes from, and the identity a frontend
/// recognises it by.
///
/// Both variants hold exactly what the corresponding `UsbCommand`
/// connects by, so a device a frontend enumerated
/// (`usb::UsbDeviceInfo::source`) and a device the usbredir channel
/// attached (`ChannelEvent::UsbDeviceConnected::source`) compare equal
/// precisely when they are the same device. Recognising a device by
/// its display label instead was shakenfist/ryll#775 and #837: the
/// label and the description are formatted by different code for
/// different readers, and they did not agree.
///
/// It lives here beside `UsbCommand`, rather than in `crate::usb`
/// with the rest of the USB types, because `crate::usb` is gated by
/// the `usbredir` feature and the event that carries this is not. It
/// is pure data and needs nothing that feature pulls in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceSource {
    /// A physical USB device on the host (Linux only).
    #[cfg(target_os = "linux")]
    Physical { bus: u8, address: u8 },
    /// A virtual mass storage device backed by a RAW disk image.
    VirtualDisk { path: PathBuf, read_only: bool },
}

/// Commands sent from the app to the usbredir channel.
pub enum UsbCommand {
    /// Connect a physical USB device by bus/address (Linux only).
    #[cfg(target_os = "linux")]
    ConnectPhysical { bus: u8, address: u8 },
    /// Connect a virtual mass storage disk image.
    ConnectVirtualDisk { path: PathBuf, read_only: bool },
    /// Disconnect the currently connected device.
    DisconnectDevice,
}

/// Decoded cursor image in RGBA format
#[derive(Debug, Clone)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    pub hot_spot_x: u16,
    pub hot_spot_y: u16,
    pub pixels: Vec<u8>, // RGBA
}

impl ChannelEvent {
    /// The variant name, for diagnostics that must not carry the payload.
    /// Exhaustive on purpose: a new variant must be named here.
    pub fn kind(&self) -> &'static str {
        match self {
            ChannelEvent::SessionInitialized { .. } => "SessionInitialized",
            ChannelEvent::ChannelsAvailable { .. } => "ChannelsAvailable",
            ChannelEvent::SurfaceCreated { .. } => "SurfaceCreated",
            ChannelEvent::SurfaceDestroyed { .. } => "SurfaceDestroyed",
            ChannelEvent::ImageReady { .. } => "ImageReady",
            ChannelEvent::ImageReadyChroma { .. } => "ImageReadyChroma",
            ChannelEvent::ImageReadyAlpha { .. } => "ImageReadyAlpha",
            ChannelEvent::FillRect { .. } => "FillRect",
            ChannelEvent::CopyBits { .. } => "CopyBits",
            ChannelEvent::Invert { .. } => "Invert",
            ChannelEvent::DisplayMark { .. } => "DisplayMark",
            ChannelEvent::CursorPosition { .. } => "CursorPosition",
            ChannelEvent::CursorShape { .. } => "CursorShape",
            ChannelEvent::MonitorsConfig { .. } => "MonitorsConfig",
            ChannelEvent::PingInterval { .. } => "PingInterval",
            ChannelEvent::InputRoundTrip { .. } => "InputRoundTrip",
            ChannelEvent::PasteCompleted { .. } => "PasteCompleted",
            ChannelEvent::PasteFailed { .. } => "PasteFailed",
            ChannelEvent::Error { .. } => "Error",
            ChannelEvent::Notification { .. } => "Notification",
            ChannelEvent::UsbChannelReady => "UsbChannelReady",
            ChannelEvent::UsbDeviceConnected { .. } => "UsbDeviceConnected",
            ChannelEvent::UsbDeviceDisconnected => "UsbDeviceDisconnected",
            ChannelEvent::UsbConnectFailed { .. } => "UsbConnectFailed",
            ChannelEvent::WebdavChannelReady => "WebdavChannelReady",
            ChannelEvent::WebdavSharingStarted { .. } => "WebdavSharingStarted",
            ChannelEvent::WebdavSharingStopped => "WebdavSharingStopped",
            ChannelEvent::WebdavError { .. } => "WebdavError",
            ChannelEvent::Disconnected { .. } => "Disconnected",
            #[cfg(feature = "digest-decode")]
            ChannelEvent::DigestUpdated { .. } => "DigestUpdated",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sink, its receiver, and the wake-up the renderer waits on.
    ///
    /// The receiver is returned rather than dropped so a test can decide
    /// whether the consumer exists, is wedged, or has gone away — the three
    /// states `emit` has to handle.
    fn sink_pair(capacity: usize) -> (EventSink, mpsc::Receiver<ChannelEvent>, Arc<Notify>) {
        let (tx, rx) = mpsc::channel(capacity);
        let repaint = Arc::new(Notify::new());
        (EventSink::new(tx, Arc::clone(&repaint)), rx, repaint)
    }

    #[tokio::test]
    async fn emit_queues_the_event_and_wakes_the_renderer() {
        let (sink, mut rx, repaint) = sink_pair(4);

        sink.emit(ChannelEvent::SessionInitialized(7)).await;

        match rx.try_recv() {
            Ok(ChannelEvent::SessionInitialized(id)) => assert_eq!(id, 7),
            other => panic!("expected SessionInitialized(7), got {:?}", other),
        }
        // notify_one leaves a permit behind when nobody is waiting, so this
        // resolves at once if -- and only if -- emit signalled.
        tokio::time::timeout(Duration::from_millis(100), repaint.notified())
            .await
            .expect("emit must wake the renderer");
    }

    #[tokio::test]
    async fn a_wedged_consumer_does_not_hang_the_sender() {
        let (sink, _rx, repaint) = sink_pair(1);
        let sink = sink.with_send_timeout(Duration::from_millis(50));

        // Fill the only slot. `_rx` is held, so the channel is not closed --
        // it is simply never polled, which is what a wedged renderer looks
        // like from here.
        sink.emit(ChannelEvent::SessionInitialized(1)).await;
        // Consume the permit that emit left, so the assertion at the end
        // is about the *second* emit rather than this one.  Bounded, so a
        // regression that stops signalling fails here instead of hanging.
        tokio::time::timeout(Duration::from_millis(100), repaint.notified())
            .await
            .expect("the first emit must wake the renderer");

        // The second send can never complete. It has to give up on its own
        // 50 ms deadline; the outer bound is a backstop so a regression
        // fails the test rather than hanging the suite.
        tokio::time::timeout(
            Duration::from_secs(5),
            sink.emit(ChannelEvent::SessionInitialized(2)),
        )
        .await
        .expect("emit must abandon a blocked send rather than hang");

        tokio::time::timeout(Duration::from_millis(100), repaint.notified())
            .await
            .expect("a timed-out emit must still wake the renderer");
    }

    #[tokio::test]
    async fn a_send_within_the_deadline_still_delivers() {
        // The timeout arm must not cost delivery on the normal path: the
        // distinction that matters is elapsed-deadline versus closed
        // receiver, and only the former is worth warning about.
        let (sink, mut rx, _repaint) = sink_pair(4);
        let sink = sink.with_send_timeout(Duration::from_millis(50));

        sink.emit(ChannelEvent::SessionInitialized(9)).await;

        match rx.try_recv() {
            Ok(ChannelEvent::SessionInitialized(id)) => assert_eq!(id, 9),
            other => panic!("expected SessionInitialized(9), got {:?}", other),
        }
    }

    #[tokio::test]
    async fn a_dropped_receiver_is_not_an_error() {
        let (sink, rx, repaint) = sink_pair(1);
        drop(rx);

        // A closed receiver means the renderer is already shutting down.
        // This must not panic, and must still signal: a bridge task may be
        // waiting on the notify to observe the shutdown.
        sink.emit(ChannelEvent::SessionInitialized(1)).await;

        tokio::time::timeout(Duration::from_millis(100), repaint.notified())
            .await
            .expect("emit must wake the renderer even after the receiver is gone");
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_sends_are_counted_by_kind() {
        let (sink, _rx, _repaint) = sink_pair(1);
        let sink = sink.with_send_timeout(Duration::from_millis(50));

        sink.emit(ChannelEvent::SessionInitialized(1)).await;
        assert_eq!(sink.drop_stats().total, 0);

        // The slot is full and never drained, so this one times out.
        sink.emit(ChannelEvent::PingInterval { interval_ms: 2.0 })
            .await;

        let stats = sink.drop_stats();
        assert_eq!(stats.total, 1);
        assert_eq!(stats.by_kind.get("PingInterval"), Some(&1));
        assert_eq!(stats.by_kind.len(), 1);
        assert!(stats.since_last_drop.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn drops_are_shared_across_sink_clones() {
        let (sink, _rx, _repaint) = sink_pair(1);
        let sink = sink.with_send_timeout(Duration::from_millis(50));
        let clone = sink.clone();

        sink.emit(ChannelEvent::SessionInitialized(1)).await;
        clone
            .emit(ChannelEvent::PingInterval { interval_ms: 2.0 })
            .await;

        // `since_last_drop` is a live elapsed time, so compare the counts.
        let (a, b) = (sink.drop_stats(), clone.drop_stats());
        assert_eq!(a.total, 1);
        assert_eq!(a.total, b.total);
        assert_eq!(a.by_kind, b.by_kind);
    }

    #[tokio::test(start_paused = true)]
    async fn a_terminal_event_outwaits_the_deadline_and_is_delivered() {
        let (sink, mut rx, repaint) = sink_pair(1);
        let sink = sink.with_send_timeout(Duration::from_millis(50));

        sink.emit(ChannelEvent::SessionInitialized(1)).await;
        // Consume that emit's wake-up, so the check at the end is about
        // emit_terminal's.
        tokio::time::timeout(Duration::from_millis(100), repaint.notified())
            .await
            .expect("emit must wake the renderer");
        let terminal = tokio::spawn({
            let sink = sink.clone();
            async move {
                sink.emit_terminal(ChannelEvent::Disconnected(
                    ChannelType::Main,
                    DisconnectReason::ServerClosed,
                ))
                .await
            }
        });

        // Far past the 50 ms that would have dropped an ordinary event.
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(
            !terminal.is_finished(),
            "emit_terminal must keep waiting while the queue is full"
        );
        assert_eq!(sink.drop_stats(), EventDropStats::default());

        // The UI recovers and drains the event that was blocking the slot.
        assert!(matches!(
            rx.recv().await,
            Some(ChannelEvent::SessionInitialized(1))
        ));
        tokio::time::timeout(Duration::from_secs(5), terminal)
            .await
            .expect("emit_terminal must finish once there is room")
            .expect("emit_terminal task panicked");
        assert!(matches!(
            rx.try_recv(),
            Ok(ChannelEvent::Disconnected(ChannelType::Main, _))
        ));
        tokio::time::timeout(Duration::from_millis(100), repaint.notified())
            .await
            .expect("emit_terminal must wake the renderer");
    }

    #[tokio::test]
    async fn a_terminal_event_without_a_deadline_is_delivered() {
        let (sink, mut rx, _repaint) = sink_pair(1);

        sink.emit_terminal(ChannelEvent::Disconnected(
            ChannelType::Main,
            DisconnectReason::ServerClosed,
        ))
        .await;

        assert!(matches!(
            rx.try_recv(),
            Ok(ChannelEvent::Disconnected(ChannelType::Main, _))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_terminal_event_gives_up_at_once_when_the_receiver_is_gone() {
        let (sink, rx, repaint) = sink_pair(1);
        let sink = sink.with_send_timeout(Duration::from_millis(50));
        sink.emit(ChannelEvent::SessionInitialized(1)).await;
        drop(rx);

        // A full queue whose receiver has gone must not be waited on: that
        // is the GUI having replaced its queue on reconnect, or exited.
        let started = tokio::time::Instant::now();
        sink.emit_terminal(ChannelEvent::Disconnected(
            ChannelType::Main,
            DisconnectReason::ServerClosed,
        ))
        .await;
        assert_eq!(started.elapsed(), Duration::ZERO);

        tokio::time::timeout(Duration::from_millis(100), repaint.notified())
            .await
            .expect("emit_terminal must wake the renderer even after the receiver is gone");
    }

    #[tokio::test]
    async fn a_sink_without_a_timeout_never_records_drops() {
        let (sink, _rx, _repaint) = sink_pair(4);

        sink.emit(ChannelEvent::SessionInitialized(1)).await;
        sink.emit(ChannelEvent::PingInterval { interval_ms: 2.0 })
            .await;

        assert_eq!(sink.drop_stats(), EventDropStats::default());
    }

    #[test]
    fn kind_names_the_variant() {
        assert_eq!(
            ChannelEvent::PingInterval { interval_ms: 2.0 }.kind(),
            "PingInterval"
        );
        assert_eq!(
            ChannelEvent::SessionInitialized(1).kind(),
            "SessionInitialized"
        );
        assert_eq!(ChannelEvent::UsbChannelReady.kind(), "UsbChannelReady");
        assert_eq!(
            ChannelEvent::Disconnected(ChannelType::Main, DisconnectReason::ServerClosed).kind(),
            "Disconnected"
        );
    }
}
