/// Main channel handler - session management, ping/pong, channel list
use anyhow::{Context, Result};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

use crate::display::MAX_SURFACE_DIMENSION;
use crate::mm_clock::MmClock;
use crate::opcode_counters::OpcodeCounters;
use crate::session_state::{PrimarySurface, SessionState};
use crate::snapshots::{MainSnapshot, OutstandingResizeSnapshot};
use crate::{
    ByteCounter, CaptureSink, ClipboardBackend, LogConfig, NotificationEntry, NotificationSource,
    TrafficSink,
};
use shakenfist_spice_protocol::constants::vd_agent::{
    VD_AGENT_ANNOUNCE_CAPABILITIES, VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
    VD_AGENT_CAP_CLIPBOARD_SELECTION, VD_AGENT_CAP_GUEST_LINEEND_CRLF,
    VD_AGENT_CAP_MONITORS_CONFIG, VD_AGENT_CAP_MOUSE_STATE, VD_AGENT_CAP_REPLY, VD_AGENT_CLIPBOARD,
    VD_AGENT_CLIPBOARD_GRAB, VD_AGENT_CLIPBOARD_NONE, VD_AGENT_CLIPBOARD_RELEASE,
    VD_AGENT_CLIPBOARD_REQUEST, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
    VD_AGENT_CLIPBOARD_UTF8_TEXT, VD_AGENT_CONFIG_MONITORS_FLAG_USE_POS, VD_AGENT_MONITORS_CONFIG,
    VD_AGENT_REPLY,
};
use shakenfist_spice_protocol::link::SpiceStream;
use shakenfist_spice_protocol::logging::{self, message_names};
use shakenfist_spice_protocol::messages::agent_stream::{
    AgentMessage, AgentReassembler, AgentStreamItem, MAX_CLIPBOARD_DATA_SIZE,
};
use shakenfist_spice_protocol::messages::vd_agent::{
    AnnounceCapabilities, Clipboard, ClipboardGrab, ClipboardRelease, ClipboardRequest,
    ClipboardWireType, MonConfig, MonitorsConfig, VdAgentMessageHeader, VdAgentReply,
};
use shakenfist_spice_protocol::messages::{
    make_message, AgentDisconnected, AgentTokens, ChannelsList, Disconnecting, MainInit,
    MainMouseMode, MouseModeRequest, MultiMediaTime, Notify, Ping, ReceiveBuffer, SetAck, WireType,
};
use shakenfist_spice_protocol::reader::LinkError;
use shakenfist_spice_protocol::{
    main_client, main_server, warn_once, ChannelType, NotifySeverity, MOUSE_MODE_CLIENT,
};

use super::agent_queue::AgentSendQueue;
use super::{ChannelEvent, DisconnectReason, EventSink, MAX_MESSAGE_BODY};

/// True when the server supports CLIENT (absolute) mouse mode but
/// is currently in a different mode. Used to decide whether to
/// send a `MOUSE_MODE_REQUEST(CLIENT)` after INIT or after a
/// MOUSE_MODE change (e.g. after the guest reboots, the server
/// often reverts to SERVER/relative mode).
pub(crate) fn should_request_client_mouse_mode(supported: u32, current: u32) -> bool {
    supported & MOUSE_MODE_CLIENT != 0 && current != MOUSE_MODE_CLIENT
}

/// Milliseconds between two consecutive server PINGs, or `None` on the
/// first PING of a session, where there is no earlier timestamp to diff
/// against. `f32` matches the `LatencyTracker` history the sample feeds;
/// sub-millisecond precision is not visible in a sparkline.
fn ping_interval_ms(last: Option<Instant>, now: Instant) -> Option<f32> {
    let last = last?;
    Some(((now - last).as_secs_f64() * 1000.0) as f32)
}

/// Normalise text so the clipboard echo dedup is invariant
/// under line-ending munging during host-clipboard round
/// trips. Windows and some Wayland compositors flip
/// `\n` ↔ `\r\n` and trim or append trailing whitespace, so
/// the raw text we sent and the raw text we read back differ
/// even though the user-visible content is identical.
fn normalize_clipboard(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end()
        .to_string()
}

/// Clipboard text from the host, made ready for a guest that announced
/// `VD_AGENT_CAP_GUEST_LINEEND_CRLF`: every `\n` becomes `\r\n`, except
/// one already preceded by `\r`, so CRLF text is not doubled. spice-gtk's
/// `spice_unix2dos` does the same.
fn lf_to_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 16);
    let mut previous = None;
    for c in text.chars() {
        if c == '\n' && previous != Some('\r') {
            out.push('\r');
        }
        out.push(c);
        previous = Some(c);
    }
    out
}

/// The length in bytes of `lf_to_crlf(text)`, without building it: the
/// guest's limit applies to the converted text, and a text too long for
/// it should not be doubled in memory only to be refused. `\r` and `\n`
/// are single bytes in UTF-8 and never part of a longer character, so
/// counting bytes counts what `lf_to_crlf` sees.
fn lf_to_crlf_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    let added = bytes
        .iter()
        .enumerate()
        .filter(|&(i, &b)| b == b'\n' && (i == 0 || bytes[i - 1] != b'\r'))
        .count();
    bytes.len() + added
}

/// Clipboard text from a guest that announced
/// `VD_AGENT_CAP_GUEST_LINEEND_CRLF`, made ready for the host: every
/// `\r\n` becomes `\n`. A lone `\r` is kept, as spice-gtk's
/// `spice_dos2unix` keeps it.
fn crlf_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Hash the normalised clipboard text. Storing the hash
/// instead of the text keeps clipboard contents — which can
/// include passwords — out of the long-lived per-channel
/// state.
fn hash_clipboard(text: &str) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    normalize_clipboard(text).hash(&mut h);
    h.finish()
}

/// The capabilities ryll announces to the guest agent: a request for the
/// agent's own, and the features ryll implements.
fn client_agent_capabilities() -> AnnounceCapabilities {
    let mut caps = AnnounceCapabilities {
        request: 1,
        caps: Vec::new(),
    };
    for cap in [
        VD_AGENT_CAP_MOUSE_STATE,
        VD_AGENT_CAP_MONITORS_CONFIG,
        VD_AGENT_CAP_REPLY,
        VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
        VD_AGENT_CAP_CLIPBOARD_SELECTION,
    ] {
        caps.set_capability(cap);
    }
    caps
}

/// What a frontend tells the main channel about the guest's display
/// size, on the queue `MainChannel::new` takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplaySize {
    /// Ask the guest for this size: the GUI's window was resized, the
    /// browser's viewport changed, or a control-socket client sent
    /// `resize`. Debounced for 200 ms, then sent to the agent as a
    /// `VD_AGENT_MONITORS_CONFIG`, or held until there is an agent.
    Requested(u32, u32),
    /// The guest already has this size, because the frontend has just
    /// fitted itself to the guest's surface (the GUI's auto-fit). Sends
    /// nothing; it records the size as the one the agent has and drops
    /// any requested size still pending, which the frontend has
    /// abandoned by following the guest. Without it, a size requested
    /// before the agent connected would be sent once it did, and would
    /// resize the guest away from the size it chose and the window
    /// had since fitted to.
    GuestHas(u32, u32),
}

/// Round a display dimension down to the 8-pixel grid that every size
/// ryll asks the guest for is on, with 8 as the floor.
///
/// The GUI's window-driven resize and the control socket's `resize`
/// verb both go through this, so the guest sees the same sizes from
/// either. (Web mode rounds to even instead: its H.264 encoder needs
/// that, and nothing more, so it asks for exactly the browser's size.)
pub fn align_monitor_dimension(dim: u32) -> u32 {
    (dim.max(8) / 8) * 8
}

/// The `VD_AGENT_MONITORS_CONFIG` ryll sends for a `width`x`height`
/// window: `monitors` identical 32-bit monitors (one if `monitors` is 0),
/// laid side by side and positioned only when there is more than one.
fn agent_monitors_config(monitors: u8, width: u32, height: u32) -> MonitorsConfig {
    let active = if monitors == 0 { 1 } else { monitors as u32 };
    let flags = if active > 1 {
        VD_AGENT_CONFIG_MONITORS_FLAG_USE_POS
    } else {
        0
    };
    let monitors = (0..active)
        .map(|i| MonConfig {
            height,
            width,
            depth: 32,
            // The wire field is an int32. `note_display_size` keeps
            // each side within MAX_SURFACE_DIMENSION, so with at most
            // 255 monitors the product fits easily; it is computed
            // wide and saturated anyway, so no width can overflow it.
            x: if active > 1 {
                i32::try_from(u64::from(width) * u64::from(i)).unwrap_or(i32::MAX)
            } else {
                0
            },
            y: 0,
        })
        .collect();
    MonitorsConfig {
        flags,
        monitors,
        physical_sizes: Vec::new(),
    }
}

/// A complete guest agent message: the `VDAgentMessage` header, then
/// `payload`.
fn agent_message(ty: u32, payload: &[u8]) -> Vec<u8> {
    let mut agent = Vec::with_capacity(VdAgentMessageHeader::SIZE + payload.len());
    VdAgentMessageHeader::new(ty, payload.len() as u32).write(&mut agent);
    agent.extend_from_slice(payload);
    agent
}

/// A guest clipboard message, parsed for the negotiated layout.
enum GuestClipboard {
    Grab(ClipboardGrab),
    Data(Clipboard),
    Request(ClipboardRequest),
    Release(ClipboardRelease),
}

impl GuestClipboard {
    /// Parse a clipboard message of `agent_type`, which must be one of the
    /// four clipboard message types; any other type is refused with
    /// [`LinkError::Unsupported`].
    fn decode(agent_type: u32, payload: &[u8], has_selection: bool) -> Result<Self, LinkError> {
        Ok(match agent_type {
            VD_AGENT_CLIPBOARD_GRAB => {
                GuestClipboard::Grab(ClipboardGrab::decode_with(payload, has_selection)?)
            }
            VD_AGENT_CLIPBOARD => {
                GuestClipboard::Data(Clipboard::decode_with(payload, has_selection)?)
            }
            VD_AGENT_CLIPBOARD_REQUEST => {
                GuestClipboard::Request(ClipboardRequest::decode_with(payload, has_selection)?)
            }
            VD_AGENT_CLIPBOARD_RELEASE => {
                GuestClipboard::Release(ClipboardRelease::decode_with(payload, has_selection)?)
            }
            _ => {
                return Err(LinkError::Unsupported {
                    what: "non-clipboard agent message type",
                })
            }
        })
    }

    fn selection(&self) -> u8 {
        match self {
            GuestClipboard::Grab(m) => m.selection,
            GuestClipboard::Data(m) => m.selection,
            GuestClipboard::Request(m) => m.selection,
            GuestClipboard::Release(m) => m.selection,
        }
    }

    fn agent_type(&self) -> u32 {
        match self {
            GuestClipboard::Grab(_) => VD_AGENT_CLIPBOARD_GRAB,
            GuestClipboard::Data(_) => VD_AGENT_CLIPBOARD,
            GuestClipboard::Request(_) => VD_AGENT_CLIPBOARD_REQUEST,
            GuestClipboard::Release(_) => VD_AGENT_CLIPBOARD_RELEASE,
        }
    }
}

/// Request opcodes that the guest agent acknowledges with a
/// `VD_AGENT_REPLY` message. To add another type, append its
/// constant here — that is the only change needed on the send
/// side.
const REPLY_ELIGIBLE_AGENT_REQUEST_TYPES: &[u32] = &[VD_AGENT_MONITORS_CONFIG];

/// Maximum entries retained in the recent-reply-lag ring.
const MAX_RECENT_AGENT_REPLIES: usize = 16;

/// How long the client may sit at zero agent tokens with agent messages
/// still queued before we call the agent stalled and push a Warn
/// notification.
///
/// spice-server hands tokens back as the guest consumes client data, in
/// batches of `REDS_TOKENS_TO_SEND` (5) out of a window of
/// `REDS_AGENT_WINDOW_SIZE` (10), so a client at zero tokens has at least
/// six chunks the guest has not read yet. A reading agent clears that
/// in milliseconds; five seconds of it is a guest that has stopped
/// reading. Messages the server consumes itself (MONITORS_CONFIG on QXL
/// guests) return their tokens without involving the agent, so this
/// cannot misfire the way waiting for VD_AGENT_REPLY did (#429).
const STUCK_AGENT_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(5);

/// How often a continuing stall repeats its Warn notification.
///
/// The notification text never changes, so each repeat folds into the
/// first entry and raises its `count`, as long as repeats land inside
/// the GUI's dedup window (`NOTIFICATION_DEDUP_WINDOW`, 30 s, in
/// `ryll/src/notifications.rs`). Keep this shorter than that window, or
/// a long stall becomes one panel entry per repeat again.
const STUCK_AGENT_NOTIFY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);

/// Stable text of the stalled-agent notification; see
/// `STUCK_AGENT_NOTIFY_INTERVAL` for why it must not vary.
const STUCK_AGENT_MESSAGE: &str =
    "Guest agent is not accepting messages (clipboard and display resize are on hold)";

/// How long the guest has to apply a resize before ryll says it did
/// not.
///
/// The evidence is a fresh primary `SURFACE_CREATE`, which the display
/// channel publishes through `SessionState`. A guest that honours the
/// request redraws in well under a second; one that cannot (no session
/// vdagent, a desktop that ignores agent-driven resizes, a driver with
/// no such mode) never does. Long enough that a loaded guest is not
/// accused, short enough that the user has not moved on.
const RESIZE_OUTCOME_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Stable text of the unapplied-resize notification. It names no size
/// so that repeats fold: the notification store merges entries only
/// when their text matches, and dragging a window edge on a guest that
/// ignores resizes otherwise leaves one entry per size it settled on.
/// The size goes in the log line instead.
const RESIZE_UNAPPLIED_MESSAGE: &str = "The guest did not apply the requested display resolution \
     -- check that spice-vdagent is running in the guest's desktop session";

/// Seconds between a session-relative timestamp and now, floored at
/// zero so a clock that has not moved cannot read as negative.
///
/// Worth a function because the stored value is a timestamp, not an
/// age: logging it directly claimed a resize was requested as long ago
/// as the session had been up.
fn secs_since(then_secs: f64, now_secs: f64) -> f64 {
    (now_secs - then_secs).max(0.0)
}

/// A resize sent to the guest agent, waiting to be judged.
#[derive(Debug, Clone, Copy)]
struct OutstandingResize {
    width: u32,
    height: u32,
    /// The primary surface when the request went out. A guest that
    /// applies the request creates a new primary surface, so the same
    /// surface at the deadline means nothing happened.
    ///
    /// Judged by the surface's generation rather than its size,
    /// because a guest legitimately lands on the size it was already
    /// at -- its driver pads the mode, its desktop rounds it -- and
    /// that is still the guest acting. Comparing sizes accused such a
    /// guest of ignoring the request.
    surface_before: Option<PrimarySurface>,
    /// Session-relative seconds at which it was queued.
    sent_at_secs: f64,
    /// The `AgentSendQueue::delivered` figure at which this request
    /// has actually left ryll.
    ///
    /// `send_agent_data_message` reports success once the message is
    /// queued and as much of it as the server's tokens allow has gone
    /// out, so a token-starved agent leaves the request sitting in
    /// ryll's own queue. Judging it then would tell the operator to
    /// check spice-vdagent about a message the guest has never been
    /// offered -- and ryll already has a notification for that case
    /// (`STUCK_AGENT_MESSAGE`).
    deliver_target: u64,
}

/// Ceiling for `outstanding_agent_request_count`.
///
/// On QXL guests spice-server hands MONITORS_CONFIG to the display
/// device instead of the agent, so no VD_AGENT_REPLY ever comes and the
/// count grows by one per monitors-config send for the whole session.
/// Past this point the exact number carries no information, and it keeps
/// the bug-report field a readable two digits.
const MAX_OUTSTANDING_AGENT_REQUESTS: u32 = 99;

/// Whether the agent is holding the client up: connected, no tokens left,
/// and messages still waiting to go.
fn agent_starved(agent_connected: bool, agent_tokens: u32, messages_queued: bool) -> bool {
    agent_connected && agent_tokens == 0 && messages_queued
}

/// Whether to push the stalled-agent notification now.
///
/// `starved_since` is when the current starvation began, if it has;
/// `last_notified` is when this starvation episode last notified, reset
/// to `None` when the episode ends.
fn should_warn_agent_stalled(
    starved_since: Option<Instant>,
    last_notified: Option<Instant>,
    now: Instant,
) -> bool {
    let Some(since) = starved_since else {
        return false;
    };
    if now.saturating_duration_since(since) < STUCK_AGENT_THRESHOLD {
        return false;
    }
    last_notified.is_none_or(|t| now.saturating_duration_since(t) >= STUCK_AGENT_NOTIFY_INTERVAL)
}

pub struct MainChannel {
    stream: SpiceStream,
    events: EventSink,
    /// Mouse mode and agent state, published as latest values rather
    /// than as events so a stalled UI cannot lose them; see
    /// `crate::session_state`.
    state: SessionState,
    buffer: ReceiveBuffer,
    session_id: Option<u32>,
    agent_connected: bool,
    agent_tokens: u32,
    /// Agent messages waiting for `agent_tokens`; see `agent_queue`.
    agent_queue: AgentSendQueue,
    /// Guest agent messages being put back together from AGENT_DATA.
    agent_stream: AgentReassembler,
    agent_caps_announced: bool,
    guest_caps_received: bool,
    /// Whether the guest agent announced `VD_AGENT_CAP_CLIPBOARD_SELECTION`,
    /// so that clipboard messages in both directions carry a selection
    /// header. `None` until the guest's capabilities arrive: the layout is
    /// unknown before then, so no clipboard traffic is sent or parsed.
    guest_clipboard_selection: Option<bool>,
    /// Whether the guest agent announced `VD_AGENT_CAP_GUEST_LINEEND_CRLF`.
    /// Clipboard text crossing to such a guest is converted from the
    /// host's LF line endings to CRLF, and back on the way out, as
    /// spice-gtk does. The renderer's host side is LF in every mode.
    guest_crlf: bool,
    /// Whether the server has sent `DISCONNECTING`. The event announcing
    /// it is sent with `emit`, which gives up on a stalled frontend, so
    /// the read loop also reports its own end as
    /// [`DisconnectReason::ServerAnnounced`] once this is set: that
    /// report is sent with `emit_terminal`, which cannot be dropped, and
    /// the frontends decide not to reconnect on it.
    server_announced_end: bool,
    /// Whether `ATTACH_CHANNELS` has been sent. It goes once, from the
    /// first `INIT`.
    channels_requested: bool,
    monitors: u8,
    monitors_config_rx: mpsc::Receiver<DisplaySize>,
    /// The latest size asked for and not yet sent to the agent. Kept
    /// until it is sent, so a size asked for before the agent connects
    /// goes out once it does; see `maybe_send_agent_monitors_config`.
    pending_monitors_config: Option<(u32, u32)>,
    /// When the 200 ms resize debounce ends, while one is running. A
    /// size is only sent once this is `None`, so that a drag through
    /// many sizes reaches the agent as the one it settled on.
    resize_debounce: Option<tokio::time::Instant>,
    last_sent_monitors_config: Option<(u32, u32)>,
    /// The resize sent to the agent and not yet accounted for, and the
    /// primary surface's size when it went out. See
    /// `check_resize_outcome`.
    outstanding_resize: Option<OutstandingResize>,
    /// When to judge `outstanding_resize`, while one is outstanding.
    resize_outcome_deadline: Option<tokio::time::Instant>,
    /// Resizes sent to the agent, and the ones the guest never
    /// applied. Mirrored into `MainSnapshot`.
    resize_requests_sent_count: u64,
    resize_unapplied_count: u64,
    last_clipboard_hash: Option<u64>,
    /// The clipboard backend's generation at the last poll that read
    /// it, for a backend that keeps one; a poll that finds it unchanged
    /// skips the read. See `ClipboardBackend::generation`.
    last_polled_clipboard_generation: Option<u64>,
    clipboard: Option<Arc<dyn ClipboardBackend>>,
    capture: Option<Arc<dyn CaptureSink>>,
    byte_counter: Arc<ByteCounter>,
    traffic: Arc<dyn TrafficSink>,
    log_config: LogConfig,
    snapshot: Arc<Mutex<MainSnapshot>>,
    bytes_in: u64,
    bytes_out: u64,
    last_ping_at: Option<Instant>,
    /// Local cache of disconnect-cause diagnostic fields,
    /// flushed to `snapshot` by `update_snapshot()`. Mirrors the
    /// matching fields on `MainSnapshot`.
    last_recv_ts_secs: Option<f64>,
    last_send_ts_secs: Option<f64>,
    ping_recv_count: u32,
    pong_send_count: u32,
    last_ping_recv_ts_secs: Option<f64>,
    /// True after `maybe_request_client_mouse_mode` sends a
    /// `MOUSE_MODE_REQUEST(CLIENT)` and until a MOUSE_MODE
    /// message confirms we're in CLIENT mode. Stops a flappy
    /// or hostile server from amplifying outbound requests
    /// 1:1 on inbound MOUSE_MODE messages.
    mouse_mode_request_pending: bool,
    /// Fired once when the INIT message arrives. The session
    /// orchestrator awaits this to learn the session id before
    /// connecting secondary channels. Wrapped in Option so the
    /// signal can be consumed exactly once via `take()`.
    session_init_signal: Option<oneshot::Sender<u32>>,
    /// Fired once when CHANNELS_LIST arrives. Carries the list of
    /// (ChannelType, channel_id) tuples the server advertised,
    /// which the orchestrator uses to spawn secondary channels.
    channels_avail_signal: Option<oneshot::Sender<Vec<(ChannelType, u8)>>>,
    /// Cumulative count of `CHANNELS_LIST` messages refused because
    /// they held more entries than [`ChannelsList::linkable`] accepts.
    /// Mirrored into `MainSnapshot::channel_lists_refused`.
    channel_lists_refused: u64,
    /// Count of pcap-capture packets rejected by the writer task's
    /// queue. Mirrored into `MainSnapshot::writer_dropped_count`.
    capture_dropped_count: u64,
    /// The server's mouse mode as last announced by MAIN_INIT or
    /// MOUSE_MODE. Mirrored into `MainSnapshot::server_mouse_mode`.
    server_mouse_mode: Option<u32>,
    /// Bounded per-opcode message counters; flushed to the
    /// snapshot by `update_snapshot`. See `OpcodeCounters`.
    opcodes: OpcodeCounters,
    /// Shared mm_time clock — writer side. Updated from
    /// `MAIN_INIT::multi_media_time` and from
    /// `MULTI_MEDIA_TIME` messages. The display channel reads
    /// the same `Arc` to compute "now in mm_time" at
    /// `STREAM_REPORT` send time.
    mm_clock: Arc<MmClock>,
    /// Per-request-type send timestamps for REPLY-eligible
    /// agent requests. Keyed by VD_AGENT_* opcode. Populated in
    /// `send_agent_data_message` for types in
    /// `REPLY_ELIGIBLE_AGENT_REQUEST_TYPES`; consumed on REPLY
    /// receipt in `handle_agent_message`.
    ///
    /// `HashMap` (rather than `Option<(u32, Instant)>`) because
    /// `REPLY_ELIGIBLE_AGENT_REQUEST_TYPES` is sized to grow:
    /// today it has one entry (MONITORS_CONFIG), DISPLAY_CONFIG
    /// is the documented next addition for Windows agents. One
    /// allocation per channel + one lookup per send is a fine
    /// price for a fixed API surface as types are added.
    agent_request_send_ts: HashMap<u32, Instant>,
    /// Cumulative count of REPLY-eligible agent requests sent.
    agent_request_count: u32,
    /// Cumulative count of VD_AGENT_REPLY messages received.
    agent_reply_count: u32,
    /// Cumulative count of REPLY messages whose `error` is not
    /// VD_AGENT_SUCCESS (1).
    agent_reply_error_count: u32,
    /// Session-relative seconds at the most recent REPLY
    /// receipt.
    last_agent_reply_ts_secs: Option<f64>,
    /// Microseconds between the most recent matched request
    /// send and its REPLY. None until the first matched REPLY.
    last_agent_reply_lag_us: Option<u32>,
    /// Bounded ring of recent reply lags (µs), oldest first.
    /// Capped at `MAX_RECENT_AGENT_REPLIES` (16).
    recent_agent_reply_lag_us: VecDeque<u32>,
    /// Count of REPLY-eligible requests sent without a matching
    /// REPLY yet. Increments on send; decrements (saturating)
    /// on every REPLY received.
    outstanding_agent_request_count: u32,
    /// When the client last ran out of agent tokens with messages still
    /// queued, if it has not had tokens back since. See `agent_starved`.
    agent_starved_since: Option<Instant>,
    /// `agent_starved_since` as session-relative seconds, for snapshots.
    agent_starved_since_ts_secs: Option<f64>,
    /// Starvation episodes that lasted past `STUCK_AGENT_THRESHOLD`.
    agent_stall_count: u32,
    /// When the current starvation episode last notified; `None` outside
    /// an episode, or before its first notification.
    last_stuck_agent_notification_at: Option<Instant>,
}

impl MainChannel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream: SpiceStream,
        events: EventSink,
        state: SessionState,
        capture: Option<Arc<dyn CaptureSink>>,
        byte_counter: Arc<ByteCounter>,
        traffic: Arc<dyn TrafficSink>,
        snapshot: Arc<Mutex<MainSnapshot>>,
        monitors_config_rx: mpsc::Receiver<DisplaySize>,
        monitors: u8,
        log_config: LogConfig,
        clipboard: Option<Arc<dyn ClipboardBackend>>,
        session_init_signal: oneshot::Sender<u32>,
        channels_avail_signal: oneshot::Sender<Vec<(ChannelType, u8)>>,
        mm_clock: Arc<MmClock>,
    ) -> Self {
        MainChannel {
            stream,
            events,
            state,
            buffer: ReceiveBuffer::with_capacity(65536),
            session_id: None,
            agent_connected: false,
            agent_tokens: 0,
            agent_queue: AgentSendQueue::default(),
            agent_stream: AgentReassembler::default(),
            agent_caps_announced: false,
            monitors,
            monitors_config_rx,
            pending_monitors_config: None,
            resize_debounce: None,
            last_sent_monitors_config: None,
            outstanding_resize: None,
            resize_outcome_deadline: None,
            resize_requests_sent_count: 0,
            resize_unapplied_count: 0,
            guest_caps_received: false,
            guest_clipboard_selection: None,
            guest_crlf: false,
            server_announced_end: false,
            channels_requested: false,
            last_clipboard_hash: None,
            last_polled_clipboard_generation: None,
            clipboard,
            capture,
            byte_counter,
            traffic,
            log_config,
            snapshot,
            bytes_in: 0,
            bytes_out: 0,
            last_ping_at: None,
            last_recv_ts_secs: None,
            last_send_ts_secs: None,
            ping_recv_count: 0,
            pong_send_count: 0,
            last_ping_recv_ts_secs: None,
            mouse_mode_request_pending: false,
            session_init_signal: Some(session_init_signal),
            channels_avail_signal: Some(channels_avail_signal),
            channel_lists_refused: 0,
            capture_dropped_count: 0,
            server_mouse_mode: None,
            opcodes: OpcodeCounters::new(message_names::main_server, message_names::main_client),
            mm_clock,
            agent_request_send_ts: HashMap::new(),
            agent_request_count: 0,
            agent_reply_count: 0,
            agent_reply_error_count: 0,
            last_agent_reply_ts_secs: None,
            last_agent_reply_lag_us: None,
            recent_agent_reply_lag_us: VecDeque::new(),
            outstanding_agent_request_count: 0,
            agent_starved_since: None,
            agent_starved_since_ts_secs: None,
            agent_stall_count: 0,
            last_stuck_agent_notification_at: None,
        }
    }

    #[allow(dead_code)]
    pub fn session_id(&self) -> Option<u32> {
        self.session_id
    }

    /// Public entry point. Wraps `run_loop` so any error
    /// propagating out of the inner select! arms is logged
    /// before the task ends. Without this, `?` propagations
    /// inside the loop end the task silently, which in
    /// session-001d hid the cause of main going dark mid-run
    /// with no log line explaining why.
    ///
    /// `Box::pin` heap-allocates the inner state machine so
    /// the wrapper does not inline `run_loop`'s entire async
    /// state into its own frame. Without this, debug builds
    /// overflowed the tokio worker stack at channel startup
    /// (verified on macOS with session-001e: stack overflow
    /// in `tokio-rt-worker` before the first PING was even
    /// processed).
    pub async fn run(&mut self) -> Result<()> {
        let result = Box::pin(self.run_loop()).await;
        match &result {
            Ok(()) => info!("main: run loop exited cleanly"),
            Err(e) => error!("main: run loop exited with error: {:#}", e),
        }
        result
    }

    // `last_arm` is observable only when the heartbeat arm fires
    // before the next iteration overwrites it; all other reads of
    // it look "dead" to clippy. The lint is correct in the strict
    // sense but uninformative for diagnostic state, so suppress
    // it for this function only. Will go away when the heartbeat
    // is removed.
    #[allow(unused_assignments)]
    async fn run_loop(&mut self) -> Result<()> {
        info!("main: channel started");

        // Diagnostic env var for the K1 hang investigation. When
        // RYLL_DISABLE_CLIPBOARD_POLL=1 is set in the environment,
        // the clipboard_interval is replaced by `None` and the
        // corresponding select! arm becomes a never-resolving
        // future (`std::future::pending`), effectively removing
        // it from main's loop. If K1 stops reproducing under this
        // flag, the clipboard arm is the trigger; if it still
        // reproduces, the bug is elsewhere. Will be removed when
        // K1 is closed.
        let disable_clipboard_poll = std::env::var("RYLL_DISABLE_CLIPBOARD_POLL")
            .map(|v| v == "1")
            .unwrap_or(false);
        if disable_clipboard_poll {
            info!("main: clipboard polling disabled via RYLL_DISABLE_CLIPBOARD_POLL");
        }
        let mut clipboard_interval = if disable_clipboard_poll {
            None
        } else {
            let mut i = tokio::time::interval(std::time::Duration::from_millis(500));
            i.tick().await;
            Some(i)
        };

        // The watchdog thread and its heartbeat.  The store side stays
        // here (see the select loop below); the thread itself lives in
        // watchdog.rs, so its deliberate raw-stderr reporting -- and the
        // wave 1 exemption marker justifying it -- scope to that module
        // rather than to all of this file.  Note that naming the marker
        // here in full would exempt this file again, which is the whole
        // thing the move was for.
        let last_heartbeat_ms = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        super::watchdog::spawn_if_enabled(&last_heartbeat_ms);
        // Diagnostic heartbeat for the K1 hang investigation
        // (sessions 001b/c/d/f/g). main's task has been observed
        // to silently stop polling some time after T+465 across
        // every K1 reproduction — neither the read branch nor the
        // keepalive branch fires after that, but the task also
        // doesn't exit. The wrapper-level "exited cleanly" /
        // "exited with error" log lines never appear for main,
        // confirming run_loop doesn't return — it's blocked on
        // an `.await` somewhere we can't see from snapshots.
        //
        // This heartbeat fires every 1 s. Each tick logs which
        // select arm fired most recently, so when main goes
        // dark we can read backwards to "the last arm that
        // ran was X" and narrow the hang to a specific code
        // path. Removing this when K1 is closed.
        let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(1));
        heartbeat.tick().await;
        // Stalled-agent warning. Polls every 5 s for agent token starvation
        // (see `STUCK_AGENT_THRESHOLD`).
        let mut stuck_agent_check = tokio::time::interval(std::time::Duration::from_secs(5));
        stuck_agent_check.tick().await;
        let mut last_arm: &'static str = "startup";
        // Iteration counter for K1 hang investigation. Incremented at
        // the top of every loop body. Logged from the heartbeat arm
        // alongside last_arm. If iter_count keeps climbing while
        // last_arm stays the same, the loop is iterating but no
        // non-heartbeat arm is firing (timer wakers/IO wakers are
        // silent). If iter_count stops climbing entirely, the loop
        // body itself is stuck somewhere.
        let mut iter_count: u64 = 0;
        let mut last_data_received = tokio::time::Instant::now();
        // Backstop for an unreachable / dead server, not a primary
        // mechanism. The SPICE server's own connectivity check is at
        // 30 s (CLIENT_CONNECTIVITY_TIMEOUT, main-channel-client.cpp:38)
        // and produces a more informative log line than our local
        // timer. Setting this above 30 s ensures the server-side
        // check fires unambiguously first when the server is still
        // alive, leaving our timer to catch the case where the
        // server disappears without any FIN/RST.
        let keepalive_timeout = std::time::Duration::from_secs(90);
        // Cleared once every resize sender has gone. A closed receiver
        // is ready at once, every time, so left in the select it would
        // spin the loop.
        let mut monitors_config_open = true;

        loop {
            iter_count = iter_count.wrapping_add(1);
            let mut chunk = [0u8; 65536];
            let stream = &mut self.stream;
            let monitors_config_rx = &mut self.monitors_config_rx;

            let resize_debounce = self.resize_debounce;
            let debounce_sleep = async {
                match resize_debounce {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };

            let resize_outcome_deadline = self.resize_outcome_deadline;
            let resize_outcome_sleep = async {
                match resize_outcome_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                n = async {
                    match stream {
                        SpiceStream::Plain(s) => {
                            use tokio::io::AsyncReadExt;
                            s.read(&mut chunk).await
                        }
                        SpiceStream::Tls(s) => {
                            use tokio::io::AsyncReadExt;
                            s.read(&mut chunk).await
                        }
                        SpiceStream::TlsServer(s) => {
                            use tokio::io::AsyncReadExt;
                            s.read(&mut chunk).await
                        }
                    }
                } => {
                    last_arm = "read";
                    let n = match n {
                        Ok(n) => n,
                        // A server that has said it is ending the session
                        // may reset the socket rather than close it; that
                        // is the end it announced, not a failure.
                        Err(e) if self.server_announced_end => {
                            info!("main: read failed after the server's DISCONNECTING: {}", e);
                            0
                        }
                        Err(e) => return Err(e.into()),
                    };
                    if n == 0 {
                        info!("main: channel disconnected");
                        self.emit_session_ended(DisconnectReason::ServerClosed).await;
                        break;
                    }

                    last_data_received = tokio::time::Instant::now();
                    self.byte_counter.add(n as u64);
                    if let Some(ref c) = self.capture {
                        if !c.packet_received("main", &chunk[..n]) {
                            self.capture_dropped_count =
                                self.capture_dropped_count.saturating_add(1);
                        }
                    }
                    self.buffer.extend_from_slice(&chunk[..n]);
                    self.bytes_in += n as u64;
                    self.last_recv_ts_secs = Some(self.traffic.elapsed().as_secs_f64());

                    last_arm = "read+process_messages";
                    self.process_messages().await?;
                    last_arm = "read+process_messages_done";
                }
                resize = monitors_config_rx.recv(), if monitors_config_open => {
                    last_arm = "monitors_config_rx";
                    let Some(size) = resize else {
                        debug!("main: resize senders gone; no more resizes this session");
                        monitors_config_open = false;
                        continue;
                    };
                    self.note_display_size(size);
                }
                _ = debounce_sleep => {
                    last_arm = "debounce_sleep";
                    self.resize_debounce = None;
                    if let Some((width, height)) = self.pending_monitors_config {
                        info!("main: resize debounced: {}x{}", width, height);
                        self.events.emit(ChannelEvent::MonitorsConfig { width, height }).await;
                        self.maybe_send_agent_monitors_config().await?;
                    }
                }
                _ = resize_outcome_sleep => {
                    last_arm = "resize_outcome_sleep";
                    self.check_resize_outcome().await;
                    last_arm = "resize_outcome_sleep_done";
                }
                _ = async {
                    match &mut clipboard_interval {
                        Some(i) => { i.tick().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    last_arm = "clipboard_interval";
                    if self.agent_connected
                        && self.agent_caps_announced
                        && self.guest_clipboard_selection.is_some()
                    {
                        last_arm = "clipboard_interval+poll";
                        self.poll_host_clipboard().await?;
                        last_arm = "clipboard_interval+poll_done";
                    }
                }
                _ = tokio::time::sleep_until(last_data_received + keepalive_timeout) => {
                    last_arm = "keepalive_timeout";
                    info!("main: no data received for {}s, assuming disconnected", keepalive_timeout.as_secs());
                    // Mark the snapshot before emitting Disconnected so
                    // the disconnect-cause record can distinguish "we
                    // timed ourselves out" from a real EOF / RST.
                    if let Ok(mut snap) = self.snapshot.lock() {
                        snap.keepalive_timeout_fired = true;
                    }
                    self.emit_session_ended(DisconnectReason::KeepaliveTimeout).await;
                    break;
                }
                _ = stuck_agent_check.tick() => {
                    last_arm = "stuck_agent_check";
                    let now = Instant::now();
                    if should_warn_agent_stalled(
                        self.agent_starved_since,
                        self.last_stuck_agent_notification_at,
                        now,
                    ) {
                        last_arm = "stuck_agent_check+notify";
                        if self.last_stuck_agent_notification_at.is_none() {
                            self.agent_stall_count = self.agent_stall_count.saturating_add(1);
                        }
                        // The varying detail goes to the log and the
                        // snapshot; the notification text stays fixed so
                        // repeats coalesce.
                        let starved_secs = self
                            .agent_starved_since
                            .map(|t| now.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or_default();
                        warn!(
                            "main: guest agent stalled: no agent tokens for {:.1}s, \
                             {} message(s) queued",
                            starved_secs,
                            self.agent_queue.len()
                        );
                        let entry = NotificationEntry::new(
                            NotifySeverity::Warn,
                            NotificationSource::Internal,
                            STUCK_AGENT_MESSAGE.to_string(),
                        );
                        self.events.emit(ChannelEvent::Notification(entry)).await;
                        self.last_stuck_agent_notification_at = Some(now);
                        last_arm = "stuck_agent_check+notify_done";
                    }
                }
                _ = heartbeat.tick() => {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    last_heartbeat_ms.store(now_ms, std::sync::atomic::Ordering::Relaxed);
                    debug!(
                        "main: heartbeat T+{:.1}s iter={} last_arm={} last_recv={:?} \
                         last_send={:?} pongs={}",
                        self.traffic.elapsed().as_secs_f64(),
                        iter_count,
                        last_arm,
                        self.last_recv_ts_secs,
                        self.last_send_ts_secs,
                        self.pong_send_count,
                    );
                }
            }
        }

        Ok(())
    }

    async fn process_messages(&mut self) -> Result<()> {
        while let Some(message) = self.buffer.take_message(MAX_MESSAGE_BODY)? {
            let msg_type = message.header.message_type;
            self.traffic.record_received(
                "main",
                msg_type,
                message_names::main_server(msg_type),
                &message.raw,
            );

            self.handle_message(msg_type, message.payload()).await?;
        }

        self.update_snapshot();
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the main channel's wire dispatch: one arm per SPICE_MSG_MAIN_* \
         opcode, from INIT and CHANNELS_LIST through the agent token \
         flow. The arms share the mm_time clock, the ack window and the \
         session state they publish, so per-opcode methods would split one \
         state machine across the file while each still needed all of it"
    )]
    async fn handle_message(&mut self, msg_type: u16, payload: &[u8]) -> Result<()> {
        let msg_type_str = message_names::main_server(msg_type);

        // Log all messages in verbose mode
        if self.log_config.verbose {
            logging::log_message(
                "received",
                "main",
                msg_type,
                msg_type_str,
                payload.len() as u32,
            );
        }

        // Count before dispatch so both known and unknown opcodes
        // reach the counters. Opcodes with no protocol name fold into
        // the unknown-opcode fields rather than growing the map; see
        // `OpcodeCounters`.
        self.opcodes.record_recv(msg_type);

        match msg_type {
            main_server::INIT => {
                let init = MainInit::decode(payload).context("malformed main INIT")?;
                info!("main: session initialized: id={}", init.session_id);

                // Seed the shared mm_time clock from the server's initial
                // multi_media_time. Display channel readers (STREAM_REPORT) need this
                // base before they can compute a meaningful "now in mm_time".
                self.mm_clock
                    .set(init.multi_media_time, self.traffic.elapsed().as_secs_f64());

                if self.log_config.verbose {
                    logging::log_detail(&format!(
                        "session_id={}, display_channels_hint={}, mouse_modes={}, \
                         current_mouse_mode={}, agent_connected={}, agent_tokens={}, \
                         multimedia_time={}, ram_hint={}",
                        init.session_id,
                        init.display_channels_hint,
                        init.supported_mouse_modes,
                        init.current_mouse_mode,
                        init.agent_connected,
                        init.agent_tokens,
                        init.multi_media_time,
                        init.ram_hint
                    ));
                }

                self.session_id = Some(init.session_id);
                self.agent_connected = init.agent_connected != 0;
                self.agent_tokens = init.agent_tokens;
                self.agent_caps_announced = false;

                // Signal the session orchestrator before any awaits so it
                // can proceed with secondary channel setup immediately.
                if let Some(sig) = self.session_init_signal.take() {
                    let _ = sig.send(init.session_id);
                }

                // Ask for the channel list now, as spice-gtk does in
                // `main_handle_init`. ryll used to wait for the first
                // PING after INIT, which works only because spice-server
                // runs its network test then; a server that sends no
                // PING got no request and ryll waited forever. It goes
                // before the event emit below, which can wait on a slow
                // frontend, so that a local stall does not eat the
                // session's deadline for the list and then read as the
                // server's fault. Once per channel: a repeated INIT does
                // not ask again.
                if !self.channels_requested {
                    self.channels_requested = true;
                    self.request_channels_list().await?;
                }

                if self.agent_connected {
                    self.connect_agent().await?;
                }

                self.events
                    .emit(ChannelEvent::SessionInitialized(init.session_id))
                    .await;
                // Published after the event, as the event it replaced was,
                // so the GUI announces the session before the agent.
                self.publish_agent_connected();
                let mode_name = match init.current_mouse_mode {
                    1 => "server (relative)",
                    2 => "client (absolute)",
                    other => {
                        warn!("main: unknown mouse mode {}", other);
                        "unknown"
                    }
                };
                self.server_mouse_mode = Some(init.current_mouse_mode);
                info!(
                    "main: mouse mode={} ({}), supported_modes={}",
                    init.current_mouse_mode, mode_name, init.supported_mouse_modes
                );
                self.publish_mouse_mode(init.current_mouse_mode);

                // Request client mouse mode (absolute positioning) if
                // the server supports it. Client mode allows absolute
                // MOUSE_POSITION messages; without it the server
                // expects relative MOUSE_MOTION which ryll does not
                // yet implement.
                self.maybe_request_client_mouse_mode(
                    init.supported_mouse_modes,
                    init.current_mouse_mode,
                )
                .await?;
            }

            main_server::MOUSE_MODE => {
                // Server notifies us of a mouse mode change (may be
                // in response to our MOUSE_MODE_REQUEST, or
                // unprompted after a guest reboot).
                //
                // Wire format is two u16s: supported_modes then
                // current_mode. Parsing it as a u32 produces garbage
                // like 131075 (=0x00020003 when supported=3 and
                // current=2) which then fails every mode check. A short
                // payload is warned about and skipped.
                if let Ok(MainMouseMode {
                    supported_modes: supported,
                    current_mode: current,
                }) = MainMouseMode::decode(payload)
                {
                    let mode_name = match current {
                        1 => "server (relative)",
                        2 => "client (absolute)",
                        _ => "unknown",
                    };
                    self.server_mouse_mode = Some(current as u32);
                    info!(
                        "main: mouse mode changed to {} ({}), supported_modes={}",
                        current, mode_name, supported
                    );
                    // Clearing happens regardless of whether the
                    // server's MOUSE_MODE was a direct response to
                    // our request — if we're now in CLIENT mode,
                    // there's nothing left to ask for.
                    if current as u32 == MOUSE_MODE_CLIENT {
                        self.mouse_mode_request_pending = false;
                    }
                    self.publish_mouse_mode(current as u32);

                    // The server often reverts to SERVER mode after a
                    // guest reboot; re-request CLIENT mode so the
                    // absolute MOUSE_POSITION path keeps working.
                    self.maybe_request_client_mouse_mode(supported as u32, current as u32)
                        .await?;
                } else {
                    warn!("main: short MOUSE_MODE payload ({} bytes)", payload.len());
                }
            }

            main_server::MULTI_MEDIA_TIME => {
                // Periodic multimedia-time tick. The server uses
                // this to keep our `mm_time` clock in sync with
                // its own; the display channel reads the clock at
                // STREAM_REPORT send time to compute
                // `last_frame_delay`. Updating the shared
                // `MmClock` here also makes the value visible in
                // `MainSnapshot::mm_time_*` for bug reports.
                if let Ok(MultiMediaTime { time: mm_time }) = MultiMediaTime::decode(payload) {
                    debug!("main: multi_media_time={}", mm_time);
                    self.mm_clock
                        .set(mm_time, self.traffic.elapsed().as_secs_f64());
                } else {
                    debug!(
                        "main: short MULTI_MEDIA_TIME payload ({} bytes)",
                        payload.len()
                    );
                }
            }

            main_server::CHANNELS_LIST => {
                let list = ChannelsList::decode(payload).context("malformed CHANNELS_LIST")?;
                info!(
                    "main: received channel list: {} channels",
                    list.channels.len()
                );

                // Refused before anything else sees the list: both the
                // orchestrator signal and the `ChannelsAvailable` event
                // below hand it onward, and whoever takes it opens a TCP
                // connection and spawns a task per entry. Refused rather
                // than truncated — a list cut down to its first entries
                // is not the session the server described, and the
                // client has no way to know which of them mattered.
                if !list.linkable() {
                    self.channel_lists_refused = self.channel_lists_refused.saturating_add(1);
                    warn_once!(
                        "main:channels_list:unlinkable",
                        "main: refusing CHANNELS_LIST: {} channels is more than the {} a \
                         session can link",
                        list.channels.len(),
                        ChannelsList::MAX_CHANNEL_ENTRIES,
                    );
                    return Ok(());
                }

                let channels: Vec<(ChannelType, u8)> = list
                    .channels
                    .iter()
                    .filter_map(|c| ChannelType::from_u8(c.channel_type).map(|t| (t, c.channel_id)))
                    .collect();

                for (ch_type, ch_id) in &channels {
                    if self.log_config.verbose {
                        logging::log_detail(&format!(
                            "channel: {} (type={}, id={})",
                            ch_type.name(),
                            *ch_type as u8,
                            ch_id
                        ));
                    } else {
                        debug!("  - {} (id={})", ch_type.name(), ch_id);
                    }
                }

                // Signal the session orchestrator before any awaits so it
                // can proceed with secondary channel setup immediately.
                if let Some(sig) = self.channels_avail_signal.take() {
                    let _ = sig.send(channels.clone());
                }

                self.events
                    .emit(ChannelEvent::ChannelsAvailable(channels))
                    .await;
            }

            main_server::PING => {
                let now = Instant::now();
                let interval_ms = ping_interval_ms(self.last_ping_at, now);
                self.last_ping_at = Some(now);
                self.ping_recv_count = self.ping_recv_count.saturating_add(1);
                self.last_ping_recv_ts_secs = Some(self.traffic.elapsed().as_secs_f64());

                let ping = Ping::decode(payload).context("malformed PING")?;

                if self.log_config.verbose {
                    logging::log_detail(&format!(
                        "ping_id={}, timestamp={}",
                        ping.id, ping.timestamp
                    ));
                }

                // Send pong response
                let mut pong_payload = Vec::new();
                ping.pong().write(&mut pong_payload);
                let response = make_message(main_client::PONG, &pong_payload);

                self.send_with_log(main_client::PONG, &response).await?;
                self.pong_send_count = self.pong_send_count.saturating_add(1);

                // Last, so a truncated PING is torn down without leaving a
                // sample behind and a stalled renderer cannot delay the PONG.
                if let Some(interval_ms) = interval_ms {
                    self.events
                        .emit(ChannelEvent::PingInterval { interval_ms })
                        .await;
                }
            }

            main_server::SET_ACK => {
                let set_ack = SetAck::decode(payload).context("malformed SET_ACK")?;

                if self.log_config.verbose {
                    logging::log_detail(&format!(
                        "generation={}, window={}",
                        set_ack.generation, set_ack.window
                    ));
                }

                // Send ack_sync response
                let mut ack_payload = Vec::new();
                set_ack.ack_sync().write(&mut ack_payload);
                let response = make_message(main_client::ACK_SYNC, &ack_payload);

                self.send_with_log(main_client::ACK_SYNC, &response).await?;
            }

            main_server::NOTIFY => {
                let notify = Notify::decode(payload).context("malformed NOTIFY")?;
                let severity = notify.severity_kind();
                let message = notify.message_text().into_owned();
                if self.log_config.verbose {
                    logging::log_detail(&format!(
                        "severity={:?}, visibility={:?}, what={}, message=\"{}\"",
                        severity,
                        notify.visibility_kind(),
                        notify.what,
                        message,
                    ));
                }
                match severity {
                    NotifySeverity::Error => {
                        warn!("main: server notify (error): {}", message)
                    }
                    NotifySeverity::Warn => {
                        warn!("main: server notify (warn): {}", message)
                    }
                    NotifySeverity::Info => info!("main: server notify: {}", message),
                }
                let mut entry = NotificationEntry::new(
                    severity,
                    NotificationSource::Spice {
                        channel: ChannelType::Main,
                        what: notify.what,
                    },
                    message,
                );
                if let Some(v) = notify.visibility_kind() {
                    entry = entry.with_visibility(v);
                }
                self.events.emit(ChannelEvent::Notification(entry)).await;
            }

            main_server::DISCONNECTING => {
                // The reason is only logged, so a short body is no reason
                // to skip the announcement.
                match Disconnecting::decode(payload) {
                    Ok(msg) => info!(
                        "main: server sent disconnect notification (reason={})",
                        msg.reason
                    ),
                    Err(_) => info!("main: server sent disconnect notification"),
                }
                self.server_announced_end = true;
                // Deliberately `emit`, not `emit_session_ended`: this is
                // only an announcement, and the read loop carries on, so
                // blocking here on a stalled UI would stop main answering
                // PINGs, which is K1. It can therefore be dropped; the end
                // of the loop that follows is reported as
                // `ServerAnnounced` too, without the timeout (see
                // `server_announced_end`), so the decision not to
                // reconnect does not rest on this one. spice-server never
                // sends this message anyway (it only handles the client's
                // `DISCONNECTING`), and spice-gtk just logs it.
                self.events
                    .emit(ChannelEvent::Disconnected(
                        ChannelType::Main,
                        DisconnectReason::ServerAnnounced,
                    ))
                    .await;
            }

            main_server::AGENT_CONNECTED => {
                info!("main: vdagent connected");
                self.reset_agent_stream();
                self.agent_connected = true;
                self.publish_agent_connected();
                self.connect_agent().await?;
            }

            // Sent instead of AGENT_CONNECTED because we advertise
            // MAIN_AGENT_CONNECTED_TOKENS. spice-server reset its token
            // accounting when the previous agent detached, so adopt its new
            // window rather than carrying our old count forward (#452). As in
            // spice-gtk, tokens are not zeroed on AGENT_DISCONNECTED: the
            // server still expects the tail of a part-sent message.
            main_server::AGENT_CONNECTED_TOKENS => {
                match AgentTokens::decode(payload) {
                    Ok(AgentTokens { num_tokens: tokens }) => {
                        info!("main: vdagent connected with {} agent tokens", tokens);
                        self.agent_tokens = tokens;
                    }
                    Err(_) => warn!(
                        "main: short AGENT_CONNECTED_TOKENS payload ({} bytes), \
                         keeping {} agent tokens",
                        payload.len(),
                        self.agent_tokens
                    ),
                }
                self.reset_agent_stream();
                self.agent_connected = true;
                self.publish_agent_connected();
                self.connect_agent().await?;
                self.flush_agent_queue().await?;
            }

            main_server::AGENT_DISCONNECTED => {
                // The error code is only logged; a short body still means
                // the agent has gone.
                match AgentDisconnected::decode(payload) {
                    Ok(msg) => info!("main: vdagent disconnected (error_code={})", msg.error_code),
                    Err(_) => info!("main: vdagent disconnected"),
                }
                self.agent_connected = false;
                self.publish_agent_connected();
                // A message the agent left half-sent must not be completed
                // by the next agent's data.
                self.reset_agent_stream();
                self.agent_caps_announced = false;
                self.guest_caps_received = false;
                self.guest_clipboard_selection = None;
                self.guest_crlf = false;
                // Drop reply bookkeeping tied to the previous agent
                // instance, so a stale entry in agent_request_send_ts
                // cannot match the next agent's REPLY and record a
                // multi-minute lag.
                self.agent_request_send_ts.clear();
                self.outstanding_agent_request_count = 0;
                // Queued messages were meant for the agent that just left.
                self.agent_queue.discard_unstarted();
                // Including, possibly, a resize: an agent that has gone
                // cannot apply one, and a discarded message is never
                // delivered, so leaving the request outstanding would
                // keep re-arming its deadline for the rest of the
                // session.
                if let Some(outstanding) = self.outstanding_resize.take() {
                    debug!(
                        "main: dropping the unjudged resize to {}x{}: \
                         the agent it was sent to has gone",
                        outstanding.width, outstanding.height
                    );
                    self.resize_outcome_deadline = None;
                }
                // Not connected, so this ends any starvation episode.
                self.note_agent_starvation();
            }

            main_server::AGENT_DATA => {
                // spice-server forwards guest agent data in AGENT_DATAs of
                // at most 2048 bytes, so one agent message (a clipboard
                // copy, typically) can span many of them, and only the
                // first carries its header. The reassembler buffers them
                // until the whole message is in; see `agent_stream`. A
                // handler error is a failed send, which ends the channel,
                // so any later items from the same push are moot.
                for item in self.agent_stream.push(payload) {
                    self.handle_agent_stream_item(item).await?;
                }
            }

            main_server::AGENT_TOKEN => {
                match AgentTokens::decode(payload) {
                    Ok(AgentTokens { num_tokens: tokens }) => {
                        self.agent_tokens = self.agent_tokens.saturating_add(tokens);
                    }
                    // A short AGENT_TOKEN counts as one token. The quirk
                    // predates the protocol crate's AgentTokens, and was
                    // kept when the parse moved there so that the move
                    // changed no behaviour.
                    Err(_) => {
                        self.agent_tokens = self.agent_tokens.saturating_add(1);
                        warn!("main: short AGENT_TOKEN payload ({} bytes)", payload.len());
                    }
                }

                self.flush_agent_queue().await?;

                self.maybe_send_announce_capabilities().await?;
            }

            unknown => {
                // Unknown opcode — log hex once per msg_type, silent on repeat.
                logging::log_unknown_once("main", unknown, payload);
                self.opcodes.note_unknown(unknown);
            }
        }

        Ok(())
    }

    /// Sync local state to the shared snapshot. Note that
    /// `keepalive_timeout_fired` is poked into the snapshot
    /// directly at the timeout site, not flushed here, since it
    /// is set once on a terminal path and then read by the
    /// disconnect-cause assembly.
    fn update_snapshot(&self) {
        let mut snap = self.snapshot.lock().expect("lock poisoned");
        snap.session_id = self.session_id;
        snap.bytes_in = self.bytes_in;
        snap.bytes_out = self.bytes_out;
        snap.last_recv_ts_secs = self.last_recv_ts_secs;
        snap.last_send_ts_secs = self.last_send_ts_secs;
        snap.ping_recv_count = self.ping_recv_count;
        snap.pong_send_count = self.pong_send_count;
        snap.last_ping_recv_ts_secs = self.last_ping_recv_ts_secs;
        snap.writer_dropped_count = self.capture_dropped_count;
        snap.channel_lists_refused = self.channel_lists_refused;
        snap.server_mouse_mode = self.server_mouse_mode;
        // The sink records the drop as an Instant (it has no session
        // clock); convert to session-relative seconds against the traffic
        // clock here.
        let drops = self.events.drop_stats();
        snap.events_dropped_count = drops.total;
        snap.events_dropped_by_kind = drops
            .by_kind
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        snap.last_event_drop_ts_secs = drops
            .since_last_drop
            .map(|ago| self.traffic.elapsed().saturating_sub(ago).as_secs_f64());
        // mm_time clock state. `now()` is informational —
        // computed at snapshot time so a bug report shows the
        // server's current millisecond counter.
        snap.mm_time_now = self.mm_clock.now();
        snap.mm_time_set_count = self.mm_clock.set_count();
        snap.last_mm_time_set_ts_secs = self.mm_clock.last_set_ts_secs();
        self.opcodes.publish_into(&mut *snap);
        snap.agent_request_count = self.agent_request_count;
        snap.agent_reply_count = self.agent_reply_count;
        snap.agent_reply_error_count = self.agent_reply_error_count;
        snap.last_agent_reply_ts_secs = self.last_agent_reply_ts_secs;
        snap.last_agent_reply_lag_us = self.last_agent_reply_lag_us;
        snap.recent_agent_reply_lag_us = self.recent_agent_reply_lag_us.clone();
        snap.outstanding_agent_request_count = self.outstanding_agent_request_count;
        snap.agent_tokens = self.agent_tokens;
        snap.queued_agent_message_count = self.agent_queue.len() as u32;
        snap.agent_starved_since_ts_secs = self.agent_starved_since_ts_secs;
        snap.agent_stall_count = self.agent_stall_count;
        snap.resize_requests_sent_count = self.resize_requests_sent_count;
        snap.resize_unapplied_count = self.resize_unapplied_count;
        snap.outstanding_resize = self.outstanding_resize.map(|r| OutstandingResizeSnapshot {
            width: r.width,
            height: r.height,
            sent_at_secs: r.sent_at_secs,
        });
    }

    async fn request_channels_list(&mut self) -> Result<()> {
        let msg = make_message(main_client::ATTACH_CHANNELS, &[]);
        self.send_with_log(main_client::ATTACH_CHANNELS, &msg).await
    }

    /// Publish the server's mouse mode to the frontends and wake the
    /// renderer to read it. Never blocks: unlike an event, this cannot be
    /// lost to a UI that has stopped draining the queue.
    fn publish_mouse_mode(&self, mode: u32) {
        self.state.publish_mouse_mode(mode);
        self.events.wake();
    }

    /// Publish `self.agent_connected` to the frontends, as
    /// `publish_mouse_mode` does for the mouse mode.
    fn publish_agent_connected(&self) {
        self.state.publish_agent_connected(self.agent_connected);
        self.events.wake();
    }

    /// Tell the frontends the session is over, as the read loop exits.
    ///
    /// Sent with `emit_terminal`, not `emit`, because this event must not be
    /// lost: the GUI's reconnect and disconnect snapshot run from it, and
    /// when main exits cleanly nothing else reaches the GUI (see
    /// `EventSink::emit_terminal`). A UI stall that outlasts the 5 s timeout
    /// and then recovers, as the three-minute one in test session 011 did
    /// (#430), must still deliver it.
    ///
    /// Blocking here cannot recreate K1. K1 was main stuck on a send while
    /// the session was alive, so it stopped answering PINGs and the server
    /// ended the session. Both callers have already given the session up
    /// (EOF, or no data for `keepalive_timeout`) and break straight after,
    /// so there is nothing left to answer. A dropped receiver (the GUI
    /// replacing its queue on reconnect, or exiting) ends the wait at once.
    ///
    /// The hazard left is a receiver that is alive but never drained, which
    /// would hold this task here. It is bounded by the per-connection cancel
    /// flag rather than by a deadline: `run_connection`'s cancel watcher
    /// aborts every channel task, main included, mid-wait. The GUI raises
    /// the flag in `reconnect`; headless raises it when its event loop stops
    /// and aborts the task after `CONNECTION_JOIN_GRACE`; web raises it at
    /// shutdown. Headless and web also drain this queue through a fan-out
    /// task into a broadcast bus, so it only fills if their runtime is
    /// starved. A GUI whose UI thread never drains again cannot act on this
    /// event however it is sent. A finite deadline would therefore add no
    /// safety in those cases, and would lose the event in the one that
    /// matters: a long stall that recovers.
    /// Report the end of the session, without the timeout `emit` has.
    /// After the server's `DISCONNECTING`, whatever ended the loop is
    /// reported as [`DisconnectReason::ServerAnnounced`]: the announcement
    /// itself may have been dropped, and the frontends must not take an
    /// end the server chose for a lost connection to retry.
    async fn emit_session_ended(&self, reason: DisconnectReason) {
        let reason = if self.server_announced_end {
            DisconnectReason::ServerAnnounced
        } else {
            reason
        };
        self.events
            .emit_terminal(ChannelEvent::Disconnected(ChannelType::Main, reason))
            .await;
    }

    /// Send `MOUSE_MODE_REQUEST(CLIENT)` when the server supports
    /// CLIENT (absolute) mode but is currently in another mode.
    /// Called from both the INIT handler at session start and the
    /// MOUSE_MODE handler so a guest reboot — which typically
    /// reverts the server to SERVER mode — can recover absolute
    /// positioning without a reconnect.
    ///
    /// Skips sending if a prior request is already outstanding
    /// (`mouse_mode_request_pending`). This caps outbound request
    /// volume at one per round-trip, so a flappy or hostile
    /// server toggling `current_mode` can't amplify its MOUSE_MODE
    /// messages into a storm of client-side requests.
    async fn maybe_request_client_mouse_mode(
        &mut self,
        supported_modes: u32,
        current_mode: u32,
    ) -> Result<()> {
        if !should_request_client_mouse_mode(supported_modes, current_mode) {
            return Ok(());
        }
        if self.mouse_mode_request_pending {
            debug!("main: client mouse mode request already pending; skipping");
            return Ok(());
        }
        info!("main: requesting client mouse mode");
        let mut mode_payload = Vec::with_capacity(MouseModeRequest::SIZE);
        MouseModeRequest {
            mode: MOUSE_MODE_CLIENT as u16,
        }
        .write(&mut mode_payload);
        let msg = make_message(main_client::MOUSE_MODE_REQUEST, &mode_payload);
        self.send_with_log(main_client::MOUSE_MODE_REQUEST, &msg)
            .await?;
        self.mouse_mode_request_pending = true;
        Ok(())
    }

    /// Take a display size from the frontend's queue. A requested size
    /// starts (or restarts) the debounce; a size the guest already has
    /// becomes the last one sent, superseding anything pending.
    fn note_display_size(&mut self, size: DisplaySize) {
        match size {
            DisplaySize::Requested(width, height) => {
                // Every frontend's size request passes through here.
                // The GUI and the control socket already refuse a side
                // over the largest surface ryll displays; web mode's
                // browser viewport and the RDP client's size do not,
                // and the agent would be asked for monitors that
                // cannot be displayed.
                if width > MAX_SURFACE_DIMENSION || height > MAX_SURFACE_DIMENSION {
                    warn!(
                        "main: ignoring display size request {}x{}: each side must be at most {}",
                        width, height, MAX_SURFACE_DIMENSION
                    );
                    return;
                }
                if self.last_sent_monitors_config == Some((width, height)) {
                    // Back to the size the agent already has: a
                    // different size still pending is superseded, not
                    // sent.
                    self.pending_monitors_config = None;
                    self.resize_debounce = None;
                    return;
                }
                self.pending_monitors_config = Some((width, height));
                self.resize_debounce =
                    Some(tokio::time::Instant::now() + std::time::Duration::from_millis(200));
            }
            DisplaySize::GuestHas(width, height) => {
                debug!("main: guest has {}x{}; nothing to send", width, height);
                self.last_sent_monitors_config = Some((width, height));
                self.pending_monitors_config = None;
                self.resize_debounce = None;
            }
        }
    }

    /// Start talking to a newly connected agent: grant it tokens,
    /// announce our capabilities, and send any display size asked for
    /// while there was no agent to send it to.
    async fn connect_agent(&mut self) -> Result<()> {
        self.send_agent_start().await?;
        self.maybe_send_announce_capabilities().await?;
        self.maybe_send_settled_monitors_config().await
    }

    async fn send_agent_start(&mut self) -> Result<()> {
        let mut payload = Vec::with_capacity(AgentTokens::SIZE);
        AgentTokens {
            num_tokens: u32::MAX,
        }
        .write(&mut payload);
        let msg = make_message(main_client::AGENT_START, &payload);
        self.send_with_log(main_client::AGENT_START, &msg).await
    }

    async fn maybe_send_announce_capabilities(&mut self) -> Result<()> {
        if !self.agent_connected || self.agent_caps_announced {
            return Ok(());
        }

        let mut payload = Vec::new();
        client_agent_capabilities().write(&mut payload);

        if self
            .send_agent_data_message(VD_AGENT_ANNOUNCE_CAPABILITIES, &payload)
            .await?
        {
            self.agent_caps_announced = true;
        }

        Ok(())
    }

    /// Send the pending display size if it has settled, that is, if no
    /// resize debounce is running. Called whenever the agent becomes
    /// able to take one: on connect, and when the guest announces its
    /// capabilities. The debounce arm sends a size that is still
    /// settling when it fires, so sending it here too would only send
    /// the middle of a drag.
    ///
    /// Without this, the debounce arm was the only sender, and it
    /// leaves a size it cannot send in `pending_monitors_config`: a
    /// resize asked for before the agent connected was never sent.
    async fn maybe_send_settled_monitors_config(&mut self) -> Result<()> {
        if self.resize_debounce.is_some() {
            return Ok(());
        }
        self.maybe_send_agent_monitors_config().await
    }

    /// Send `pending_monitors_config` if the agent can take it now,
    /// and clear it once it is queued. A size that cannot go yet stays
    /// pending; `maybe_send_settled_monitors_config` retries it.
    async fn maybe_send_agent_monitors_config(&mut self) -> Result<()> {
        let Some((width, height)) = self.pending_monitors_config else {
            debug!("main: monitors config: no pending config");
            return Ok(());
        };

        if !self.agent_connected {
            debug!("main: monitors config: agent not connected");
            return Ok(());
        }

        if !self.agent_caps_announced {
            debug!("main: monitors config: caps not announced yet");
            return Ok(());
        }

        if self.last_sent_monitors_config == Some((width, height)) {
            self.pending_monitors_config = None;
            return Ok(());
        }

        info!("main: sending monitors config: {}x{}", width, height);
        if self.send_agent_monitors_config(width, height).await? {
            self.last_sent_monitors_config = Some((width, height));
            self.pending_monitors_config = None;
            let surface_before = self.state.primary_surface_size().get();
            self.resize_requests_sent_count = self.resize_requests_sent_count.saturating_add(1);
            if surface_before.is_some_and(|s| (s.width, s.height) == (width, height)) {
                // The guest is already at that size, so there is
                // nothing for it to apply and no new surface to wait
                // for. Judging this would accuse every control client
                // that polls `resize` with the size it just read.
                debug!(
                    "main: resize to {}x{} is the size the guest is \
                     already at; nothing to judge",
                    width, height
                );
                self.outstanding_resize = None;
                self.resize_outcome_deadline = None;
            } else {
                // Start (or restart) the clock on the guest applying
                // it. A newer request supersedes an older one: the
                // user has moved on, and only the latest size is
                // still wanted.
                self.outstanding_resize = Some(OutstandingResize {
                    width,
                    height,
                    surface_before,
                    sent_at_secs: self.traffic.elapsed().as_secs_f64(),
                    // This message is the last of those still waiting,
                    // so it is out once the queue has delivered that
                    // many more.
                    deliver_target: self.agent_queue.delivered() + self.agent_queue.len() as u64,
                });
                self.resize_outcome_deadline =
                    Some(tokio::time::Instant::now() + RESIZE_OUTCOME_TIMEOUT);
            }
        } else {
            debug!("main: monitors config: agent send queue full");
        }

        Ok(())
    }

    /// Judge the outstanding resize now its deadline has passed.
    ///
    /// ryll does its half of a resize and then has no way to know the
    /// guest ignored it: the request is fire-and-forget, the agent
    /// sends no reply on a QXL guest, and from the user's side an
    /// unapplied resize is indistinguishable from a ryll bug (#485).
    /// So say so, once per request, naming the size and the usual
    /// cause.
    async fn check_resize_outcome(&mut self) {
        self.resize_outcome_deadline = None;
        let Some(outstanding) = self.outstanding_resize.take() else {
            return;
        };

        // Only the guest's own time counts. While the request is still
        // in ryll's agent queue, waiting for tokens the agent is not
        // returning, the guest has not been asked yet: give it another
        // interval rather than blaming spice-vdagent for a message
        // that never left. The starvation itself is reported
        // separately (`STUCK_AGENT_MESSAGE`), and a request discarded
        // with its agent is dropped at AGENT_DISCONNECTED rather than
        // waiting here forever.
        if self.agent_queue.delivered() < outstanding.deliver_target {
            debug!(
                "main: resize to {}x{} is still queued for the guest agent \
                 ({} messages waiting); not judging it yet",
                outstanding.width,
                outstanding.height,
                self.agent_queue.len()
            );
            self.outstanding_resize = Some(outstanding);
            self.resize_outcome_deadline =
                Some(tokio::time::Instant::now() + RESIZE_OUTCOME_TIMEOUT);
            return;
        }

        let now = self.state.primary_surface_size().get();
        let generation_before = outstanding.surface_before.map(|s| s.generation);
        if now.map(|s| s.generation) != generation_before {
            debug!(
                "main: resize to {}x{} applied: primary surface is now {:?}",
                outstanding.width,
                outstanding.height,
                now.map(|s| (s.width, s.height))
            );
            return;
        }

        self.resize_unapplied_count = self.resize_unapplied_count.saturating_add(1);
        warn!(
            "main: {} (requested {}x{} {:.1}s ago, primary surface still {:?})",
            RESIZE_UNAPPLIED_MESSAGE,
            outstanding.width,
            outstanding.height,
            secs_since(
                outstanding.sent_at_secs,
                self.traffic.elapsed().as_secs_f64()
            ),
            now.map(|s| (s.width, s.height))
        );
        let entry = NotificationEntry::new(
            NotifySeverity::Warn,
            NotificationSource::Internal,
            RESIZE_UNAPPLIED_MESSAGE.to_string(),
        );
        self.events.emit(ChannelEvent::Notification(entry)).await;
    }

    async fn send_agent_monitors_config(&mut self, width: u32, height: u32) -> Result<bool> {
        let config = agent_monitors_config(self.monitors, width, height);
        for (i, m) in config.monitors.iter().enumerate() {
            info!(
                "main: monitors config[{}]: {}x{} pos=({},{}) depth={}",
                i, m.width, m.height, m.x, m.y, m.depth
            );
        }
        info!(
            "main: agent monitors config: num_mon={}, flags={}",
            config.monitors.len(),
            config.flags
        );

        let mut payload = Vec::new();
        config.write(&mut payload);

        self.send_agent_data_message(VD_AGENT_MONITORS_CONFIG, &payload)
            .await
    }

    /// Queue a guest-agent message and send as much of it as the server's
    /// tokens allow; the rest follows from `flush_agent_queue` as
    /// `AGENT_TOKEN`s arrive. Returns `Ok(false)`, sending nothing, only
    /// when the queue is full, which means the agent has stopped reading.
    async fn send_agent_data_message(&mut self, ty: u32, payload: &[u8]) -> Result<bool> {
        if !self.agent_queue.push(agent_message(ty, payload)) {
            warn!(
                "main: agent message type={} dropped: {} messages already waiting for tokens",
                ty,
                self.agent_queue.len()
            );
            return Ok(false);
        }
        self.flush_agent_queue().await?;

        // Track send time for REPLY-eligible request types so we
        // can compute reply lag when VD_AGENT_REPLY arrives. This is
        // the time the message was queued; for these small messages
        // that is also when it went out, unless tokens ran short.
        //
        // Overwriting any prior entry for `ty` is intentional —
        // VD_AGENT_REPLY has no request id, only a request type,
        // so two sends in quick succession cannot be
        // distinguished individually. We measure lag against the
        // most recent send and accept that the in-flight earlier
        // REPLY (if any) will skip the lag-update branch when it
        // arrives (no matching map entry by then). The trade-off
        // surfaces as a "no matching send entry" debug log in
        // handle_agent_message.
        if REPLY_ELIGIBLE_AGENT_REQUEST_TYPES.contains(&ty) {
            self.agent_request_send_ts.insert(ty, Instant::now());
            self.agent_request_count = self.agent_request_count.saturating_add(1);
            self.outstanding_agent_request_count = self
                .outstanding_agent_request_count
                .saturating_add(1)
                .min(MAX_OUTSTANDING_AGENT_REQUESTS);
        }

        Ok(true)
    }

    /// Send queued agent chunks, one per token, until either runs out.
    async fn flush_agent_queue(&mut self) -> Result<()> {
        while self.agent_tokens > 0 {
            let Some(chunk) = self.agent_queue.next_chunk() else {
                break;
            };
            let msg = make_message(main_client::AGENT_DATA, &chunk);
            self.send_with_log(main_client::AGENT_DATA, &msg).await?;
            self.agent_tokens -= 1;
        }
        self.note_agent_starvation();
        Ok(())
    }

    /// Start or end a starvation episode to match the current token and
    /// queue state. Called wherever either can change.
    fn note_agent_starvation(&mut self) {
        let starved = agent_starved(
            self.agent_connected,
            self.agent_tokens,
            !self.agent_queue.is_empty(),
        );
        match (starved, self.agent_starved_since) {
            (true, None) => {
                self.agent_starved_since = Some(Instant::now());
                self.agent_starved_since_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
            }
            (false, Some(since)) => {
                if self.last_stuck_agent_notification_at.is_some() {
                    info!(
                        "main: guest agent accepting messages again after {:.1}s",
                        since.elapsed().as_secs_f64()
                    );
                }
                self.agent_starved_since = None;
                self.agent_starved_since_ts_secs = None;
                self.last_stuck_agent_notification_at = None;
            }
            _ => {}
        }
    }

    /// Forget any partly received guest agent message.
    fn reset_agent_stream(&mut self) {
        if !self.agent_stream.at_message_boundary() {
            debug!("main: dropping a partly received agent message");
        }
        self.agent_stream.reset();
    }

    async fn handle_agent_stream_item(&mut self, item: AgentStreamItem) -> Result<()> {
        match item {
            AgentStreamItem::Message(AgentMessage { header, payload }) => {
                debug!(
                    "main: agent message from guest: type={}, size={}",
                    header.message_type, header.size
                );
                self.handle_agent_message(header.message_type, &payload)
                    .await?;
            }
            AgentStreamItem::Oversized(header) => {
                warn_once!(
                    "main:agent_data:oversized",
                    "main: agent message from guest dropped: type={}, size={} is over the {}-byte limit",
                    header.message_type,
                    header.size,
                    self.agent_stream.max_message_size()
                );
            }
            AgentStreamItem::BadProtocol(header) => {
                warn_once!(
                    "main:agent_data:bad_protocol",
                    "main: agent data out of step (header protocol {}), skipping to the next AGENT_DATA",
                    header.protocol
                );
            }
        }
        Ok(())
    }

    async fn handle_agent_message(&mut self, agent_type: u32, payload: &[u8]) -> Result<()> {
        if !self.guest_caps_received {
            self.guest_caps_received = true;
            debug!("main: guest agent active");
        }
        match agent_type {
            VD_AGENT_CLIPBOARD_GRAB
            | VD_AGENT_CLIPBOARD
            | VD_AGENT_CLIPBOARD_REQUEST
            | VD_AGENT_CLIPBOARD_RELEASE => {
                let Some(has_selection) = self.guest_clipboard_selection else {
                    debug!(
                        "main: ignoring agent clipboard message type={} before the guest's \
                         capabilities",
                        agent_type
                    );
                    return Ok(());
                };
                // A message too short for its layout is malformed and
                // skipped.
                let msg = match GuestClipboard::decode(agent_type, payload, has_selection) {
                    Ok(msg) => msg,
                    Err(e) => {
                        debug!(
                            "main: agent clipboard message type={} malformed ({} bytes): {}",
                            agent_type,
                            payload.len(),
                            e
                        );
                        // A request whose type is missing is still answered
                        // NONE when its selection is readable, so the guest
                        // application asking for the paste is not left
                        // waiting. A release is exactly a selection header.
                        if agent_type == VD_AGENT_CLIPBOARD_REQUEST {
                            if let Ok(header) =
                                ClipboardRelease::decode_with(payload, has_selection)
                            {
                                self.send_clipboard_none(header.selection).await?;
                            }
                        }
                        return Ok(());
                    }
                };
                self.handle_guest_clipboard(msg).await?;
            }
            VD_AGENT_ANNOUNCE_CAPABILITIES => {
                self.guest_caps_received = true;
                // A body too short for even the request word announces
                // nothing, so the guest has no selection header.
                let caps = AnnounceCapabilities::decode(payload).ok();
                let has_selection = caps
                    .as_ref()
                    .is_some_and(|c| c.has_capability(VD_AGENT_CAP_CLIPBOARD_SELECTION));
                self.guest_clipboard_selection = Some(has_selection);
                self.guest_crlf = caps
                    .as_ref()
                    .is_some_and(|c| c.has_capability(VD_AGENT_CAP_GUEST_LINEEND_CRLF));
                debug!(
                    "main: received agent capabilities from guest (clipboard selection: {}, \
                     CRLF line endings: {})",
                    has_selection, self.guest_crlf
                );
                if caps.is_some_and(|c| c.request == 1) {
                    self.agent_caps_announced = false;
                    self.maybe_send_announce_capabilities().await?;
                }
                // spice-gtk sends its display configuration when the
                // guest's capabilities arrive; a size that could not go
                // at connect (our announce did not fit the queue) gets
                // another chance here.
                self.maybe_send_settled_monitors_config().await?;
            }
            VD_AGENT_REPLY => match VdAgentReply::decode(payload) {
                Ok(reply) => {
                    let reply_type = reply.reply_type;
                    debug!(
                        "main: VD_AGENT_REPLY type={} error={}",
                        reply_type, reply.error
                    );
                    self.agent_reply_count = self.agent_reply_count.saturating_add(1);
                    if !reply.is_success() {
                        self.agent_reply_error_count =
                            self.agent_reply_error_count.saturating_add(1);
                    }
                    self.last_agent_reply_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
                    // Correlate by request type to compute lag. Only
                    // decrement outstanding_agent_request_count when we
                    // find a matching send — a REPLY for a type we did
                    // NOT send (server bug, or our map was cleared on
                    // agent disconnect) would otherwise understate the
                    // outstanding count.
                    if let Some(sent) = self.agent_request_send_ts.remove(&reply_type) {
                        let lag_us = sent.elapsed().as_micros().try_into().unwrap_or(u32::MAX);
                        self.last_agent_reply_lag_us = Some(lag_us);
                        self.recent_agent_reply_lag_us.push_back(lag_us);
                        if self.recent_agent_reply_lag_us.len() > MAX_RECENT_AGENT_REPLIES {
                            self.recent_agent_reply_lag_us.pop_front();
                        }
                        self.outstanding_agent_request_count =
                            self.outstanding_agent_request_count.saturating_sub(1);
                    } else {
                        debug!(
                            "main: VD_AGENT_REPLY type={} has no matching send entry — \
                             skipping lag update and outstanding decrement",
                            reply_type
                        );
                    }
                }
                Err(_) => {
                    debug!(
                        "main: VD_AGENT_REPLY payload too short ({} bytes)",
                        payload.len()
                    );
                }
            },
            _ => {
                debug!("main: unhandled agent message type={}", agent_type);
            }
        }
        Ok(())
    }

    /// Handle a guest clipboard message.
    ///
    /// Only the CLIPBOARD selection is synced. A PRIMARY grab only means
    /// text was selected in the guest: requesting CLIPBOARD in reply gets
    /// an empty answer, and copying PRIMARY to the host would clobber the
    /// host clipboard on every selection. spice-gtk likewise forwards only
    /// CLIPBOARD to its legacy single-clipboard signals (`channel-main.c`).
    async fn handle_guest_clipboard(&mut self, msg: GuestClipboard) -> Result<()> {
        let agent_type = msg.agent_type();
        let selection = msg.selection();
        if agent_type == VD_AGENT_CLIPBOARD_REQUEST {
            info!("main: VD_AGENT_CLIPBOARD_REQUEST received");
        }
        if selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
            debug!(
                "main: ignoring guest clipboard message type={} for selection {}",
                agent_type, selection
            );
            if agent_type == VD_AGENT_CLIPBOARD_REQUEST {
                // We never grab other selections, so a request for one is
                // unexpected; answer NONE as spice-vdagent does for a
                // selection it does not own, so the requester stops waiting.
                self.send_clipboard_none(selection).await?;
            }
            return Ok(());
        }

        match msg {
            GuestClipboard::Grab(grab) => {
                if grab.offers(VD_AGENT_CLIPBOARD_UTF8_TEXT) {
                    debug!("main: guest clipboard grab, requesting data");
                    self.send_clipboard_request().await?;
                } else {
                    debug!("main: guest clipboard grab offers no UTF-8 text");
                }
            }
            GuestClipboard::Data(clipboard) => {
                if clipboard.clipboard_type != VD_AGENT_CLIPBOARD_UTF8_TEXT {
                    debug!("main: guest clipboard data is not UTF-8 text");
                    return Ok(());
                }
                if clipboard.data.is_empty() {
                    return Ok(());
                }
                let mut text = String::from_utf8_lossy(&clipboard.data).to_string();
                if self.guest_crlf {
                    text = crlf_to_lf(&text);
                }
                // Log byte count only — clipboard content may contain
                // passwords or sensitive data.
                info!("main: clipboard from guest ({} bytes)", text.len());
                if let Some(cb) = &self.clipboard {
                    match cb.set_text(&text) {
                        Ok(()) => debug!("main: host clipboard updated"),
                        Err(e) => {
                            debug!("main: clipboard set failed: {}", e);
                        }
                    }
                }
                // Record so poll_host_clipboard won't re-grab what we just set.
                // Storing the normalised hash makes the dedup
                // invariant under CRLF / LF and trailing-whitespace
                // munging during the host clipboard round trip.
                self.last_clipboard_hash = Some(hash_clipboard(&text));
            }
            GuestClipboard::Request(request) => {
                let text = if request.clipboard_type == VD_AGENT_CLIPBOARD_UTF8_TEXT {
                    debug!("main: clipboard request from guest");
                    self.read_host_clipboard_for_guest().await
                } else {
                    debug!("main: guest requested a clipboard type other than UTF-8 text");
                    None
                };
                match text {
                    Some(text) => {
                        // Log byte count only — clipboard content may contain
                        // passwords or sensitive data.
                        info!("main: clipboard to guest ({} bytes)", text.len());
                        self.send_clipboard_data(&text).await?;
                    }
                    // Answer anyway, so the guest application asking for the
                    // paste is not left waiting on a reply that never comes.
                    None => {
                        self.send_clipboard_none(selection).await?;
                    }
                }
            }
            GuestClipboard::Release(_) => {
                debug!("main: clipboard release from guest");
            }
        }
        Ok(())
    }

    /// Read the host clipboard to answer a guest request.
    ///
    /// Same spawn_blocking + timeout shape as poll_host_clipboard:
    /// cb.get_text() can hang macOS NSPasteboard when ryll is
    /// backgrounded.
    async fn read_host_clipboard_for_guest(&self) -> Option<String> {
        let cb = self.clipboard.as_ref()?.clone();
        match tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::task::spawn_blocking(move || cb.get_text()),
        )
        .await
        {
            Ok(Ok(opt)) => opt,
            Ok(Err(e)) => {
                warn!("main: clipboard request task panicked: {}", e);
                None
            }
            Err(_) => {
                warn!("main: clipboard request timed out (1 s), ignoring guest request");
                None
            }
        }
    }

    async fn poll_host_clipboard(&mut self) -> Result<()> {
        // arboard::Clipboard::get_text() is synchronous and on
        // macOS reaches into NSPasteboard. When the ryll process
        // is backgrounded / on a different virtual desktop /
        // App Nap'd, that call has been observed to block the
        // calling thread for many seconds at a time. Until
        // session-001f, this lived directly on main's tokio
        // worker — a single hung clipboard poll would wedge
        // main's `select!` loop, which on backgrounded macOS
        // sessions reproducibly silenced main at the same
        // ~7-minute mark across every K1 reproduction. Other
        // channels (on different workers) kept running, so the
        // server eventually tore the session down for client
        // unresponsiveness.
        //
        // Push the call to `spawn_blocking` so it runs on
        // tokio's blocking thread pool, then wrap in a
        // `tokio::time::timeout` so a genuinely-stuck
        // pasteboard query gives up rather than starving the
        // pool indefinitely. A timed-out poll is logged at
        // warn level and treated like an empty clipboard;
        // the next 500 ms tick retries.
        let cb = match self.clipboard.as_ref() {
            Some(c) => c.clone(),
            None => return Ok(()),
        };
        // Read before the text, so a write that lands in between bumps
        // it past what is recorded here and the next poll reads again.
        let generation = cb.generation();
        if generation.is_some() && generation == self.last_polled_clipboard_generation {
            return Ok(());
        }
        let text = match tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::task::spawn_blocking(move || cb.get_text()),
        )
        .await
        {
            Ok(Ok(text)) => {
                // Recorded only for a read that completed, so a timed
                // out or failed one is retried.
                self.last_polled_clipboard_generation = generation;
                match text {
                    Some(t) => t,
                    None => return Ok(()),
                }
            }
            Ok(Err(e)) => {
                warn!("main: clipboard poll task panicked: {}", e);
                return Ok(());
            }
            Err(_) => {
                warn!("main: clipboard poll timed out (1 s), skipping");
                return Ok(());
            }
        };

        if text.is_empty() {
            return Ok(());
        }

        let new_hash = hash_clipboard(&text);
        let changed = match self.last_clipboard_hash {
            Some(prev) => prev != new_hash,
            None => true,
        };

        if changed {
            // Log byte count only — clipboard content may contain
            // passwords or sensitive data.
            info!("main: host clipboard changed ({} bytes)", text.len());
            self.last_clipboard_hash = Some(new_hash);
            self.send_clipboard_grab().await?;
        }

        Ok(())
    }

    /// A clipboard message body for the negotiated layout, or `None` (and
    /// nothing should be sent) before the guest's capabilities arrive.
    fn clipboard_payload(&self, msg: &impl ClipboardWireType) -> Option<Vec<u8>> {
        let Some(has_selection) = self.guest_clipboard_selection else {
            debug!("main: clipboard message not sent: guest capabilities not yet received");
            return None;
        };
        let mut payload = Vec::new();
        msg.write_with(&mut payload, has_selection);
        Some(payload)
    }

    /// ryll does not announce `VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL`, so a
    /// grab carries no serial.
    async fn send_clipboard_grab(&mut self) -> Result<bool> {
        let Some(payload) = self.clipboard_payload(&ClipboardGrab {
            selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
            types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
        }) else {
            return Ok(false);
        };
        self.send_agent_data_message(VD_AGENT_CLIPBOARD_GRAB, &payload)
            .await
    }

    async fn send_clipboard_request(&mut self) -> Result<bool> {
        let Some(payload) = self.clipboard_payload(&ClipboardRequest {
            selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
            clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        }) else {
            return Ok(false);
        };
        self.send_agent_data_message(VD_AGENT_CLIPBOARD_REQUEST, &payload)
            .await
    }

    /// Send `text` to the guest in answer to its clipboard request. Text
    /// longer than [`MAX_CLIPBOARD_DATA_SIZE`] once its line endings are
    /// the guest's is answered with NONE instead, so the application
    /// asking for the paste is told rather than left waiting on a message
    /// the guest's agent would refuse. The host side caps what it accepts
    /// before conversion, and the GUI's host clipboard not at all, so
    /// this is the one place the size the guest sees can be checked.
    async fn send_clipboard_data(&mut self, text: &str) -> Result<bool> {
        let size = if self.guest_crlf {
            lf_to_crlf_len(text)
        } else {
            text.len()
        };
        if size > MAX_CLIPBOARD_DATA_SIZE {
            // Log byte counts only — clipboard content may contain
            // passwords or sensitive data.
            warn!(
                "main: clipboard not sent to the guest: {} bytes as the guest takes it, \
                 more than the {} one message can carry",
                size, MAX_CLIPBOARD_DATA_SIZE
            );
            return self
                .send_clipboard_none(VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD)
                .await;
        }
        let data = if self.guest_crlf {
            lf_to_crlf(text).into_bytes()
        } else {
            text.as_bytes().to_vec()
        };
        let Some(payload) = self.clipboard_payload(&Clipboard {
            selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
            clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
            data,
        }) else {
            return Ok(false);
        };
        self.send_agent_data_message(VD_AGENT_CLIPBOARD, &payload)
            .await
    }

    /// Tell the guest we have no data for `selection`: a `VDAgentClipboard`
    /// of type NONE, which spice-vdagent turns into a failed selection
    /// request for the waiting application, or ignores if none is waiting.
    async fn send_clipboard_none(&mut self, selection: u8) -> Result<bool> {
        let Some(payload) = self.clipboard_payload(&Clipboard {
            selection,
            clipboard_type: VD_AGENT_CLIPBOARD_NONE,
            data: Vec::new(),
        }) else {
            return Ok(false);
        };
        self.send_agent_data_message(VD_AGENT_CLIPBOARD, &payload)
            .await
    }

    async fn send_with_log(&mut self, msg_type: u16, data: &[u8]) -> Result<()> {
        let msg_name = message_names::main_client(msg_type);
        if self.log_config.verbose {
            let payload_size = data.len().saturating_sub(6) as u32;
            logging::log_message("sent", "main", msg_type, msg_name, payload_size);
        }
        self.traffic.record_sent("main", msg_type, msg_name, data);
        // Single send path, so this is the only send-count site.
        self.opcodes.record_send(msg_type);
        let result = self.send(data).await;
        self.update_snapshot();
        result
    }

    async fn send(&mut self, data: &[u8]) -> Result<()> {
        if let Some(ref c) = self.capture {
            if !c.packet_sent("main", data) {
                self.capture_dropped_count = self.capture_dropped_count.saturating_add(1);
            }
        }
        self.stream.write_all(data).await?;
        self.stream.flush().await?;
        self.bytes_out += data.len() as u64;
        self.last_send_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
        Ok(())
    }
}

#[cfg(any(test, feature = "harness"))]
impl crate::channels::test_support::HarnessDispatch for MainChannel {
    async fn harness_handle_message(
        &mut self,
        msg_type: u16,
        payload: &[u8],
    ) -> anyhow::Result<()> {
        self.handle_message(msg_type, payload).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::{
        agent_message, agent_monitors_config, agent_starved, client_agent_capabilities, crlf_to_lf,
        hash_clipboard, lf_to_crlf, lf_to_crlf_len, ping_interval_ms,
        should_request_client_mouse_mode, should_warn_agent_stalled, GuestClipboard,
        STUCK_AGENT_NOTIFY_INTERVAL, STUCK_AGENT_THRESHOLD, VD_AGENT_CLIPBOARD,
        VD_AGENT_CLIPBOARD_GRAB, VD_AGENT_CLIPBOARD_RELEASE, VD_AGENT_CLIPBOARD_REQUEST,
        VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, VD_AGENT_CLIPBOARD_UTF8_TEXT,
        VD_AGENT_MONITORS_CONFIG,
    };
    use shakenfist_spice_protocol::constants::vd_agent::{VD_AGENT_ERROR, VD_AGENT_SUCCESS};
    use shakenfist_spice_protocol::messages::vd_agent::VdAgentReply;
    use shakenfist_spice_protocol::messages::WireType;
    use shakenfist_spice_protocol::reader::LinkError;
    use shakenfist_spice_protocol::{MOUSE_MODE_CLIENT, MOUSE_MODE_SERVER};

    #[test]
    fn clipboard_line_endings_convert_as_spice_gtk_does() {
        assert_eq!(lf_to_crlf("a\nb\n"), "a\r\nb\r\n");
        assert_eq!(lf_to_crlf("a\r\nb"), "a\r\nb", "CRLF is not doubled");
        assert_eq!(lf_to_crlf("\n\n"), "\r\n\r\n");
        assert_eq!(lf_to_crlf("a\rb"), "a\rb");
        assert_eq!(lf_to_crlf("é\nü"), "é\r\nü");
        assert_eq!(crlf_to_lf("a\r\nb\r\n"), "a\nb\n");
        assert_eq!(crlf_to_lf("a\rb\nc"), "a\rb\nc", "a lone CR or LF is kept");
    }

    #[test]
    fn the_converted_length_is_known_before_converting() {
        for text in [
            "",
            "a",
            "\n",
            "\r\n",
            "\n\n",
            "a\nb\r\nc\rd\n",
            "é\nü\r\n",
            "\r",
            "\n\r",
        ] {
            assert_eq!(lf_to_crlf_len(text), lf_to_crlf(text).len(), "{text:?}");
        }
    }

    #[test]
    fn should_request_client_when_server_supports_it_but_is_in_server_mode() {
        // supported=3 (bitmask covering CLIENT), current=1 (SERVER):
        // this is the post-guest-reboot case the macbook report hit.
        assert!(should_request_client_mouse_mode(3, MOUSE_MODE_SERVER));
    }

    #[test]
    fn should_not_request_client_when_already_in_client_mode() {
        assert!(!should_request_client_mouse_mode(3, MOUSE_MODE_CLIENT));
    }

    #[test]
    fn should_not_request_client_when_server_does_not_support_it() {
        // supported=1 (SERVER only); no point asking for something
        // the server can't do.
        assert!(!should_request_client_mouse_mode(
            MOUSE_MODE_SERVER,
            MOUSE_MODE_SERVER
        ));
    }

    #[test]
    fn clipboard_hash_invariant_under_crlf_lf() {
        // Round-tripping through Windows or some Wayland
        // compositors can flip LF to CRLF (or back). The dedup
        // hash must collapse those forms so the echo guard does
        // not fire on a no-op round trip.
        assert_eq!(hash_clipboard("foo\nbar"), hash_clipboard("foo\r\nbar"));
        assert_eq!(hash_clipboard("a\nb\nc"), hash_clipboard("a\r\nb\r\nc"));
        assert_eq!(hash_clipboard("only\rcr"), hash_clipboard("only\ncr"));
    }

    #[test]
    fn clipboard_hash_invariant_under_trailing_whitespace() {
        // Trailing whitespace likewise gets trimmed or appended
        // inconsistently across clipboard providers.
        assert_eq!(hash_clipboard("foo"), hash_clipboard("foo\n"));
        assert_eq!(hash_clipboard("foo"), hash_clipboard("foo  "));
        assert_eq!(hash_clipboard("foo"), hash_clipboard("foo\r\n"));
    }

    #[test]
    fn clipboard_hash_distinguishes_different_content() {
        // Sanity check: the dedup must still notice when the
        // user actually copies something different.
        assert_ne!(hash_clipboard("foo"), hash_clipboard("bar"));
        assert_ne!(hash_clipboard("foo\nbar"), hash_clipboard("foo\nbaz"));
    }

    // ── VD_AGENT_REPLY success decision ─────────────────────

    #[test]
    fn vd_agent_reply_success_is_one() {
        // type=2 (MONITORS_CONFIG), error=VD_AGENT_SUCCESS (1).
        let mut payload = vec![0x02, 0x00, 0x00, 0x00];
        payload.extend_from_slice(&VD_AGENT_SUCCESS.to_le_bytes());
        let reply = VdAgentReply::decode(&payload).unwrap();
        assert_eq!(reply.reply_type, 2);
        assert!(reply.is_success());
    }

    #[test]
    fn vd_agent_reply_non_success_values_are_failures() {
        // VD_AGENT_ERROR (2), zero (not success), and arbitrary values.
        for error in [VD_AGENT_ERROR, 0, 42, u32::MAX] {
            let mut payload = vec![0x02, 0x00, 0x00, 0x00];
            payload.extend_from_slice(&error.to_le_bytes());
            let reply = VdAgentReply::decode(&payload).unwrap();
            assert!(!reply.is_success(), "error={error} must be a failure");
        }
    }

    #[test]
    fn vd_agent_reply_rejects_short_payload() {
        // 7 bytes — one short of the required 8.
        let payload = [0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00];
        assert!(VdAgentReply::decode(&payload).is_err());
        assert!(VdAgentReply::decode(&[]).is_err());
    }

    #[test]
    fn ping_interval_ms_needs_a_previous_ping() {
        assert_eq!(ping_interval_ms(None, Instant::now()), None);
    }

    #[test]
    fn ping_interval_ms_reports_the_gap_in_milliseconds() {
        let last = Instant::now();
        let now = last + std::time::Duration::from_millis(250);
        assert_eq!(ping_interval_ms(Some(last), now), Some(250.0));
    }

    #[test]
    fn ping_interval_ms_survives_a_days_long_gap() {
        // A suspended laptop can resume with an enormous gap; the f32
        // cast must still yield a finite, roughly correct number rather
        // than an infinity that would flatten the sparkline.
        let last = Instant::now();
        let now = last + std::time::Duration::from_secs(86_400);
        let sample = ping_interval_ms(Some(last), now).expect("previous ping present");
        assert!(sample.is_finite());
        assert!((sample - 86_400_000.0).abs() < 1.0, "sample was {}", sample);
    }

    #[test]
    fn client_agent_capabilities_are_the_bytes_ryll_sends() {
        // request=1, then one word: MOUSE_STATE, MONITORS_CONFIG, REPLY,
        // CLIPBOARD_BY_DEMAND and CLIPBOARD_SELECTION (bits 0-2, 5, 6).
        let mut payload = Vec::new();
        client_agent_capabilities().write(&mut payload);
        assert_eq!(payload, vec![1, 0, 0, 0, 0x67, 0, 0, 0]);
    }

    fn monitors_config_bytes(monitors: u8, width: u32, height: u32) -> Vec<u8> {
        let mut payload = Vec::new();
        agent_monitors_config(monitors, width, height).write(&mut payload);
        payload
    }

    // These bytes are what ryll sent before the protocol crate had a
    // MONITORS_CONFIG writer; the writer was checked against that builder
    // over these cases before it was removed.
    #[test]
    fn agent_monitors_config_is_the_bytes_ryll_sends() {
        // No monitor count yet: one 1024x768x32 monitor, no flags.
        #[rustfmt::skip]
        let one = vec![
            1, 0, 0, 0,  // num_of_monitors
            0, 0, 0, 0,  // flags
            0x00, 0x03, 0, 0,  // height 768
            0x00, 0x04, 0, 0,  // width 1024
            32, 0, 0, 0,  // depth
            0, 0, 0, 0,  // x
            0, 0, 0, 0,  // y
        ];
        assert_eq!(monitors_config_bytes(0, 1024, 768), one);
        assert_eq!(monitors_config_bytes(1, 1024, 768), one);

        // Two monitors side by side, with USE_POS.
        #[rustfmt::skip]
        let two = vec![
            2, 0, 0, 0,
            1, 0, 0, 0,
            0x38, 0x04, 0, 0,  0x80, 0x07, 0, 0,  32, 0, 0, 0,  0, 0, 0, 0,  0, 0, 0, 0,
            0x38, 0x04, 0, 0,  0x80, 0x07, 0, 0,  32, 0, 0, 0,  0x80, 0x07, 0, 0,  0, 0, 0, 0,
        ];
        assert_eq!(monitors_config_bytes(2, 1920, 1080), two);
    }

    #[test]
    fn agent_monitors_config_positions_cannot_overflow() {
        // note_display_size refuses widths like this, but the position
        // arithmetic must not depend on that: u32::MAX * 254 overflows
        // u32, which used to panic a debug build and wrap in release.
        let config = agent_monitors_config(255, u32::MAX, 1);
        assert_eq!(config.monitors.len(), 255);
        assert_eq!(config.monitors[1].x, i32::MAX);
        assert_eq!(config.monitors[254].x, i32::MAX);

        // At the largest size note_display_size admits, every position
        // is exact.
        let config = agent_monitors_config(255, crate::display::MAX_SURFACE_DIMENSION, 1);
        assert_eq!(
            config.monitors[254].x,
            (crate::display::MAX_SURFACE_DIMENSION * 254) as i32
        );
    }

    #[test]
    fn agent_message_prefixes_the_vd_agent_header() {
        assert_eq!(
            agent_message(VD_AGENT_MONITORS_CONFIG, &[0xaa, 0xbb]),
            vec![
                1, 0, 0, 0, // protocol
                2, 0, 0, 0, // type
                0, 0, 0, 0, 0, 0, 0, 0, // opaque
                2, 0, 0, 0, // size
                0xaa, 0xbb,
            ]
        );
    }

    #[test]
    fn guest_clipboard_dispatches_on_the_agent_type() {
        // A PRIMARY grab offering UTF-8 text, as in sessions 013 and 014.
        let body = [0x01, 0, 0, 0, 0x01, 0, 0, 0];
        for ty in [
            VD_AGENT_CLIPBOARD_GRAB,
            VD_AGENT_CLIPBOARD,
            VD_AGENT_CLIPBOARD_REQUEST,
            VD_AGENT_CLIPBOARD_RELEASE,
        ] {
            let msg = GuestClipboard::decode(ty, &body, true).unwrap();
            assert_eq!(msg.agent_type(), ty);
            assert_eq!(msg.selection(), 1);
        }
        // Without the cap, the same bytes are a CLIPBOARD-selection grab of
        // two types.
        let GuestClipboard::Grab(grab) =
            GuestClipboard::decode(VD_AGENT_CLIPBOARD_GRAB, &body, false).unwrap()
        else {
            panic!("a grab decodes as a grab");
        };
        assert_eq!(grab.selection, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD);
        assert!(grab.offers(VD_AGENT_CLIPBOARD_UTF8_TEXT));
        assert!(GuestClipboard::decode(VD_AGENT_CLIPBOARD, &body[..3], true).is_err());
        assert_eq!(
            GuestClipboard::decode(VD_AGENT_MONITORS_CONFIG, &body, true).err(),
            Some(LinkError::Unsupported {
                what: "non-clipboard agent message type",
            })
        );
    }

    #[test]
    fn agent_starved_needs_connection_zero_tokens_and_a_queue() {
        assert!(agent_starved(true, 0, true));
        // Tokens in hand: the queue drains on the next flush.
        assert!(!agent_starved(true, 1, true));
        // Nothing waiting: zero tokens holds nothing up.
        assert!(!agent_starved(true, 0, false));
        // No agent: the server discards client data, so its tokens say
        // nothing about a guest that is not there.
        assert!(!agent_starved(false, 0, true));
    }

    #[test]
    fn stall_warning_waits_for_the_threshold() {
        let since = Instant::now();
        assert!(!should_warn_agent_stalled(None, None, since));
        assert!(!should_warn_agent_stalled(Some(since), None, since));
        let almost = since + STUCK_AGENT_THRESHOLD - std::time::Duration::from_millis(1);
        assert!(!should_warn_agent_stalled(Some(since), None, almost));
        assert!(should_warn_agent_stalled(
            Some(since),
            None,
            since + STUCK_AGENT_THRESHOLD
        ));
    }

    #[test]
    fn stall_warning_repeats_at_the_notify_interval() {
        let since = Instant::now();
        let first = since + STUCK_AGENT_THRESHOLD;
        assert!(!should_warn_agent_stalled(
            Some(since),
            Some(first),
            first + STUCK_AGENT_NOTIFY_INTERVAL - std::time::Duration::from_millis(1)
        ));
        assert!(should_warn_agent_stalled(
            Some(since),
            Some(first),
            first + STUCK_AGENT_NOTIFY_INTERVAL
        ));
    }

    #[test]
    fn stall_repeats_fall_inside_the_notification_dedup_window() {
        // ryll's NotificationStore folds an identical entry only if it
        // arrives within NOTIFICATION_DEDUP_WINDOW (30 s) of the last one.
        // Repeats further apart would list a long stall once per repeat.
        assert!(STUCK_AGENT_NOTIFY_INTERVAL < std::time::Duration::from_secs(30));
    }

    /// Tests that drive a `MainChannel` over a loopback socket: the
    /// failure policy for malformed messages, and the exact bytes the
    /// senders put on the wire.
    mod channel {
        use super::super::*;
        use crate::channels::test_support::{loopback, NullTraffic, TestChannelPeers};
        use shakenfist_spice_protocol::constants::vd_agent::{
            VD_AGENT_CLIPBOARD_SELECTION_PRIMARY, VD_AGENT_MAX_DATA_SIZE,
        };
        use shakenfist_spice_protocol::messages::ChannelEntry;
        use shakenfist_spice_protocol::MOUSE_MODE_SERVER;
        use tokio::io::AsyncWriteExt;

        async fn test_main_channel() -> (MainChannel, TestChannelPeers) {
            test_main_channel_with_clipboard(None).await
        }

        async fn test_main_channel_with_clipboard(
            clipboard: Option<Arc<dyn ClipboardBackend>>,
        ) -> (MainChannel, TestChannelPeers) {
            let (channel, peers, _monitors_tx) = test_main_channel_full(clipboard).await;
            (channel, peers)
        }

        /// A channel, the peers kept alive alongside it, and the sender
        /// for its display-size queue.
        async fn test_main_channel_full(
            clipboard: Option<Arc<dyn ClipboardBackend>>,
        ) -> (MainChannel, TestChannelPeers, mpsc::Sender<DisplaySize>) {
            let (stream, events, peers) = loopback().await;
            let (monitors_tx, monitors_rx) = mpsc::channel(1);
            let (init_tx, _init_rx) = oneshot::channel();
            let (channels_tx, _channels_rx) = oneshot::channel();
            let channel = MainChannel::new(
                stream,
                events,
                SessionState::new(),
                None,
                Arc::new(ByteCounter::new()),
                Arc::new(NullTraffic::new()),
                Arc::new(Mutex::new(MainSnapshot::default())),
                monitors_rx,
                1,
                LogConfig::default(),
                clipboard,
                init_tx,
                channels_tx,
                Arc::new(MmClock::new()),
            );
            (channel, peers, monitors_tx)
        }

        #[tokio::test]
        async fn short_init_ends_the_channel() {
            let (mut channel, _peers) = test_main_channel().await;
            assert!(channel
                .handle_message(main_server::INIT, &[0; MainInit::SIZE - 1])
                .await
                .is_err());
        }

        /// A main INIT in server mouse mode with no agent, so that
        /// handling it sends nothing but what the test is looking for.
        fn init_bytes() -> Vec<u8> {
            let mut payload = Vec::new();
            MainInit {
                session_id: 7,
                display_channels_hint: 1,
                supported_mouse_modes: MOUSE_MODE_SERVER,
                current_mouse_mode: MOUSE_MODE_SERVER,
                agent_connected: 0,
                agent_tokens: 0,
                multi_media_time: 0,
                ram_hint: 0,
            }
            .write(&mut payload);
            payload
        }

        const ATTACH_CHANNELS_BYTES: [u8; 6] = [
            104, 0, // SPICE_MSGC_MAIN_ATTACH_CHANNELS
            0, 0, 0, 0, // size
        ];

        // A server that sends no PING after INIT, as andris did, must
        // still be asked for its channel list (#502).
        #[tokio::test]
        async fn init_asks_for_the_channel_list_without_waiting_for_a_ping() {
            let (mut channel, mut peers) = test_main_channel().await;
            channel
                .handle_message(main_server::INIT, &init_bytes())
                .await
                .expect("INIT");
            assert_eq!(peers.read_sent(6).await, ATTACH_CHANNELS_BYTES);
        }

        // A frontend that has stopped draining events holds up the INIT
        // handler's emit. The request for the channel list must already
        // be on the wire by then, or the stall eats the session's
        // deadline for the list and is reported as the server's fault.
        #[tokio::test]
        async fn a_stalled_frontend_does_not_hold_up_the_channel_list_request() {
            let (mut channel, mut peers) = test_main_channel().await;
            while channel
                .events
                .tx
                .try_send(ChannelEvent::DisplayMark {
                    produced_at_secs: 0.0,
                })
                .is_ok()
            {}
            let init = init_bytes();
            let handler = channel.handle_message(main_server::INIT, &init);
            tokio::pin!(handler);
            let sent = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::select! {
                    sent = peers.read_sent(6) => sent,
                    _ = &mut handler => panic!("INIT was handled although no event could be queued"),
                }
            })
            .await
            .expect("ATTACH_CHANNELS was sent while the event queue was full");
            assert_eq!(sent, ATTACH_CHANNELS_BYTES);
        }

        // Neither a repeated INIT nor spice-server's network-test PINGs
        // ask a second time. The mouse-mode request sent last is a
        // marker: had either sent ATTACH_CHANNELS again, its bytes would
        // be read here instead.
        #[tokio::test]
        async fn the_channel_list_is_asked_for_once() {
            let (mut channel, mut peers) = test_main_channel().await;
            channel
                .handle_message(main_server::INIT, &init_bytes())
                .await
                .expect("INIT");
            assert_eq!(peers.read_sent(6).await, ATTACH_CHANNELS_BYTES);
            channel
                .handle_message(main_server::INIT, &init_bytes())
                .await
                .expect("second INIT");
            let mut ping = Vec::new();
            Ping {
                id: 1,
                timestamp: 2,
                padding_len: 0,
            }
            .write(&mut ping);
            channel
                .handle_message(main_server::PING, &ping)
                .await
                .expect("PING");
            let pong = peers.read_sent(6 + Ping::SIZE).await;
            assert_eq!(&pong[..2], &[3, 0], "SPICE_MSGC_PONG");
            channel
                .maybe_request_client_mouse_mode(
                    MOUSE_MODE_SERVER | MOUSE_MODE_CLIENT,
                    MOUSE_MODE_SERVER,
                )
                .await
                .expect("send");
            assert_eq!(&peers.read_sent(2).await, &[105, 0], "MOUSE_MODE_REQUEST");
        }

        /// A CHANNELS_LIST of `n` display entries with distinct ids —
        /// the shape a multi-head guest sends, at whatever length the
        /// caller asks for.
        fn channels_list_bytes(n: usize) -> Vec<u8> {
            let mut payload = Vec::new();
            ChannelsList {
                channels: (0..n)
                    .map(|i| ChannelEntry {
                        channel_type: ChannelType::Display as u8,
                        channel_id: (i % 256) as u8,
                    })
                    .collect(),
            }
            .write(&mut payload);
            payload
        }

        /// Every `ChannelEvent` the channel has queued, drained.
        fn queued_events(peers: &mut TestChannelPeers) -> Vec<ChannelEvent> {
            let mut events = Vec::new();
            while let Ok(event) = peers.events.try_recv() {
                events.push(event);
            }
            events
        }

        /// The parse bound leaves about 32,000 entries in a 64 KiB
        /// message, each of which the session would turn into a
        /// connection and a task. The refusal has to land before the
        /// orchestrator signal and the `ChannelsAvailable` event, since
        /// both hand the list to whatever does that.
        #[tokio::test]
        async fn an_over_long_channel_list_is_refused_before_it_is_handed_on() {
            let (mut channel, mut peers) = test_main_channel().await;
            let (channels_tx, mut channels_rx) = oneshot::channel();
            channel.channels_avail_signal = Some(channels_tx);

            channel
                .handle_message(
                    main_server::CHANNELS_LIST,
                    &channels_list_bytes(ChannelsList::MAX_CHANNEL_ENTRIES + 1),
                )
                .await
                .expect("an over-long CHANNELS_LIST is refused, not fatal");

            assert_eq!(channel.channel_lists_refused, 1);
            channel.update_snapshot();
            assert_eq!(
                channel
                    .snapshot
                    .lock()
                    .expect("lock poisoned")
                    .channel_lists_refused,
                1
            );
            assert_eq!(
                channels_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty),
                "the refused list reached the session orchestrator"
            );
            assert!(
                channel.channels_avail_signal.is_some(),
                "the orchestrator signal was spent on a refused list"
            );
            let events = queued_events(&mut peers);
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, ChannelEvent::ChannelsAvailable(_))),
                "the refused list reached the frontend: {events:?}"
            );
        }

        #[tokio::test]
        async fn a_channel_list_at_the_cap_is_handed_on() {
            let (mut channel, mut peers) = test_main_channel().await;
            let (channels_tx, mut channels_rx) = oneshot::channel();
            channel.channels_avail_signal = Some(channels_tx);

            channel
                .handle_message(
                    main_server::CHANNELS_LIST,
                    &channels_list_bytes(ChannelsList::MAX_CHANNEL_ENTRIES),
                )
                .await
                .expect("CHANNELS_LIST");

            assert_eq!(channel.channel_lists_refused, 0);
            assert_eq!(
                channels_rx
                    .try_recv()
                    .expect("the orchestrator was signalled")
                    .len(),
                ChannelsList::MAX_CHANNEL_ENTRIES
            );
            let events = queued_events(&mut peers);
            assert!(
                events.iter().any(|e| matches!(
                    e,
                    ChannelEvent::ChannelsAvailable(channels)
                        if channels.len() == ChannelsList::MAX_CHANNEL_ENTRIES
                )),
                "the list did not reach the frontend: {events:?}"
            );
        }

        #[tokio::test]
        async fn short_mouse_mode_is_skipped() {
            let (mut channel, _peers) = test_main_channel().await;
            channel
                .handle_message(main_server::MOUSE_MODE, &[3, 0, 1])
                .await
                .expect("a short MOUSE_MODE is skipped");
            assert_eq!(channel.server_mouse_mode, None);
            assert!(!channel.mouse_mode_request_pending);
        }

        #[tokio::test]
        async fn short_agent_token_adds_exactly_one_token() {
            let (mut channel, _peers) = test_main_channel().await;
            channel.agent_tokens = 5;
            channel
                .handle_message(main_server::AGENT_TOKEN, &[9, 0, 0])
                .await
                .expect("a short AGENT_TOKEN is no error");
            assert_eq!(channel.agent_tokens, 6);
            channel
                .handle_message(main_server::AGENT_TOKEN, &9u32.to_le_bytes())
                .await
                .expect("AGENT_TOKEN");
            assert_eq!(channel.agent_tokens, 15);
        }

        #[tokio::test]
        async fn short_agent_connected_tokens_keeps_the_old_count() {
            let (mut channel, _peers) = test_main_channel().await;
            // Already announced, so connecting spends no tokens on it.
            channel.agent_caps_announced = true;
            channel.agent_tokens = 5;
            channel
                .handle_message(main_server::AGENT_CONNECTED_TOKENS, &[9, 0, 0])
                .await
                .expect("a short AGENT_CONNECTED_TOKENS is no error");
            assert_eq!(channel.agent_tokens, 5);
            assert!(channel.agent_connected);
            channel
                .handle_message(main_server::AGENT_CONNECTED_TOKENS, &9u32.to_le_bytes())
                .await
                .expect("AGENT_CONNECTED_TOKENS");
            assert_eq!(channel.agent_tokens, 9);
        }

        #[tokio::test]
        async fn mouse_mode_request_bytes() {
            let (mut channel, mut peers) = test_main_channel().await;
            channel
                .maybe_request_client_mouse_mode(
                    MOUSE_MODE_SERVER | MOUSE_MODE_CLIENT,
                    MOUSE_MODE_SERVER,
                )
                .await
                .expect("send");
            assert!(channel.mouse_mode_request_pending);
            assert_eq!(
                peers.read_sent(8).await,
                [
                    105, 0, // SPICE_MSGC_MAIN_MOUSE_MODE_REQUEST
                    2, 0, 0, 0, // size
                    2, 0, // mode: SPICE_MOUSE_MODE_CLIENT
                ]
            );
        }

        /// A channel whose agent is connected with tokens to spare, so
        /// a monitors config it is given goes out.
        async fn resize_channel() -> (MainChannel, TestChannelPeers) {
            let (mut channel, peers) = test_main_channel().await;
            channel.agent_connected = true;
            channel.agent_caps_announced = true;
            channel.agent_tokens = 10;
            (channel, peers)
        }

        /// Send `width` x `height` to the agent now, skipping the
        /// debounce the run loop would wait out.
        async fn send_resize(channel: &mut MainChannel, width: u32, height: u32) {
            channel.note_display_size(DisplaySize::Requested(width, height));
            channel.resize_debounce = None;
            channel
                .maybe_send_agent_monitors_config()
                .await
                .expect("the monitors config goes out");
        }

        /// The messages of every `Notification` the channel emitted.
        fn notifications(peers: &mut TestChannelPeers) -> Vec<String> {
            let mut out = Vec::new();
            while let Ok(event) = peers.events.try_recv() {
                if let ChannelEvent::Notification(entry) = event {
                    out.push(entry.message);
                }
            }
            out
        }

        // ryll does its half of a resize and cannot tell that the guest
        // ignored it: the request is fire-and-forget and a QXL guest's
        // agent never replies. From the user's side that is
        // indistinguishable from a ryll bug, so say so (#485).
        #[tokio::test]
        async fn a_resize_the_guest_never_applies_is_reported() {
            let (mut channel, mut peers) = resize_channel().await;
            send_resize(&mut channel, 1992, 1256).await;
            assert_eq!(channel.resize_requests_sent_count, 1);

            // A bug report taken while the request is outstanding says
            // what was asked for.
            channel.update_snapshot();
            let outstanding = channel
                .snapshot
                .lock()
                .expect("snapshot")
                .outstanding_resize
                .expect("the request should be in the snapshot");
            assert_eq!((outstanding.width, outstanding.height), (1992, 1256));

            // The guest does nothing: no new primary surface arrives.
            channel.check_resize_outcome().await;

            assert_eq!(channel.resize_unapplied_count, 1);
            let messages = notifications(&mut peers);
            assert_eq!(messages.len(), 1, "expected one notification: {messages:?}");
            // The same text for every size, so the notification store
            // folds a run of them into one entry. The size is in the
            // log line.
            assert_eq!(messages[0], RESIZE_UNAPPLIED_MESSAGE);
            assert!(
                !messages[0].contains("1992"),
                "a size in the text stops repeats folding: {}",
                messages[0]
            );
            assert!(
                messages[0].contains("spice-vdagent"),
                "the notification should name the usual cause: {}",
                messages[0]
            );

            channel.update_snapshot();
            assert!(
                channel
                    .snapshot
                    .lock()
                    .expect("snapshot")
                    .outstanding_resize
                    .is_none(),
                "the request should be judged and cleared"
            );
        }

        // A guest that acts on the request creates a new primary
        // surface. Its size need not be the one asked for -- a driver
        // pads, a desktop rounds -- so any change counts.
        #[tokio::test]
        async fn a_resize_the_guest_applies_is_not_reported() {
            let (mut channel, mut peers) = resize_channel().await;
            send_resize(&mut channel, 1992, 1256).await;
            channel.state.primary_surface_size().publish(1992, 1272);

            channel.check_resize_outcome().await;

            assert_eq!(channel.resize_unapplied_count, 0);
            assert_eq!(
                notifications(&mut peers),
                Vec::<String>::new(),
                "a guest that resized should not be complained about"
            );
        }

        // Each request is judged against the surface as it was when
        // that request went out, so a resize into a size the guest
        // already had before an earlier one is still noticed.
        #[tokio::test]
        async fn a_later_resize_is_judged_against_its_own_starting_point() {
            let (mut channel, mut peers) = resize_channel().await;
            send_resize(&mut channel, 1992, 1256).await;
            channel.state.primary_surface_size().publish(1992, 1256);
            channel.check_resize_outcome().await;
            assert_eq!(channel.resize_unapplied_count, 0);

            send_resize(&mut channel, 1800, 856).await;
            let judged = channel.outstanding_resize.map(|r| (r.width, r.height));
            assert_eq!(
                judged,
                Some((1800, 856)),
                "the second request is the one judged"
            );
            channel.check_resize_outcome().await;

            assert_eq!(channel.resize_unapplied_count, 1);
            let messages = notifications(&mut peers);
            assert_eq!(messages, [RESIZE_UNAPPLIED_MESSAGE]);
        }

        // The clock measures the guest's time, not ryll's. A
        // token-starved agent leaves the request in ryll's own queue,
        // where the guest has never been offered it, so the deadline
        // waits instead of telling the operator to check
        // spice-vdagent.
        #[tokio::test]
        async fn a_resize_still_queued_in_ryll_is_not_blamed_on_the_guest() {
            let (mut channel, mut peers) = resize_channel().await;
            // No tokens: the monitors config is queued and nothing goes
            // out, which is what `send_agent_monitors_config` reports
            // success for.
            channel.agent_tokens = 0;
            send_resize(&mut channel, 1992, 1256).await;
            assert_eq!(channel.agent_queue.len(), 1);

            channel.check_resize_outcome().await;

            assert_eq!(channel.resize_unapplied_count, 0);
            assert_eq!(
                notifications(&mut peers),
                Vec::<String>::new(),
                "the guest has not been asked yet"
            );
            assert!(
                channel.outstanding_resize.is_some(),
                "the request should still be waiting to be judged"
            );
            assert!(
                channel.resize_outcome_deadline.is_some(),
                "the deadline should have been re-armed"
            );

            // Tokens come back, the request goes out, and the guest
            // still does nothing: now it is the guest's silence.
            channel.agent_tokens = 10;
            channel
                .flush_agent_queue()
                .await
                .expect("the queued config goes out");
            channel.check_resize_outcome().await;

            assert_eq!(channel.resize_unapplied_count, 1);
            let messages = notifications(&mut peers);
            assert_eq!(messages, [RESIZE_UNAPPLIED_MESSAGE]);
        }

        // An agent that has gone cannot apply a resize, and the
        // message queued for it was discarded with it, so the request
        // can never be judged: drop it rather than re-arming its
        // deadline for the rest of the session.
        #[tokio::test]
        async fn a_resize_is_abandoned_when_the_agent_disconnects() {
            let (mut channel, mut peers) = resize_channel().await;
            channel.agent_tokens = 0;
            send_resize(&mut channel, 1992, 1256).await;
            assert!(channel.outstanding_resize.is_some());

            channel
                .handle_message(main_server::AGENT_DISCONNECTED, &[0, 0, 0, 0])
                .await
                .expect("the disconnect is handled");

            assert!(
                channel.outstanding_resize.is_none(),
                "the request should have been dropped with its agent"
            );
            assert!(channel.resize_outcome_deadline.is_none());

            // And a deadline that fires anyway judges nothing.
            channel.check_resize_outcome().await;
            assert_eq!(channel.resize_unapplied_count, 0);
            assert_eq!(notifications(&mut peers), Vec::<String>::new());
        }

        // A control client that polls `resize` with the size it just
        // read from `status` asks for a size the guest is already at.
        // There is nothing for the guest to apply and no new surface
        // to wait for, so judging it would accuse a guest that did
        // nothing wrong.
        #[tokio::test]
        async fn a_resize_to_the_size_the_guest_already_has_is_not_judged() {
            let (mut channel, mut peers) = resize_channel().await;
            channel.state.primary_surface_size().publish(1024, 768);

            send_resize(&mut channel, 1024, 768).await;

            assert_eq!(
                channel.resize_requests_sent_count, 1,
                "the request still went to the guest"
            );
            assert!(
                channel.outstanding_resize.is_none(),
                "there is nothing to judge"
            );
            assert!(channel.resize_outcome_deadline.is_none(), "so no deadline");

            // And if the deadline somehow fires anyway, nothing is
            // reported.
            channel.check_resize_outcome().await;
            assert_eq!(channel.resize_unapplied_count, 0);
            assert_eq!(
                notifications(&mut peers),
                Vec::<String>::new(),
                "a guest already at the requested size is not at fault"
            );
        }

        // The padding case the doc comment promises: the guest acts,
        // creating a new primary surface, but its driver lands back on
        // the size it was already at. Judging by size called that a
        // guest which had ignored the request.
        #[tokio::test]
        async fn a_guest_that_remakes_the_surface_at_the_same_size_is_not_accused() {
            let (mut channel, mut peers) = resize_channel().await;
            channel.state.primary_surface_size().publish(1024, 768);
            send_resize(&mut channel, 1280, 1024).await;

            // A new surface, same dimensions as the old one.
            channel.state.primary_surface_size().publish(1024, 768);
            channel.check_resize_outcome().await;

            assert_eq!(channel.resize_unapplied_count, 0);
            assert_eq!(
                notifications(&mut peers),
                Vec::<String>::new(),
                "a new surface is the guest acting, whatever its size"
            );
        }

        // The warning says how long ago the request went out. The
        // field it is computed from is a session-relative timestamp,
        // so logging it directly claimed an age as large as the
        // session's own uptime.
        #[test]
        fn the_age_of_a_request_is_measured_from_when_it_was_sent() {
            assert_eq!(secs_since(200.0, 205.0), 5.0);
            assert_eq!(secs_since(0.5, 0.5), 0.0);
            assert_eq!(
                secs_since(205.0, 200.0),
                0.0,
                "a clock that went backwards reads as no time at all"
            );
        }

        /// A channel whose agent is connected, with tokens to spare and the
        /// guest's capabilities in: `has_selection` says whether the guest
        /// announced VD_AGENT_CAP_CLIPBOARD_SELECTION.
        async fn clipboard_channel(has_selection: bool) -> (MainChannel, TestChannelPeers) {
            let (mut channel, peers) = test_main_channel().await;
            channel.agent_connected = true;
            channel.agent_caps_announced = true;
            channel.agent_tokens = 10;
            channel.guest_clipboard_selection = Some(has_selection);
            (channel, peers)
        }

        /// The AGENT_DATA message carrying a VDAgentMessage of `agent_type`
        /// with `body`, laid out by hand from spice.proto and vd_agent.h.
        fn agent_data(agent_type: u8, body: &[u8]) -> Vec<u8> {
            let agent_len = 20 + body.len() as u8;
            let mut out = vec![
                107,
                0, // SPICE_MSGC_MAIN_AGENT_DATA
                agent_len,
                0,
                0,
                0, // size
                1,
                0,
                0,
                0, // VD_AGENT_PROTOCOL
                agent_type,
                0,
                0,
                0, // type
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                0, // opaque
                body.len() as u8,
                0,
                0,
                0, // size
            ];
            out.extend_from_slice(body);
            out
        }

        #[tokio::test]
        async fn clipboard_sender_bytes_with_a_selection_header() {
            let (mut channel, mut peers) = clipboard_channel(true).await;

            assert!(channel.send_clipboard_grab().await.unwrap());
            let grab = agent_data(
                7, // VD_AGENT_CLIPBOARD_GRAB
                &[
                    0, 0, 0, 0, // selection CLIPBOARD, reserved
                    1, 0, 0, 0, // VD_AGENT_CLIPBOARD_UTF8_TEXT
                ],
            );
            assert_eq!(peers.read_sent(grab.len()).await, grab);

            assert!(channel.send_clipboard_request().await.unwrap());
            let request = agent_data(
                8, // VD_AGENT_CLIPBOARD_REQUEST
                &[
                    0, 0, 0, 0, // selection CLIPBOARD, reserved
                    1, 0, 0, 0, // VD_AGENT_CLIPBOARD_UTF8_TEXT
                ],
            );
            assert_eq!(peers.read_sent(request.len()).await, request);

            assert!(channel.send_clipboard_data("hi").await.unwrap());
            let data = agent_data(
                4, // VD_AGENT_CLIPBOARD
                &[
                    0, 0, 0, 0, // selection CLIPBOARD, reserved
                    1, 0, 0, 0, // VD_AGENT_CLIPBOARD_UTF8_TEXT
                    b'h', b'i',
                ],
            );
            assert_eq!(peers.read_sent(data.len()).await, data);

            assert!(channel
                .send_clipboard_none(VD_AGENT_CLIPBOARD_SELECTION_PRIMARY)
                .await
                .unwrap());
            let none = agent_data(
                4, // VD_AGENT_CLIPBOARD
                &[
                    1, 0, 0, 0, // selection PRIMARY, reserved
                    0, 0, 0, 0, // VD_AGENT_CLIPBOARD_NONE
                ],
            );
            assert_eq!(peers.read_sent(none.len()).await, none);
            assert_eq!(channel.agent_tokens, 6, "one token per message");
        }

        #[tokio::test]
        async fn clipboard_sender_bytes_without_a_selection_header() {
            let (mut channel, mut peers) = clipboard_channel(false).await;
            assert!(channel.send_clipboard_grab().await.unwrap());
            let grab = agent_data(7, &[1, 0, 0, 0]);
            assert_eq!(peers.read_sent(grab.len()).await, grab);
            assert!(channel.send_clipboard_data("hi").await.unwrap());
            let data = agent_data(4, &[1, 0, 0, 0, b'h', b'i']);
            assert_eq!(peers.read_sent(data.len()).await, data);
        }

        #[tokio::test]
        async fn clipboard_senders_send_nothing_before_the_guest_caps() {
            let (mut channel, _peers) = clipboard_channel(true).await;
            channel.guest_clipboard_selection = None;
            assert!(!channel.send_clipboard_grab().await.unwrap());
            assert!(!channel.send_clipboard_request().await.unwrap());
            assert!(!channel.send_clipboard_data("hi").await.unwrap());
            assert!(!channel.send_clipboard_none(0).await.unwrap());
            assert_eq!(channel.agent_tokens, 10, "nothing was sent");
        }

        #[tokio::test]
        async fn a_request_missing_its_type_is_answered_none() {
            // With the selection header: NONE for the selection it names.
            let (mut channel, mut peers) = clipboard_channel(true).await;
            channel
                .handle_agent_message(VD_AGENT_CLIPBOARD_REQUEST, &[1, 0, 0, 0])
                .await
                .unwrap();
            let none = agent_data(4, &[1, 0, 0, 0, 0, 0, 0, 0]);
            assert_eq!(peers.read_sent(none.len()).await, none);

            // Without it: NONE for CLIPBOARD, the only selection there is.
            let (mut channel, mut peers) = clipboard_channel(false).await;
            channel
                .handle_agent_message(VD_AGENT_CLIPBOARD_REQUEST, &[])
                .await
                .unwrap();
            let none = agent_data(4, &[0, 0, 0, 0]);
            assert_eq!(peers.read_sent(none.len()).await, none);

            // A selection header cut short names no selection to answer.
            let (mut channel, _peers) = clipboard_channel(true).await;
            channel
                .handle_agent_message(VD_AGENT_CLIPBOARD_REQUEST, &[1, 0])
                .await
                .unwrap();
            assert_eq!(channel.agent_tokens, 10, "nothing was sent");
        }

        /// A host clipboard that records what the channel writes to it.
        #[derive(Default)]
        struct RecordingClipboard {
            written: Mutex<Vec<String>>,
        }

        impl ClipboardBackend for RecordingClipboard {
            fn get_text(&self) -> Option<String> {
                None
            }

            fn set_text(&self, text: &str) -> Result<(), String> {
                self.written.lock().unwrap().push(text.to_string());
                Ok(())
            }
        }

        /// A guest VD_AGENT_CLIPBOARD of UTF-8 `text` for the CLIPBOARD
        /// selection, as the AGENT_DATA bodies spice-server would send it.
        fn guest_clipboard_chunks(text: &str) -> Vec<Vec<u8>> {
            let mut body = vec![
                0, 0, 0, 0, // selection CLIPBOARD, reserved
                1, 0, 0, 0, // VD_AGENT_CLIPBOARD_UTF8_TEXT
            ];
            body.extend_from_slice(text.as_bytes());
            agent_message(VD_AGENT_CLIPBOARD, &body)
                .chunks(VD_AGENT_MAX_DATA_SIZE as usize)
                .map(<[u8]>::to_vec)
                .collect()
        }

        #[tokio::test]
        async fn guest_clipboard_spanning_several_agent_data_is_reassembled() {
            // ryll#474: a guest copy over ~2 KB arrives in several
            // AGENT_DATAs and must reach the host clipboard whole.
            let recorder = Arc::new(RecordingClipboard::default());
            let (mut channel, _peers) =
                test_main_channel_with_clipboard(Some(recorder.clone())).await;
            channel.agent_connected = true;
            channel.guest_clipboard_selection = Some(true);

            let text: String = (0..7000)
                .map(|i| char::from(b'a' + (i % 26) as u8))
                .collect();
            let chunks = guest_clipboard_chunks(&text);
            assert_eq!(chunks.len(), 4);
            for chunk in &chunks {
                channel
                    .handle_message(main_server::AGENT_DATA, chunk)
                    .await
                    .unwrap();
            }
            assert_eq!(*recorder.written.lock().unwrap(), vec![text]);
        }

        /// A channel with a recording host clipboard whose guest agent
        /// announced the clipboard selection cap and, if `crlf`,
        /// VD_AGENT_CAP_GUEST_LINEEND_CRLF.
        async fn line_ending_channel(
            crlf: bool,
        ) -> (MainChannel, TestChannelPeers, Arc<RecordingClipboard>) {
            let recorder = Arc::new(RecordingClipboard::default());
            let (mut channel, peers) =
                test_main_channel_with_clipboard(Some(recorder.clone())).await;
            channel.agent_connected = true;
            channel.agent_caps_announced = true;
            channel.agent_tokens = 10;
            let mut caps = AnnounceCapabilities {
                request: 0,
                caps: Vec::new(),
            };
            caps.set_capability(VD_AGENT_CAP_CLIPBOARD_SELECTION);
            if crlf {
                caps.set_capability(VD_AGENT_CAP_GUEST_LINEEND_CRLF);
            }
            let mut payload = Vec::new();
            caps.write(&mut payload);
            channel
                .handle_agent_message(VD_AGENT_ANNOUNCE_CAPABILITIES, &payload)
                .await
                .unwrap();
            (channel, peers, recorder)
        }

        /// What the guest receives for clipboard `text`, and what the host
        /// clipboard is given for guest clipboard `guest_text`.
        async fn line_endings_both_ways(
            crlf: bool,
            text: &str,
            guest_text: &str,
        ) -> (Vec<u8>, Vec<String>) {
            let (mut channel, mut peers, recorder) = line_ending_channel(crlf).await;
            assert!(channel.send_clipboard_data(text).await.unwrap());
            let header = peers.read_sent(6 + 20 + 8).await;
            let size = u32::from_le_bytes(header[2..6].try_into().unwrap()) as usize;
            let sent = peers.read_sent(size - 20 - 8).await;
            for chunk in guest_clipboard_chunks(guest_text) {
                channel
                    .handle_message(main_server::AGENT_DATA, &chunk)
                    .await
                    .unwrap();
            }
            let written = recorder.written.lock().unwrap().clone();
            (sent, written)
        }

        // The guest's limit is on the text it is sent, so a text that fits
        // as LF but not once converted is answered NONE (#718 review).
        #[tokio::test]
        async fn clipboard_text_too_long_once_converted_is_answered_none() {
            let text = "\n".repeat(MAX_CLIPBOARD_DATA_SIZE / 2 + 1);
            assert!(text.len() <= MAX_CLIPBOARD_DATA_SIZE);
            let none = agent_data(
                4, // VD_AGENT_CLIPBOARD
                &[
                    0, 0, 0, 0, // selection CLIPBOARD, reserved
                    0, 0, 0, 0, // VD_AGENT_CLIPBOARD_NONE
                ],
            );

            let (mut channel, mut peers, _recorder) = line_ending_channel(true).await;
            assert!(channel.send_clipboard_data(&text).await.unwrap());
            assert_eq!(peers.read_sent(none.len()).await, none);

            // The same text to an LF guest fits, and goes.
            let (mut channel, mut peers, _recorder) = line_ending_channel(false).await;
            assert!(channel.send_clipboard_data(&text).await.unwrap());
            // The message goes out in chunks; its agent header, in the
            // first, gives the whole size.
            let header = peers.read_sent(6 + 20).await;
            let size = u32::from_le_bytes(header[6 + 16..6 + 20].try_into().unwrap()) as usize;
            assert_eq!(size, 8 + text.len());
        }

        // A guest that announces CRLF line endings gets CRLF text from
        // the host and gives LF text back, as spice-gtk converts (#624).
        #[tokio::test]
        async fn a_crlf_guest_has_its_clipboard_line_endings_converted() {
            let (sent, written) = line_endings_both_ways(true, "a\nb\r\nc", "x\r\ny").await;
            assert_eq!(sent, b"a\r\nb\r\nc");
            assert_eq!(written, vec!["x\ny".to_string()]);
        }

        #[tokio::test]
        async fn an_lf_guest_has_its_clipboard_passed_through() {
            let (sent, written) = line_endings_both_ways(false, "a\nb", "x\r\ny").await;
            assert_eq!(sent, b"a\nb");
            assert_eq!(written, vec!["x\r\ny".to_string()]);
        }

        // A new agent instance has not announced anything yet, so the
        // last one's line endings must not carry over to it.
        #[tokio::test]
        async fn an_agent_disconnect_forgets_the_line_endings() {
            let (mut channel, _peers, _recorder) = line_ending_channel(true).await;
            assert!(channel.guest_crlf);
            channel
                .handle_message(main_server::AGENT_DISCONNECTED, &[0, 0, 0, 0])
                .await
                .unwrap();
            assert!(!channel.guest_crlf);
        }

        #[tokio::test]
        async fn agent_lifecycle_messages_drop_a_half_received_message() {
            // Each of these means a different agent instance may own the
            // stream from here, so a message half-sent before it must not
            // be completed by the data that follows.
            let lifecycle: [(u16, &[u8]); 3] = [
                (main_server::AGENT_DISCONNECTED, &[0, 0, 0, 0]),
                (main_server::AGENT_CONNECTED, &[]),
                (main_server::AGENT_CONNECTED_TOKENS, &[10, 0, 0, 0]),
            ];
            for (msg_type, body) in lifecycle {
                let name = message_names::main_server(msg_type);
                let recorder = Arc::new(RecordingClipboard::default());
                let (mut channel, _peers) =
                    test_main_channel_with_clipboard(Some(recorder.clone())).await;
                channel.agent_connected = true;
                channel.agent_tokens = 10;
                channel.guest_clipboard_selection = Some(true);

                let first = guest_clipboard_chunks(&"x".repeat(5000));
                channel
                    .handle_message(main_server::AGENT_DATA, &first[0])
                    .await
                    .unwrap();
                channel.handle_message(msg_type, body).await.unwrap();
                assert!(channel.agent_stream.at_message_boundary(), "{name}");

                // The next agent's first message is read from its own header.
                channel.agent_connected = true;
                channel.guest_clipboard_selection = Some(true);
                for chunk in guest_clipboard_chunks("after") {
                    channel
                        .handle_message(main_server::AGENT_DATA, &chunk)
                        .await
                        .unwrap();
                }
                assert_eq!(
                    *recorder.written.lock().unwrap(),
                    vec!["after".to_string()],
                    "{name}"
                );
            }
        }

        /// The AGENT_CONNECTED_TOKENS a server sends when the agent
        /// connects, granting `tokens`.
        fn agent_connected_tokens(tokens: u32) -> Vec<u8> {
            let mut msg = Vec::new();
            msg.extend_from_slice(&main_server::AGENT_CONNECTED_TOKENS.to_le_bytes());
            msg.extend_from_slice(&4u32.to_le_bytes());
            msg.extend_from_slice(&tokens.to_le_bytes());
            msg
        }

        /// Read the channel's messages until an AGENT_DATA carrying a
        /// VD_AGENT_MONITORS_CONFIG, and return its agent message body;
        /// `None` if none arrives within `wait`.
        async fn next_monitors_config(
            peers: &mut TestChannelPeers,
            wait: std::time::Duration,
        ) -> Option<Vec<u8>> {
            let read = async {
                loop {
                    let header = peers.read_sent(6).await;
                    let msg_type = u16::from_le_bytes([header[0], header[1]]);
                    let size =
                        u32::from_le_bytes([header[2], header[3], header[4], header[5]]) as usize;
                    let body = peers.read_sent(size).await;
                    if msg_type == main_client::AGENT_DATA
                        && body.len() >= VdAgentMessageHeader::SIZE
                        && u32::from_le_bytes([body[4], body[5], body[6], body[7]])
                            == VD_AGENT_MONITORS_CONFIG
                    {
                        return body[VdAgentMessageHeader::SIZE..].to_vec();
                    }
                }
            };
            tokio::time::timeout(wait, read).await.ok()
        }

        /// The reasons the main channel gives for its own end when the
        /// server sends `prelude` and then ends the connection, closing it
        /// or, if `reset`, resetting it once the channel has seen
        /// `prelude`.
        async fn main_end_reasons(prelude: &[u8], reset: bool) -> Vec<DisconnectReason> {
            let (mut channel, peers) = test_main_channel().await;
            let TestChannelPeers {
                mut peer,
                mut events,
            } = peers;
            let task = tokio::spawn(async move { channel.run().await });
            peer.write_all(prelude).await.unwrap();
            let mut reasons = Vec::new();
            if reset {
                // Wait for the announcement, so the reset cannot overtake
                // the message in flight.
                while let Some(event) = events.recv().await {
                    if let ChannelEvent::Disconnected(ChannelType::Main, reason) = event {
                        reasons.push(reason);
                        break;
                    }
                }
                socket2::SockRef::from(&peer)
                    .set_linger(Some(std::time::Duration::ZERO))
                    .unwrap();
            }
            drop(peer);
            let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .expect("the channel ends")
                .unwrap();
            assert!(result.is_ok(), "{result:?}");
            while let Some(event) = events.recv().await {
                if let ChannelEvent::Disconnected(ChannelType::Main, reason) = event {
                    reasons.push(reason);
                }
            }
            reasons
        }

        fn disconnecting_bytes() -> Vec<u8> {
            let mut msg = Vec::new();
            msg.extend_from_slice(&main_server::DISCONNECTING.to_le_bytes());
            msg.extend_from_slice(&12u32.to_le_bytes());
            msg.extend_from_slice(&[0; 12]); // time stamp, reason
            msg
        }

        // The DISCONNECTING event goes by `emit`, which a stalled frontend
        // can make drop it, so the channel's own end -- which cannot be
        // dropped -- must say the same thing (#718 review). A plain close
        // still reads as one.
        #[tokio::test]
        async fn the_end_after_disconnecting_is_reported_as_announced() {
            assert_eq!(
                main_end_reasons(&disconnecting_bytes(), false).await,
                vec![
                    DisconnectReason::ServerAnnounced,
                    DisconnectReason::ServerAnnounced
                ]
            );
            assert_eq!(
                main_end_reasons(&disconnecting_bytes(), true).await,
                vec![
                    DisconnectReason::ServerAnnounced,
                    DisconnectReason::ServerAnnounced
                ]
            );
            assert_eq!(
                main_end_reasons(&[], false).await,
                vec![DisconnectReason::ServerClosed]
            );
        }

        #[tokio::test]
        async fn a_resize_asked_for_before_the_agent_connects_is_sent_when_it_does() {
            // The debounce arm fires while there is no agent and can only
            // hold the size; unless connecting sends it, it is never sent.
            let (mut channel, mut peers, monitors_tx) = test_main_channel_full(None).await;
            let task = tokio::spawn(async move { channel.run().await });

            monitors_tx
                .send(DisplaySize::Requested(1024, 768))
                .await
                .unwrap();
            // Past the 200 ms debounce, with no agent to send to.
            assert_eq!(
                next_monitors_config(&mut peers, std::time::Duration::from_millis(500)).await,
                None
            );

            peers
                .peer
                .write_all(&agent_connected_tokens(10))
                .await
                .unwrap();
            let body = next_monitors_config(&mut peers, std::time::Duration::from_secs(2))
                .await
                .expect("the held size is sent once the agent connects");
            let config = MonitorsConfig::decode(&body).unwrap();
            assert_eq!(config, agent_monitors_config(1, 1024, 768));

            task.abort();
        }

        #[tokio::test]
        async fn a_settled_pending_size_goes_out_on_connect() {
            let (mut channel, _peers) = test_main_channel().await;
            channel.pending_monitors_config = Some((1024, 768));
            channel
                .handle_message(main_server::AGENT_CONNECTED_TOKENS, &10u32.to_le_bytes())
                .await
                .unwrap();
            assert_eq!(channel.last_sent_monitors_config, Some((1024, 768)));
            assert_eq!(channel.pending_monitors_config, None);
        }

        #[tokio::test]
        async fn a_size_still_settling_waits_for_its_debounce() {
            // Mid-drag, the debounce arm sends the size the drag ends on;
            // connecting must not send one from the middle of it.
            let (mut channel, _peers) = test_main_channel().await;
            channel.pending_monitors_config = Some((1024, 768));
            channel.resize_debounce =
                Some(tokio::time::Instant::now() + std::time::Duration::from_millis(200));
            channel
                .handle_message(main_server::AGENT_CONNECTED_TOKENS, &10u32.to_le_bytes())
                .await
                .unwrap();
            assert_eq!(channel.last_sent_monitors_config, None);
            assert_eq!(channel.pending_monitors_config, Some((1024, 768)));
        }

        #[tokio::test]
        async fn the_guest_announce_retries_a_pending_size() {
            let (mut channel, _peers) = test_main_channel().await;
            channel.agent_connected = true;
            channel.agent_caps_announced = true;
            channel.agent_tokens = 10;
            channel.pending_monitors_config = Some((800, 600));
            let mut payload = Vec::new();
            AnnounceCapabilities {
                request: 0,
                caps: Vec::new(),
            }
            .write(&mut payload);
            channel
                .handle_agent_message(VD_AGENT_ANNOUNCE_CAPABILITIES, &payload)
                .await
                .unwrap();
            assert_eq!(channel.last_sent_monitors_config, Some((800, 600)));
        }

        #[tokio::test]
        async fn a_pending_size_the_agent_already_has_is_dropped() {
            let (mut channel, _peers) = test_main_channel().await;
            channel.agent_connected = true;
            channel.agent_caps_announced = true;
            channel.agent_tokens = 10;
            channel.last_sent_monitors_config = Some((800, 600));
            channel.pending_monitors_config = Some((800, 600));
            channel.maybe_send_agent_monitors_config().await.unwrap();
            assert_eq!(channel.pending_monitors_config, None);
            assert_eq!(channel.agent_tokens, 10, "nothing was sent");
        }

        #[tokio::test]
        async fn a_size_the_guest_already_has_supersedes_a_held_request() {
            // A booting guest: the GUI asks for its window size with no
            // agent yet, then fits the window to the guest's surface. The
            // guest keeps its own size when the agent arrives.
            let (mut channel, mut peers, monitors_tx) = test_main_channel_full(None).await;
            let driver = async {
                monitors_tx
                    .send(DisplaySize::Requested(1280, 776))
                    .await
                    .unwrap();
                // Past the debounce, so the request is held for an agent.
                assert_eq!(
                    next_monitors_config(&mut peers, std::time::Duration::from_millis(500)).await,
                    None
                );
                monitors_tx
                    .send(DisplaySize::GuestHas(1024, 768))
                    .await
                    .unwrap();
                // The queue holds one, so room in it means the channel
                // has taken the GuestHas. In the GUI it comes long
                // before the agent; the channel's select does not
                // order the queue against the socket.
                drop(monitors_tx.reserve().await.unwrap());
                peers
                    .peer
                    .write_all(&agent_connected_tokens(10))
                    .await
                    .unwrap();
                next_monitors_config(&mut peers, std::time::Duration::from_millis(500)).await
            };
            let sent = tokio::select! {
                result = channel.run() => panic!("the channel ended: {result:?}"),
                sent = driver => sent,
            };
            assert_eq!(sent, None, "nothing is sent");
            assert_eq!(channel.last_sent_monitors_config, Some((1024, 768)));
            assert_eq!(channel.pending_monitors_config, None);
        }

        #[tokio::test]
        async fn a_request_after_the_guest_size_is_still_sent() {
            let (mut channel, mut peers, monitors_tx) = test_main_channel_full(None).await;
            let driver = async {
                peers
                    .peer
                    .write_all(&agent_connected_tokens(10))
                    .await
                    .unwrap();
                monitors_tx
                    .send(DisplaySize::GuestHas(1024, 768))
                    .await
                    .unwrap();
                monitors_tx
                    .send(DisplaySize::Requested(1280, 776))
                    .await
                    .unwrap();
                next_monitors_config(&mut peers, std::time::Duration::from_secs(2)).await
            };
            let sent = tokio::select! {
                result = channel.run() => panic!("the channel ended: {result:?}"),
                sent = driver => sent,
            };
            let body = sent.expect("the request is sent");
            assert_eq!(
                MonitorsConfig::decode(&body).unwrap(),
                agent_monitors_config(1, 1280, 776)
            );
            assert_eq!(channel.last_sent_monitors_config, Some((1280, 776)));
        }

        #[tokio::test]
        async fn an_oversized_display_size_request_is_ignored() {
            let (mut channel, _peers) = test_main_channel().await;
            let max = MAX_SURFACE_DIMENSION;
            channel.note_display_size(DisplaySize::Requested(max + 1, 768));
            channel.note_display_size(DisplaySize::Requested(1024, max + 1));
            assert_eq!(channel.pending_monitors_config, None);
            assert_eq!(channel.resize_debounce, None);
            // The largest admitted size is still taken.
            channel.note_display_size(DisplaySize::Requested(max, max));
            assert_eq!(channel.pending_monitors_config, Some((max, max)));
        }

        #[tokio::test]
        async fn a_request_for_the_size_the_guest_has_is_not_sent() {
            let (mut channel, _peers) = test_main_channel().await;
            channel.note_display_size(DisplaySize::GuestHas(1024, 768));
            channel.note_display_size(DisplaySize::Requested(1024, 768));
            assert_eq!(channel.pending_monitors_config, None);
            assert_eq!(channel.resize_debounce, None);
        }

        /// A `MemoryClipboard` that counts the main channel's reads, and
        /// reports its generation only if `reports_generation`, standing
        /// in for a host clipboard otherwise.
        #[derive(Default)]
        struct CountingClipboard {
            inner: crate::clipboard::MemoryClipboard,
            reads: std::sync::atomic::AtomicUsize,
            reports_generation: bool,
        }

        impl ClipboardBackend for CountingClipboard {
            fn get_text(&self) -> Option<String> {
                self.reads
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.inner.get_text()
            }

            fn set_text(&self, text: &str) -> Result<(), String> {
                self.inner.set_text(text)
            }

            fn generation(&self) -> Option<u64> {
                self.reports_generation
                    .then(|| self.inner.generation())
                    .flatten()
            }
        }

        #[tokio::test]
        async fn the_poll_reads_a_clipboard_only_when_its_generation_moves() {
            let clipboard = Arc::new(CountingClipboard {
                reports_generation: true,
                ..Default::default()
            });
            let (mut channel, mut peers) =
                test_main_channel_with_clipboard(Some(clipboard.clone())).await;
            channel.agent_connected = true;
            channel.agent_caps_announced = true;
            channel.agent_tokens = 10;
            channel.guest_clipboard_selection = Some(true);
            let reads = || clipboard.reads.load(std::sync::atomic::Ordering::Relaxed);

            clipboard.inner.set_host_text("hello".to_string());
            channel.poll_host_clipboard().await.unwrap();
            assert_eq!(reads(), 1);
            let grab = agent_data(7, &[0, 0, 0, 0, 1, 0, 0, 0]);
            assert_eq!(
                peers.read_sent(grab.len()).await,
                grab,
                "the change is grabbed"
            );

            // Unchanged: no read at all.
            channel.poll_host_clipboard().await.unwrap();
            channel.poll_host_clipboard().await.unwrap();
            assert_eq!(reads(), 1);

            // Rewritten with the same text: read again, and not grabbed
            // again, because the text has not changed.
            clipboard.inner.set_host_text("hello".to_string());
            channel.poll_host_clipboard().await.unwrap();
            assert_eq!(reads(), 2);
            assert_eq!(channel.agent_tokens, 9, "one grab in all");
        }

        #[tokio::test]
        async fn the_poll_reads_a_clipboard_without_a_generation_every_time() {
            let clipboard = Arc::new(CountingClipboard::default());
            let (mut channel, _peers) =
                test_main_channel_with_clipboard(Some(clipboard.clone())).await;
            channel.agent_connected = true;
            channel.agent_caps_announced = true;
            channel.agent_tokens = 10;
            channel.guest_clipboard_selection = Some(true);
            clipboard.inner.set_host_text("hello".to_string());
            channel.poll_host_clipboard().await.unwrap();
            channel.poll_host_clipboard().await.unwrap();
            assert_eq!(
                clipboard.reads.load(std::sync::atomic::Ordering::Relaxed),
                2
            );
        }
    }
}
