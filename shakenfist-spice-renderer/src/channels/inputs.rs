/// Inputs channel handler - keyboard and mouse input
use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::opcode_counters::OpcodeCounters;
use crate::snapshots::{InputEventRecord, InputsSnapshot};
use crate::{
    ByteCounter, CaptureSink, LogConfig, NotificationEntry, NotificationSource, TrafficSink,
};
use shakenfist_spice_protocol::link::SpiceStream;
use shakenfist_spice_protocol::logging::{self, message_names};
use shakenfist_spice_protocol::messages::{
    make_message, InputsInit, KeyEvent, KeyModifiers, MouseButton, MouseMotion, MousePosition,
    Notify as NotifyMessage, Ping, ReceiveBuffer, SetAck, WireType,
};
use shakenfist_spice_protocol::{inputs_client, inputs_server, ChannelType, NotifySeverity};

use super::{
    ChannelEvent, DisconnectReason, EventSink, InputEvent, PasteFailureKind, MAX_MESSAGE_BODY,
};
use crate::lock_keys::LockKeys;

/// spice-gtk throttles motion messages to this many pending before an ACK
const MOTION_ACK_BUNCH: u32 = 4;

/// Consecutive throttled pointer moves, with no `MOUSE_MOTION_ACK`
/// in between, that make the ack window look wedged rather than
/// briefly busy. At a browser's pointer event rate a genuine burst
/// clears in a handful of events, so this is roughly a second of a
/// pointer that is going nowhere.
const MOTION_WEDGE_THRESHOLD: u32 = 100;

/// Tracks whether the motion ack window is merely busy or wedged.
///
/// The window drains only on `MOUSE_MOTION_ACK`, and a server does
/// not acknowledge what it never consumed — so sending the pointer
/// message form the negotiated mouse mode does not use fills the
/// window once and then drops every move for the rest of the session,
/// silently. A short run of drops, by contrast, is an ordinary burst.
///
/// Separated from [`InputsChannel`] so the "warn once per wedge, and
/// again if it wedges a second time" rule can be tested without a
/// SPICE stream.
#[derive(Default)]
struct MotionWedgeDetector {
    /// Consecutive throttled moves since the last ack.
    drops_since_ack: u32,
    /// Whether the current run has already been reported.
    warned: bool,
}

impl MotionWedgeDetector {
    /// Record a throttled move. Returns `true` when the caller should
    /// emit the warning — at most once per run of drops.
    fn note_drop(&mut self) -> bool {
        self.drops_since_ack = self.drops_since_ack.saturating_add(1);
        if self.drops_since_ack >= MOTION_WEDGE_THRESHOLD && !self.warned {
            self.warned = true;
            return true;
        }
        false
    }

    /// Record an ack. The window is draining, so the run of drops was
    /// a busy burst rather than a wedge — and the warning is armed
    /// again, because a session that wedges, recovers and wedges a
    /// second time is two faults, and reporting only the first hides
    /// the one the user is looking at.
    fn note_ack(&mut self) {
        self.drops_since_ack = 0;
        self.warned = false;
    }

    /// Drops in the current run, for the warning message.
    fn drops(&self) -> u32 {
        self.drops_since_ack
    }
}

/// Why the ack window looks wedged, as far as the inputs channel can
/// tell from what else the session receives.
///
/// The two causes look the same from the inputs channel alone: acks
/// stop and the window stays full. They differ in whether the rest of
/// the server has gone quiet too, which the session-wide
/// [`ByteCounter`] total shows (#574).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WedgeCause {
    /// Nothing has arrived from the server on any channel since its
    /// last ack, so the server appears to have stalled as a whole: a
    /// guest or display it is blocked on, say. The mouse mode is not
    /// the likely cause, because it would not silence the other
    /// channels.
    ServerQuiet,
    /// Other traffic still arrives, so the server is alive but not
    /// consuming the pointer messages ryll sends: typically the form
    /// the negotiated mouse mode does not use.
    PointerIgnored,
}

/// Most motion bunches [`MotionRoundTrip`] waits on at once. The send
/// throttle keeps two outstanding, and the position updates sent with
/// each button press and release can add a few more. Past this the
/// server is falling behind or not acknowledging at all (see
/// [`MotionWedgeDetector`]), and the oldest bunch is forgotten: its ack,
/// if it ever comes, gives no sample.
const MAX_ROUND_TRIPS_PENDING: usize = 8;

/// Times a round trip on the inputs channel, the one place SPICE lets a
/// client measure one: from sending the pointer message that completes
/// a bunch of [`MOTION_ACK_BUNCH`], to the server's `MOUSE_MOTION_ACK`
/// for it.
///
/// spice-server counts every `MOUSE_POSITION` and `MOUSE_MOTION` it
/// receives and acknowledges each `MOTION_ACK_BUNCH`-th, as andris does,
/// so the n-th ack answers the (n x `MOTION_ACK_BUNCH`)-th pointer
/// message ryll sent. That includes the position update sent with each
/// button press and release, which the send throttle counts but does
/// not gate.
///
/// Bunches are numbered, so the n-th ack is paired with bunch n by
/// number rather than by queue position: forgetting a bunch the server
/// has not answered yet cannot shift every later ack onto the wrong one.
#[derive(Default)]
struct MotionRoundTrip {
    /// Pointer messages sent.
    sent: u64,
    /// Acks received that answered a completed bunch.
    acks: u64,
    /// Each bunch still awaiting its ack, by number (the first is 1),
    /// with when it was completed, oldest first.
    pending: VecDeque<(u64, Instant)>,
}

impl MotionRoundTrip {
    /// Record a pointer message sent at `now`.
    fn note_sent(&mut self, now: Instant) {
        self.sent += 1;
        let bunch_size = u64::from(MOTION_ACK_BUNCH);
        if self.sent.is_multiple_of(bunch_size) {
            if self.pending.len() >= MAX_ROUND_TRIPS_PENDING {
                self.pending.pop_front();
            }
            self.pending.push_back((self.sent / bunch_size, now));
        }
    }

    /// Record an ack received at `now`: the round trip in milliseconds,
    /// or `None` for an ack that answers a bunch already forgotten, or
    /// no completed bunch at all.
    fn note_ack(&mut self, now: Instant) -> Option<f32> {
        // An ack for a bunch not yet completed is the server counting
        // differently. Counting it would pair every later ack with the
        // bunch after the one it answers.
        if self.acks >= self.sent / u64::from(MOTION_ACK_BUNCH) {
            return None;
        }
        self.acks += 1;
        while self.pending.front().is_some_and(|&(n, _)| n < self.acks) {
            self.pending.pop_front();
        }
        match self.pending.front() {
            Some(&(n, sent_at)) if n == self.acks => {
                self.pending.pop_front();
                Some(now.saturating_duration_since(sent_at).as_secs_f32() * 1000.0)
            }
            _ => None,
        }
    }
}

/// Most key, button and modifier events kept in the snapshot's
/// `recent_events`.
const MAX_RECENT_EVENTS: usize = 50;

/// Most pointer moves kept in the snapshot's `recent_motion`. Motion
/// has its own ring because it arrives fast enough to evict everything
/// else from a shared one within two seconds, losing the very clicks
/// an input bug report is filed about (#432).
const MAX_RECENT_MOTION: usize = 50;

/// Maximum characters for a single paste-as-keystrokes sequence.
const PASTE_MAX_CHARS: usize = 4096;

/// Sub-step within a single character of a paste sequence.
#[derive(Debug, Clone, Copy)]
enum PasteSubStep {
    /// Send shift-down (if needed) + key-down, then wait half the delay.
    Press,
    /// Send key-up + shift-up (if needed), then wait the remaining half.
    Release,
}

/// State for an in-progress paste-as-keystrokes sequence.
#[derive(Debug)]
struct PasteState {
    keys: Vec<PasteKey>,
    index: usize,
    sub_step: PasteSubStep,
    half_delay: Duration,
    start: Instant,
    next_fire: Instant,
    /// Modifier state saved at paste start, restored at paste end.
    saved_ctrl: bool,
    saved_shift: bool,
    saved_alt: bool,
    /// Correlation token for control-socket-initiated pastes; `None`
    /// for `--paste-text` CLI pastes.  Echoed in `PasteCompleted` /
    /// `PasteFailed` channel events.
    request_id: Option<crate::channels::RequestId>,
    /// Optional cancellation token.  Checked before each sub-step;
    /// when cancelled the paste aborts with a `PasteFailed` event.
    cancel: Option<CancellationToken>,
}

pub struct InputsChannel {
    stream: SpiceStream,
    events: EventSink,
    input_rx: mpsc::Receiver<InputEvent>,
    buffer: ReceiveBuffer,
    last_key_time: Option<Instant>,
    button_state: u32,
    /// Pointer messages (`MOUSE_POSITION` and `MOUSE_MOTION`) sent and
    /// not yet acknowledged, as the server counts them: every one sent,
    /// gated or not. Moves are dropped while it is at
    /// `MOTION_ACK_BUNCH * 2` or more.
    motion_count: u32,
    /// Distinguishes a busy ack window from a wedged one. See
    /// [`MotionWedgeDetector`].
    motion_wedge: MotionWedgeDetector,
    /// When the server last acked pointer messages (or the channel was
    /// made, before the first ack), and the session's received-byte
    /// total at that moment. See [`WedgeCause`].
    last_ack: (Instant, u64),
    /// See [`MotionRoundTrip`].
    motion_round_trip: MotionRoundTrip,
    /// The last round trip it measured, in milliseconds.
    last_round_trip_ms: Option<f32>,
    capture: Option<Arc<dyn CaptureSink>>,
    byte_counter: Arc<ByteCounter>,
    traffic: Arc<dyn TrafficSink>,
    log_config: LogConfig,
    snapshot: Arc<Mutex<InputsSnapshot>>,
    /// Keys, buttons and modifiers sent; see [`MAX_RECENT_EVENTS`].
    recent_events: VecDeque<InputEventRecord>,
    /// Pointer moves sent; see [`MAX_RECENT_MOTION`].
    recent_motion: VecDeque<InputEventRecord>,
    bytes_in: u64,
    bytes_out: u64,
    /// Local cache of disconnect-cause diagnostic fields,
    /// flushed to `snapshot` by `update_snapshot()`.
    last_recv_ts_secs: Option<f64>,
    last_send_ts_secs: Option<f64>,
    ping_recv_count: u32,
    pong_send_count: u32,
    last_ping_recv_ts_secs: Option<f64>,
    /// Bounded per-opcode message counters; flushed to the
    /// snapshot by `update_snapshot`. See `OpcodeCounters`.
    opcodes: OpcodeCounters,
    enable_paste: bool,
    ctrl_held: bool,
    shift_held: bool,
    alt_held: bool,
    paste_state: Option<PasteState>,
    /// See `MainChannel::capture_dropped_count`.
    capture_dropped_count: u64,
    /// The client keyboard's locks at connect, where the frontend
    /// could read them. See the `KEY_MODIFIERS` send in `run_loop`.
    initial_locks: Option<LockKeys>,
}

impl InputsChannel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream: SpiceStream,
        events: EventSink,
        input_rx: mpsc::Receiver<InputEvent>,
        capture: Option<Arc<dyn CaptureSink>>,
        byte_counter: Arc<ByteCounter>,
        traffic: Arc<dyn TrafficSink>,
        snapshot: Arc<Mutex<InputsSnapshot>>,
        enable_paste: bool,
        log_config: LogConfig,
        initial_locks: Option<LockKeys>,
    ) -> Self {
        let last_ack = (Instant::now(), byte_counter.total());
        InputsChannel {
            stream,
            events,
            input_rx,
            buffer: ReceiveBuffer::with_capacity(4096),
            last_key_time: None,
            button_state: 0,
            motion_count: 0,
            motion_wedge: MotionWedgeDetector::default(),
            last_ack,
            motion_round_trip: MotionRoundTrip::default(),
            last_round_trip_ms: None,
            capture,
            byte_counter,
            traffic,
            log_config,
            snapshot,
            recent_events: VecDeque::new(),
            recent_motion: VecDeque::new(),
            bytes_in: 0,
            bytes_out: 0,
            last_recv_ts_secs: None,
            last_send_ts_secs: None,
            ping_recv_count: 0,
            pong_send_count: 0,
            last_ping_recv_ts_secs: None,
            opcodes: OpcodeCounters::new(
                message_names::inputs_server,
                message_names::inputs_client,
            ),
            enable_paste,
            ctrl_held: false,
            shift_held: false,
            alt_held: false,
            paste_state: None,
            capture_dropped_count: 0,
            initial_locks,
        }
    }

    /// Run the inputs channel event loop. Wraps `run_loop`
    /// so any error propagating out of the inner select! arms
    /// is logged before the task ends — see the rationale on
    /// `MainChannel::run` (including the `Box::pin` reason).
    pub async fn run(&mut self) -> Result<()> {
        let result = Box::pin(self.run_loop()).await;
        match &result {
            Ok(()) => info!("inputs: run loop exited cleanly"),
            Err(e) => error!("inputs: run loop exited with error: {:#}", e),
        }
        result
    }

    async fn run_loop(&mut self) -> Result<()> {
        info!("inputs: channel started");

        // Set the guest's locks once, at open, from the client
        // keyboard's real state where the frontend could read it --
        // which is what spice-gtk does, so that Caps Lock pressed
        // while focus was in another host application carries over.
        // A frontend that cannot find out (headless has no keyboard,
        // a browser has not attached yet, Wayland does not surface
        // the locked mask) passes `None`, and the most common PC
        // state is asserted instead, as ryll always used to.
        //
        // The server toggles each lock that differs from its own
        // record, so ryll never restates the locks on its own: that
        // could only undo a lock changed from inside the guest or by
        // another client sharing the desktop. Later changes come from
        // the frontend as InputEvent::KeyModifiers -- on focus
        // gained, where the host's locks may have moved while another
        // application had the keyboard.
        self.send_key_modifiers(LockKeys::initial_modifiers(self.initial_locks))
            .await?;

        loop {
            // Borrow fields separately to avoid borrow checker issues in select!
            let stream = &mut self.stream;
            let buffer = &mut self.buffer;
            let bytes_in = &mut self.bytes_in;
            let capture_dropped_count = &mut self.capture_dropped_count;
            let input_rx = &mut self.input_rx;
            let capture = &self.capture;
            let byte_counter = &self.byte_counter;

            let paste_next = self.paste_state.as_ref().map(|s| s.next_fire);

            // Create read future inline
            let read_fut = async {
                let mut chunk = [0u8; 4096];
                let n = match stream {
                    SpiceStream::Plain(s) => {
                        use tokio::io::AsyncReadExt;
                        s.read(&mut chunk).await?
                    }
                    SpiceStream::Tls(s) => {
                        use tokio::io::AsyncReadExt;
                        s.read(&mut chunk).await?
                    }
                    SpiceStream::TlsServer(s) => {
                        use tokio::io::AsyncReadExt;
                        s.read(&mut chunk).await?
                    }
                };
                if n > 0 {
                    byte_counter.add(n as u64);
                    if let Some(ref c) = capture {
                        if !c.packet_received("inputs", &chunk[..n]) {
                            *capture_dropped_count = capture_dropped_count.saturating_add(1);
                        }
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                    *bytes_in += n as u64;
                }
                Ok::<_, anyhow::Error>(n)
            };

            tokio::select! {
                // Handle incoming data from server
                result = read_fut => {
                    match result {
                        Ok(0) => {
                            info!("inputs: channel disconnected");
                            self.events.emit(ChannelEvent::Disconnected(ChannelType::Inputs, DisconnectReason::ServerClosed)).await;
                            break;
                        }
                        Ok(_) => {
                            self.last_recv_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
                            self.process_messages().await?;
                        }
                        Err(e) => {
                            self.events
                                .emit(ChannelEvent::Error {
                                    channel: ChannelType::Inputs,
                                    message: format!("read error: {}", e),
                                })
                                .await;
                            break;
                        }
                    }
                }

                // Handle input events from UI.
                //
                // After waking on the first event, drain everything currently
                // queued and coalesce consecutive MouseMove events into a single
                // position update.  This keeps the channel from filling up during
                // network stalls (which would cause try_send on the producer side
                // to silently drop critical button events) and reduces the number
                // of TCP writes we need to make.
                Some(event) = input_rx.recv() => {
                    let mut batch = vec![event];
                    while let Ok(next) = input_rx.try_recv() {
                        batch.push(next);
                    }

                    let mut i = 0;
                    while i < batch.len() {
                        if matches!(batch[i], InputEvent::MouseMove { .. }) {
                            // Find the last consecutive MouseMove in this run.
                            let mut last_move = i;
                            while last_move + 1 < batch.len()
                                && matches!(batch[last_move + 1], InputEvent::MouseMove { .. })
                            {
                                last_move += 1;
                            }
                            // Send only the final position from the run.
                            self.handle_input_event(batch[last_move].clone()).await?;
                            i = last_move + 1;
                        } else if matches!(batch[i], InputEvent::MouseMotion { .. }) {
                            // Accumulate consecutive relative motions into one.
                            let mut total_dx = 0i32;
                            let mut total_dy = 0i32;
                            let mut last_motion = i;
                            while last_motion < batch.len() {
                                if let InputEvent::MouseMotion { dx, dy } = batch[last_motion] {
                                    total_dx += dx;
                                    total_dy += dy;
                                    last_motion += 1;
                                } else {
                                    break;
                                }
                            }
                            self.handle_input_event(InputEvent::MouseMotion {
                                dx: total_dx,
                                dy: total_dy,
                            })
                            .await?;
                            i = last_motion;
                        } else {
                            self.handle_input_event(batch[i].clone()).await?;
                            i += 1;
                        }
                    }
                }

                // Paste state machine: fire when the next step is due.
                _ = async {
                    match paste_next {
                        Some(t) => tokio::time::sleep_until(
                            tokio::time::Instant::from_std(t)
                        ).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.advance_paste().await?;
                }
            }
        }

        Ok(())
    }

    #[allow(dead_code)]
    async fn read_from_server(&mut self) -> Result<usize> {
        let mut chunk = [0u8; 4096];
        let n = match &mut self.stream {
            SpiceStream::Plain(s) => {
                use tokio::io::AsyncReadExt;
                s.read(&mut chunk).await?
            }
            SpiceStream::Tls(s) => {
                use tokio::io::AsyncReadExt;
                s.read(&mut chunk).await?
            }
            SpiceStream::TlsServer(s) => {
                use tokio::io::AsyncReadExt;
                s.read(&mut chunk).await?
            }
        };

        if n > 0 {
            self.buffer.extend_from_slice(&chunk[..n]);
            self.bytes_in += n as u64;
        }

        Ok(n)
    }

    async fn process_messages(&mut self) -> Result<()> {
        while let Some(message) = self.buffer.take_message(MAX_MESSAGE_BODY)? {
            let msg_type = message.header.message_type;
            self.traffic.record_received(
                "inputs",
                msg_type,
                message_names::inputs_server(msg_type),
                &message.raw,
            );

            self.handle_message(msg_type, message.payload()).await?;
        }

        self.update_snapshot();
        Ok(())
    }

    async fn handle_message(&mut self, msg_type: u16, payload: &[u8]) -> Result<()> {
        let msg_type_str = message_names::inputs_server(msg_type);

        // Log all messages in verbose mode
        if self.log_config.verbose {
            logging::log_message(
                "received",
                "inputs",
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
            inputs_server::INIT => {
                // Nothing acts on INIT, so a short body is no error.
                match InputsInit::decode(payload) {
                    Ok(init) => debug!(
                        "inputs: init received: modifiers={:#x}",
                        init.keyboard_modifiers
                    ),
                    Err(_) => debug!("inputs: init received"),
                }
            }

            inputs_server::KEY_MODIFIERS => {
                // A short KEY_MODIFIERS is ignored.
                if let Ok(KeyModifiers { modifiers }) = KeyModifiers::decode(payload) {
                    if self.log_config.verbose {
                        logging::log_detail(&format!("modifiers={:#x}", modifiers));
                    } else {
                        debug!("inputs: key modifiers from server: {:#x}", modifiers);
                    }
                }
            }

            inputs_server::MOUSE_MOTION_ACK => {
                self.motion_count = self.motion_count.saturating_sub(MOTION_ACK_BUNCH);
                self.motion_wedge.note_ack();
                self.last_ack = (Instant::now(), self.byte_counter.total());
                debug!("inputs: mouse motion ack (pending={})", self.motion_count);
                if let Some(rtt_ms) = self.motion_round_trip.note_ack(Instant::now()) {
                    self.last_round_trip_ms = Some(rtt_ms);
                    self.events
                        .emit(ChannelEvent::InputRoundTrip { rtt_ms })
                        .await;
                }
            }

            inputs_server::SET_ACK => {
                let set_ack = SetAck::decode(payload).context("malformed SET_ACK")?;

                if self.log_config.verbose {
                    logging::log_detail(&format!(
                        "generation={}, window={}",
                        set_ack.generation, set_ack.window
                    ));
                }

                // ACK_SYNC is opcode 1 (common across all channels)
                let mut ack_payload = Vec::new();
                set_ack.ack_sync().write(&mut ack_payload);
                let response = make_message(inputs_client::ACK_SYNC, &ack_payload);
                self.send_with_log(inputs_client::ACK_SYNC, &response)
                    .await?;
            }

            inputs_server::PING => {
                self.ping_recv_count = self.ping_recv_count.saturating_add(1);
                self.last_ping_recv_ts_secs = Some(self.traffic.elapsed().as_secs_f64());

                let ping = Ping::decode(payload).context("malformed PING")?;

                if self.log_config.verbose {
                    logging::log_detail(&format!(
                        "ping_id={}, timestamp={}",
                        ping.id, ping.timestamp
                    ));
                }

                let mut pong_payload = Vec::new();
                ping.pong().write(&mut pong_payload);
                // Inputs channel uses same message type for pong
                let response = make_message(inputs_client::PONG, &pong_payload);
                self.send_with_log(inputs_client::PONG, &response).await?;
                self.pong_send_count = self.pong_send_count.saturating_add(1);
            }

            inputs_server::NOTIFY => {
                let notify = NotifyMessage::decode(payload).context("malformed NOTIFY")?;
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
                        warn!("inputs: server notify (error): {}", message)
                    }
                    NotifySeverity::Warn => {
                        warn!("inputs: server notify (warn): {}", message)
                    }
                    NotifySeverity::Info => {
                        info!("inputs: server notify: {}", message)
                    }
                }
                let mut entry = NotificationEntry::new(
                    severity,
                    NotificationSource::Spice {
                        channel: ChannelType::Inputs,
                        what: notify.what,
                    },
                    message,
                );
                if let Some(v) = notify.visibility_kind() {
                    entry = entry.with_visibility(v);
                }
                self.events.emit(ChannelEvent::Notification(entry)).await;
            }

            unknown => {
                // Unknown opcode — log hex once per msg_type, silent on repeat.
                logging::log_unknown_once("inputs", unknown, payload);
                self.opcodes.note_unknown(unknown);
            }
        }

        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per input event, each recording the event for the \
         bug-report snapshot and then encoding its own SPICE inputs \
         message. The arms share the button mask, modifier and mouse-mode \
         state that decides what goes on the wire; the repetition belongs \
         to the protocol, and per-event methods would all still mutate the \
         same channel"
    )]
    async fn handle_input_event(&mut self, event: InputEvent) -> Result<()> {
        let ts = self.traffic.elapsed().as_secs_f64();

        match event {
            InputEvent::KeyDown(scancode) => {
                // last_key_time is recorded for the bug-report snapshot only;
                // latency is now measured from server PINGs in main_channel.rs.
                self.last_key_time = Some(Instant::now());

                self.record_event(InputEventRecord {
                    event_type: "KeyDown".to_string(),
                    scancode,
                    x: 0,
                    y: 0,
                    button_mask: 0,
                    timestamp_secs: ts,
                });

                let mut payload = Vec::new();
                KeyEvent { scancode }.write(&mut payload);
                let msg = make_message(inputs_client::KEY_DOWN, &payload);

                debug!("inputs: key down: scancode={:#x}", scancode);
                self.send_with_log(inputs_client::KEY_DOWN, &msg).await?;

                match scancode {
                    0x1D => self.ctrl_held = true,
                    0x2A => self.shift_held = true,
                    0x38 => self.alt_held = true,
                    _ => {}
                }
            }

            InputEvent::KeyUp(scancode) => {
                self.record_event(InputEventRecord {
                    event_type: "KeyUp".to_string(),
                    scancode,
                    x: 0,
                    y: 0,
                    button_mask: 0,
                    timestamp_secs: ts,
                });

                let mut payload = Vec::new();
                KeyEvent { scancode }.write(&mut payload);
                let msg = make_message(inputs_client::KEY_UP, &payload);

                debug!("inputs: key up: scancode={:#x}", scancode);
                self.send_with_log(inputs_client::KEY_UP, &msg).await?;

                match scancode {
                    0x9D => self.ctrl_held = false,
                    0xAA => self.shift_held = false,
                    0xB8 => self.alt_held = false,
                    _ => {}
                }
            }

            InputEvent::KeyModifiers(modifiers) => {
                self.record_event(InputEventRecord {
                    event_type: "KeyModifiers".to_string(),
                    scancode: 0,
                    x: 0,
                    y: 0,
                    button_mask: 0,
                    timestamp_secs: ts,
                });

                debug!("inputs: key modifiers: {:#x}", modifiers);
                self.send_key_modifiers(modifiers).await?;
            }

            InputEvent::MouseMove { x, y } => {
                // Throttle: don't exceed MOTION_ACK_BUNCH * 2 pending
                if self.motion_count < MOTION_ACK_BUNCH * 2 {
                    self.record_motion(InputEventRecord {
                        event_type: "MouseMove".to_string(),
                        scancode: 0,
                        x,
                        y,
                        button_mask: self.button_state,
                        timestamp_secs: ts,
                    });

                    let mut payload = Vec::new();
                    MousePosition {
                        x,
                        y,
                        buttons_state: self.button_state as u16,
                        display_id: 0,
                    }
                    .write(&mut payload);
                    let msg = make_message(inputs_client::MOUSE_POSITION, &payload);
                    self.send_with_log(inputs_client::MOUSE_POSITION, &msg)
                        .await?;
                } else {
                    self.note_motion_throttled(inputs_client::MOUSE_POSITION);
                }
            }

            InputEvent::MouseMotion { dx, dy } => {
                // Server mouse mode: send relative deltas.
                if self.motion_count < MOTION_ACK_BUNCH * 2 {
                    self.record_motion(InputEventRecord {
                        event_type: "MouseMotion".to_string(),
                        scancode: 0,
                        x: dx as u32,
                        y: dy as u32,
                        button_mask: self.button_state,
                        timestamp_secs: ts,
                    });

                    let mut payload = Vec::new();
                    MouseMotion {
                        dx,
                        dy,
                        buttons_state: self.button_state as u16,
                    }
                    .write(&mut payload);
                    let msg = make_message(inputs_client::MOUSE_MOTION, &payload);
                    self.send_with_log(inputs_client::MOUSE_MOTION, &msg)
                        .await?;
                } else {
                    self.note_motion_throttled(inputs_client::MOUSE_MOTION);
                }
            }

            InputEvent::MouseDown { button, x, y } => {
                // Send position before button press. spice-gtk does the
                // same: channel-inputs.c:438-439 calls send_motion() +
                // send_position() immediately before marshalling the
                // press message. This ensures the server knows the
                // cursor location at the moment of the click, which
                // matters when the user clicks without moving first
                // (e.g. clicking a button that appeared under the
                // cursor after a dialog opened).
                let mut pos_payload = Vec::new();
                MousePosition {
                    x,
                    y,
                    buttons_state: self.button_state as u16,
                    display_id: 0,
                }
                .write(&mut pos_payload);
                let pos_msg = make_message(inputs_client::MOUSE_POSITION, &pos_payload);
                self.send_with_log(inputs_client::MOUSE_POSITION, &pos_msg)
                    .await?;

                self.button_state |= button;

                self.record_event(InputEventRecord {
                    event_type: "MouseDown".to_string(),
                    scancode: 0,
                    x,
                    y,
                    button_mask: button,
                    timestamp_secs: ts,
                });

                let mut payload = Vec::new();
                MouseButton {
                    button: MouseButton::id_for_mask(button),
                    buttons_state: self.button_state as u16,
                }
                .write(&mut payload);
                let msg = make_message(inputs_client::MOUSE_PRESS, &payload);
                debug!(
                    "inputs: mouse down: button={}, pos=({},{}), state={:#x}",
                    button, x, y, self.button_state
                );
                self.send_with_log(inputs_client::MOUSE_PRESS, &msg).await?;
            }

            InputEvent::MouseUp { button, x, y } => {
                // Clear button state first, then send position with
                // cleared state before the release — matches spice-gtk
                // ordering (channel-inputs.c:509-510 calls send_motion()
                // + send_position() before marshalling the release
                // message, after clearing the button mask at line 502).
                self.button_state &= !button;

                let mut pos_payload = Vec::new();
                MousePosition {
                    x,
                    y,
                    buttons_state: self.button_state as u16,
                    display_id: 0,
                }
                .write(&mut pos_payload);
                let pos_msg = make_message(inputs_client::MOUSE_POSITION, &pos_payload);
                self.send_with_log(inputs_client::MOUSE_POSITION, &pos_msg)
                    .await?;

                self.record_event(InputEventRecord {
                    event_type: "MouseUp".to_string(),
                    scancode: 0,
                    x,
                    y,
                    button_mask: button,
                    timestamp_secs: ts,
                });

                let mut payload = Vec::new();
                MouseButton {
                    button: MouseButton::id_for_mask(button),
                    buttons_state: self.button_state as u16,
                }
                .write(&mut payload);
                let msg = make_message(inputs_client::MOUSE_RELEASE, &payload);
                debug!("inputs: mouse up: button={}, pos=({},{})", button, x, y);
                self.send_with_log(inputs_client::MOUSE_RELEASE, &msg)
                    .await?;
            }

            InputEvent::PasteText {
                text,
                char_delay_ms,
                request_id,
                cancel,
            } => {
                // A dropped paste still owes its requester an
                // outcome. Without one, a control-socket client that
                // waits for `paste_completed` or `paste_failed`, as
                // the protocol document tells it to, waits forever,
                // and the server's in-flight entry for the request is
                // never cleared.
                if !self.enable_paste {
                    let reason =
                        "paste-as-keystrokes is not enabled; pass --enable-paste-as-keystrokes"
                            .to_string();
                    warn!("inputs: {}, ignoring paste", reason);
                    self.events
                        .emit(ChannelEvent::PasteFailed {
                            reason,
                            kind: PasteFailureKind::NotEnabled,
                            request_id,
                        })
                        .await;
                    return Ok(());
                }
                if self.paste_state.is_some() {
                    let reason = "a paste is already in progress".to_string();
                    warn!("inputs: {}, ignoring paste", reason);
                    self.events
                        .emit(ChannelEvent::PasteFailed {
                            reason,
                            kind: PasteFailureKind::InProgress,
                            request_id,
                        })
                        .await;
                    return Ok(());
                }

                // Enforce character cap
                let mut text = text;
                let char_count = text.chars().count();
                if char_count > PASTE_MAX_CHARS {
                    text = text.chars().take(PASTE_MAX_CHARS).collect();
                    warn!(
                        "inputs: paste truncated from {} to {} characters",
                        char_count, PASTE_MAX_CHARS
                    );
                }

                // Translate
                let keys = match translate_paste(&text) {
                    Ok(k) => k,
                    Err(PasteError::Unrepresentable { count, sample }) => {
                        let sample_str: String = sample
                            .iter()
                            .map(|c| format!("U+{:04X}", *c as u32))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let reason = format!(
                            "cannot paste: {} unrepresentable character(s): {}",
                            count, sample_str
                        );
                        error!("inputs: {}", reason);
                        self.events
                            .emit(ChannelEvent::PasteFailed {
                                reason,
                                kind: PasteFailureKind::Unrepresentable,
                                request_id,
                            })
                            .await;
                        return Ok(());
                    }
                };

                if keys.is_empty() {
                    self.events
                        .emit(ChannelEvent::PasteCompleted {
                            chars: 0,
                            elapsed_ms: 0,
                            request_id,
                        })
                        .await;
                    return Ok(());
                }

                let delay = Duration::from_millis(char_delay_ms as u64);
                info!(
                    "inputs: starting paste of {} characters (delay={}ms)",
                    keys.len(),
                    char_delay_ms
                );

                // Save and release held modifiers
                let saved_ctrl = self.ctrl_held;
                let saved_shift = self.shift_held;
                let saved_alt = self.alt_held;

                if self.ctrl_held {
                    self.send_key_up(0x9D).await?;
                    self.ctrl_held = false;
                }
                if self.shift_held {
                    self.send_key_up(0xAA).await?;
                    self.shift_held = false;
                }
                if self.alt_held {
                    self.send_key_up(0xB8).await?;
                    self.alt_held = false;
                }

                let now = Instant::now();
                self.paste_state = Some(PasteState {
                    keys,
                    index: 0,
                    sub_step: PasteSubStep::Press,
                    half_delay: delay / 2,
                    start: now,
                    next_fire: now, // fire immediately
                    saved_ctrl,
                    saved_shift,
                    saved_alt,
                    request_id,
                    cancel,
                });
            }
        }

        Ok(())
    }

    /// Note a pointer move of `msg_type` (`MOUSE_POSITION` or
    /// `MOUSE_MOTION`) dropped by the ack-window throttle, and complain
    /// once per wedge if the throttle looks wedged rather than merely
    /// busy.
    ///
    /// The throttle matches spice-gtk (`channel-inputs.c`): at most
    /// `MOTION_ACK_BUNCH * 2` motions may be outstanding, and the
    /// server returns a `MOUSE_MOTION_ACK` for every
    /// `MOTION_ACK_BUNCH` it consumes. A burst of input can fill
    /// that window briefly, which is normal and not worth a word.
    ///
    /// What is not normal is the window never draining. The count
    /// only falls on an ack, so if the server acks nothing the
    /// window stays full and every later pointer move is discarded —
    /// the guest pointer just stops moving. Two causes produce that,
    /// and the warning says which one the rest of the session points
    /// at (see [`WedgeCause`]).
    ///
    /// [`MOTION_WEDGE_THRESHOLD`] consecutive drops with no
    /// intervening ack is the line between busy and wedged. Below it,
    /// say nothing; above it, say so once. The original failure had no
    /// log line at all, which made an input problem look like a
    /// rendering or transport one.
    fn note_motion_throttled(&mut self, msg_type: u16) {
        if self.motion_wedge.note_drop() {
            warn!("{}", self.wedge_warning(msg_type));
        }
    }

    /// Why the window looks wedged: whether anything has arrived from
    /// the server, on any channel, since its last ack.
    fn wedge_cause(&self) -> WedgeCause {
        if self.byte_counter.total() == self.last_ack.1 {
            WedgeCause::ServerQuiet
        } else {
            WedgeCause::PointerIgnored
        }
    }

    /// The warning for a wedged window, naming the cause the rest of
    /// the session points at. `msg_type` is the pointer message ryll
    /// is sending, which says which mouse mode it believes is in use.
    fn wedge_warning(&self, msg_type: u16) -> String {
        let head = format!(
            "inputs: {} consecutive pointer moves dropped with {} motions \
             outstanding and no MOUSE_MOTION_ACK in between; further motion \
             will be dropped silently.",
            self.motion_wedge.drops(),
            self.motion_count
        );
        match self.wedge_cause() {
            WedgeCause::ServerQuiet => format!(
                "{head} Nothing has arrived from the server on any channel in the \
                 {:.1}s since its last ack either, so the server itself appears to \
                 have stalled; the mouse mode is not the likely cause.",
                self.last_ack.0.elapsed().as_secs_f64()
            ),
            WedgeCause::PointerIgnored => {
                let (message, mode) = if msg_type == inputs_client::MOUSE_MOTION {
                    ("MOUSE_MOTION", "server")
                } else {
                    ("MOUSE_POSITION", "client")
                };
                format!(
                    "{head} The server is still sending on other channels ({} bytes \
                     since its last ack), so it is ignoring the {message} messages \
                     ryll sends in {mode} mouse mode. Check the negotiated mouse \
                     mode — the server does not acknowledge messages it ignores.",
                    self.byte_counter.total().saturating_sub(self.last_ack.1)
                )
            }
        }
    }

    /// Record a key, button or modifier event in its ring.
    fn record_event(&mut self, event: InputEventRecord) {
        self.recent_events.push_back(event);
        if self.recent_events.len() > MAX_RECENT_EVENTS {
            self.recent_events.pop_front();
        }
    }

    /// Record a pointer move in its own ring, where it ages out on its
    /// own timescale rather than evicting the clicks and keys.
    fn record_motion(&mut self, event: InputEventRecord) {
        self.recent_motion.push_back(event);
        if self.recent_motion.len() > MAX_RECENT_MOTION {
            self.recent_motion.pop_front();
        }
    }

    /// Sync local state to the shared snapshot.
    fn update_snapshot(&self) {
        let mut snap = self.snapshot.lock().expect("lock poisoned");
        snap.button_state = self.button_state;
        snap.motion_count = self.motion_count;
        snap.secs_since_last_key = self.last_key_time.map(|t| t.elapsed().as_secs_f64());
        snap.recent_events = self.recent_events.clone();
        snap.recent_motion = self.recent_motion.clone();
        snap.bytes_in = self.bytes_in;
        snap.bytes_out = self.bytes_out;
        snap.last_recv_ts_secs = self.last_recv_ts_secs;
        snap.last_send_ts_secs = self.last_send_ts_secs;
        snap.ping_recv_count = self.ping_recv_count;
        snap.pong_send_count = self.pong_send_count;
        snap.last_ping_recv_ts_secs = self.last_ping_recv_ts_secs;
        snap.writer_dropped_count = self.capture_dropped_count;
        snap.last_round_trip_ms = self.last_round_trip_ms;
        self.opcodes.publish_into(&mut *snap);
    }

    async fn send_key_modifiers(&mut self, modifiers: u16) -> Result<()> {
        let mut payload = Vec::new();
        KeyModifiers { modifiers }.write(&mut payload);
        let msg = make_message(inputs_client::KEY_MODIFIERS, &payload);
        self.send_with_log(inputs_client::KEY_MODIFIERS, &msg).await
    }

    async fn send_with_log(&mut self, msg_type: u16, data: &[u8]) -> Result<()> {
        let msg_name = message_names::inputs_client(msg_type);
        if self.log_config.verbose || self.log_config.intimate {
            let payload_size = data.len().saturating_sub(6) as u32;
            logging::log_message("sent", "inputs", msg_type, msg_name, payload_size);
        }
        self.traffic.record_sent("inputs", msg_type, msg_name, data);
        // Single send path, so this is the only send-count site.
        self.opcodes.record_send(msg_type);
        let result = self.send(data).await;
        if result.is_ok()
            && (msg_type == inputs_client::MOUSE_POSITION
                || msg_type == inputs_client::MOUSE_MOTION)
        {
            // Every pointer message the server receives counts towards
            // its acks, including the position sent with each button
            // press and release, which the throttle lets through
            // ungated. Counting only the gated sends left the window
            // over-drained by two per click, pinned near zero, and the
            // throttle inert (#431). spice-gtk counts them too
            // (`mouse_position()` in channel-inputs.c).
            self.motion_count = self.motion_count.saturating_add(1);
            self.motion_round_trip.note_sent(Instant::now());
        }
        self.update_snapshot();
        result
    }

    async fn send(&mut self, data: &[u8]) -> Result<()> {
        if let Some(ref c) = self.capture {
            if !c.packet_sent("inputs", data) {
                self.capture_dropped_count = self.capture_dropped_count.saturating_add(1);
            }
        }
        self.stream.write_all(data).await?;
        self.stream.flush().await?;
        self.bytes_out += data.len() as u64;
        self.last_send_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
        Ok(())
    }

    /// Send a raw key-down without event recording or modifier tracking.
    async fn send_key_down(&mut self, scancode: u32) -> Result<()> {
        let mut payload = Vec::new();
        KeyEvent { scancode }.write(&mut payload);
        let msg = make_message(inputs_client::KEY_DOWN, &payload);
        self.send_with_log(inputs_client::KEY_DOWN, &msg).await
    }

    /// Send a raw key-up without event recording or modifier tracking.
    async fn send_key_up(&mut self, scancode: u32) -> Result<()> {
        let mut payload = Vec::new();
        KeyEvent { scancode }.write(&mut payload);
        let msg = make_message(inputs_client::KEY_UP, &payload);
        self.send_with_log(inputs_client::KEY_UP, &msg).await
    }

    /// Advance the paste state machine by one sub-step.
    ///
    /// Before advancing, checks whether the associated
    /// `CancellationToken` (if any) has been fired.  If it has, the
    /// paste is aborted and a `PasteFailed` event is emitted.  This
    /// lets a control-socket client disconnect abort an in-progress
    /// paste without leaving synthetic key events running.
    async fn advance_paste(&mut self) -> Result<()> {
        // Check for cancellation before doing any work.
        {
            let Some(state) = self.paste_state.as_ref() else {
                return Ok(());
            };
            if state.cancel.as_ref().is_some_and(|c| c.is_cancelled()) {
                let request_id = state.request_id.clone();
                let reason = "paste cancelled (client disconnected)".to_string();
                info!("inputs: paste cancelled by cancellation token");
                self.paste_state = None;
                self.events
                    .emit(ChannelEvent::PasteFailed {
                        reason,
                        kind: PasteFailureKind::Cancelled,
                        request_id,
                    })
                    .await;
                return Ok(());
            }
        }

        let Some(state) = self.paste_state.as_mut() else {
            return Ok(());
        };
        let key = state.keys[state.index];

        match state.sub_step {
            PasteSubStep::Press => {
                if key.shift {
                    self.send_key_down(0x2A).await?;
                }
                self.send_key_down(key.press).await?;
                let Some(state) = self.paste_state.as_mut() else {
                    return Ok(());
                };
                state.sub_step = PasteSubStep::Release;
                state.next_fire = Instant::now() + state.half_delay;
            }
            PasteSubStep::Release => {
                self.send_key_up(key.release).await?;
                if key.shift {
                    self.send_key_up(0xAA).await?;
                }

                let Some(state) = self.paste_state.as_mut() else {
                    return Ok(());
                };
                state.index += 1;

                if state.index >= state.keys.len() {
                    // Paste complete
                    let chars = state.keys.len();
                    let elapsed_ms = state.start.elapsed().as_millis() as u64;
                    let request_id = state.request_id.clone();

                    // Restore modifiers
                    let saved_ctrl = state.saved_ctrl;
                    let saved_shift = state.saved_shift;
                    let saved_alt = state.saved_alt;

                    self.paste_state = None;

                    if saved_ctrl {
                        self.send_key_down(0x1D).await?;
                        self.ctrl_held = true;
                    }
                    if saved_shift {
                        self.send_key_down(0x2A).await?;
                        self.shift_held = true;
                    }
                    if saved_alt {
                        self.send_key_down(0x38).await?;
                        self.alt_held = true;
                    }

                    info!(
                        "inputs: paste complete: {} chars in {}ms",
                        chars, elapsed_ms
                    );
                    self.events
                        .emit(ChannelEvent::PasteCompleted {
                            chars,
                            elapsed_ms,
                            request_id,
                        })
                        .await;
                } else {
                    state.sub_step = PasteSubStep::Press;
                    state.next_fire = Instant::now() + state.half_delay;
                }
            }
        }

        Ok(())
    }
}

/// Arrow-key direction for `LogicalKey::Arrow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// Navigation-cluster key for `LogicalKey::Navigation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavKey {
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
}

/// Whitespace-adjacent key for `LogicalKey::Whitespace`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WSKey {
    Space,
    Tab,
    Enter,
    Backspace,
}

/// Punctuation key for `LogicalKey::Punctuation`.
///
/// Variant names match the egui naming convention used in the
/// original `key_to_scancode` map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PunctKey {
    Minus,
    Equals,
    OpenBracket,
    CloseBracket,
    Backslash,
    Semicolon,
    Quote,
    Backtick,
    Comma,
    Period,
    Slash,
}

/// A frontend-agnostic logical key identity.
///
/// The substrate uses this type as the pivot between the GUI adapter
/// (which maps egui / browser key events → `LogicalKey`) and the
/// scancode table (which maps `LogicalKey` → SPICE wire codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogicalKey {
    /// A letter key; the char is the uppercase form ('A'..='Z').
    Letter(char),
    /// A digit key (0..=9).
    Digit(u8),
    /// A function key (1..=12 for F1..=F12).
    Function(u8),
    /// An arrow key.
    Arrow(Direction),
    /// A navigation-cluster key.
    Navigation(NavKey),
    /// A whitespace-adjacent key.
    Whitespace(WSKey),
    /// A punctuation key.
    Punctuation(PunctKey),
    /// The Escape key.
    Escape,
}

/// AT keyboard scancode mapping — substrate-facing, egui-agnostic.
///
/// Maps `LogicalKey` values to SPICE/PCAT scancodes.  Keys that require
/// the E0 extended prefix (arrow keys, navigation cluster) use the
/// 0x1xx convention: the low byte is the base scancode and bit 8
/// signals "extended".  `make_scancode()` encodes this for the wire.
///
/// Returns `(press_code, release_code)` ready for the wire, or `None`
/// if the key is not in the table (should not happen for well-formed
/// `LogicalKey` values, but is guarded for forward compatibility).
pub fn scancode_for_logical_key(key: LogicalKey) -> Option<(u32, u32)> {
    let base: u32 = match key {
        // Letters
        LogicalKey::Letter('A') => 0x1E,
        LogicalKey::Letter('B') => 0x30,
        LogicalKey::Letter('C') => 0x2E,
        LogicalKey::Letter('D') => 0x20,
        LogicalKey::Letter('E') => 0x12,
        LogicalKey::Letter('F') => 0x21,
        LogicalKey::Letter('G') => 0x22,
        LogicalKey::Letter('H') => 0x23,
        LogicalKey::Letter('I') => 0x17,
        LogicalKey::Letter('J') => 0x24,
        LogicalKey::Letter('K') => 0x25,
        LogicalKey::Letter('L') => 0x26,
        LogicalKey::Letter('M') => 0x32,
        LogicalKey::Letter('N') => 0x31,
        LogicalKey::Letter('O') => 0x18,
        LogicalKey::Letter('P') => 0x19,
        LogicalKey::Letter('Q') => 0x10,
        LogicalKey::Letter('R') => 0x13,
        LogicalKey::Letter('S') => 0x1F,
        LogicalKey::Letter('T') => 0x14,
        LogicalKey::Letter('U') => 0x16,
        LogicalKey::Letter('V') => 0x2F,
        LogicalKey::Letter('W') => 0x11,
        LogicalKey::Letter('X') => 0x2D,
        LogicalKey::Letter('Y') => 0x15,
        LogicalKey::Letter('Z') => 0x2C,

        // Digits
        LogicalKey::Digit(0) => 0x0B,
        LogicalKey::Digit(1) => 0x02,
        LogicalKey::Digit(2) => 0x03,
        LogicalKey::Digit(3) => 0x04,
        LogicalKey::Digit(4) => 0x05,
        LogicalKey::Digit(5) => 0x06,
        LogicalKey::Digit(6) => 0x07,
        LogicalKey::Digit(7) => 0x08,
        LogicalKey::Digit(8) => 0x09,
        LogicalKey::Digit(9) => 0x0A,

        // Function keys
        LogicalKey::Function(1) => 0x3B,
        LogicalKey::Function(2) => 0x3C,
        LogicalKey::Function(3) => 0x3D,
        LogicalKey::Function(4) => 0x3E,
        LogicalKey::Function(5) => 0x3F,
        LogicalKey::Function(6) => 0x40,
        LogicalKey::Function(7) => 0x41,
        LogicalKey::Function(8) => 0x42,
        LogicalKey::Function(9) => 0x43,
        LogicalKey::Function(10) => 0x44,
        LogicalKey::Function(11) => 0x57,
        LogicalKey::Function(12) => 0x58,

        // Whitespace-adjacent
        LogicalKey::Whitespace(WSKey::Space) => 0x39,
        LogicalKey::Whitespace(WSKey::Enter) => 0x1C,
        LogicalKey::Whitespace(WSKey::Backspace) => 0x0E,
        LogicalKey::Whitespace(WSKey::Tab) => 0x0F,

        // Escape
        LogicalKey::Escape => 0x01,

        // Navigation cluster (extended keys, 0x1xx)
        LogicalKey::Navigation(NavKey::Delete) => 0x153,
        LogicalKey::Navigation(NavKey::Insert) => 0x152,
        LogicalKey::Navigation(NavKey::Home) => 0x147,
        LogicalKey::Navigation(NavKey::End) => 0x14F,
        LogicalKey::Navigation(NavKey::PageUp) => 0x149,
        LogicalKey::Navigation(NavKey::PageDown) => 0x151,

        // Arrow keys (extended keys, 0x1xx)
        LogicalKey::Arrow(Direction::Up) => 0x148,
        LogicalKey::Arrow(Direction::Down) => 0x150,
        LogicalKey::Arrow(Direction::Left) => 0x14B,
        LogicalKey::Arrow(Direction::Right) => 0x14D,

        // Punctuation
        LogicalKey::Punctuation(PunctKey::Minus) => 0x0C,
        LogicalKey::Punctuation(PunctKey::Equals) => 0x0D,
        LogicalKey::Punctuation(PunctKey::OpenBracket) => 0x1A,
        LogicalKey::Punctuation(PunctKey::CloseBracket) => 0x1B,
        LogicalKey::Punctuation(PunctKey::Backslash) => 0x2B,
        LogicalKey::Punctuation(PunctKey::Semicolon) => 0x27,
        LogicalKey::Punctuation(PunctKey::Quote) => 0x28,
        LogicalKey::Punctuation(PunctKey::Backtick) => 0x29,
        LogicalKey::Punctuation(PunctKey::Comma) => 0x33,
        LogicalKey::Punctuation(PunctKey::Period) => 0x34,
        LogicalKey::Punctuation(PunctKey::Slash) => 0x35,

        // Catch-all for invalid/future variants
        _ => return None,
    };
    Some((make_scancode(base, false), make_scancode(base, true)))
}

/// Encode a logical AT scancode into the value SPICE expects on the
/// wire.
///
/// `base` is the scancode as tables normally write it: a plain code
/// like `0x13` for `r`, or an `0xE0`-prefixed one like `0xE048` for
/// Up arrow. The wire wants the prefix *first*, and a `u32` is
/// serialised little-endian, so an extended code has to be flipped to
/// `0x48E0` for the bytes to come out as `E0 48`.
///
/// `release` sets the break bit. This is not optional: SPICE's
/// `KEY_UP` message carries the scancode verbatim, so a release that
/// forgets the bit sends the guest a second *press*. The guest then
/// believes the key is still held and its own auto-repeat runs
/// forever — which is exactly the bug the web frontend shipped with
/// until it started using this function too.
///
/// Every caller that builds an [`InputEvent::KeyDown`] or
/// [`InputEvent::KeyUp`] must go through here. This matches
/// spice-gtk's `spice_make_scancode()`.
///
/// [`InputEvent::KeyDown`]: crate::InputEvent::KeyDown
/// [`InputEvent::KeyUp`]: crate::InputEvent::KeyUp
pub fn make_scancode(base: u32, release: bool) -> u32 {
    let code = if release { base | 0x80 } else { base };
    if base >= 0x100 {
        // Extended key: wire bytes are [0xE0, scancode] in LE u32
        let sc = code & 0xFF;
        (sc << 8) | 0xE0
    } else {
        code
    }
}

/// A single key event in a paste-as-keystrokes sequence.
///
/// `press` and `release` are SPICE wire-format scancodes
/// (output of `make_scancode`). `shift` indicates whether
/// Left Shift must be held for this character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasteKey {
    pub press: u32,
    pub release: u32,
    pub shift: bool,
}

/// Errors from paste text translation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteError {
    /// The input contains characters that cannot be represented as US-QWERTY scancodes.
    Unrepresentable {
        /// Number of distinct unrepresentable codepoints.
        count: usize,
        /// Up to three sample characters for diagnostics.
        sample: Vec<char>,
    },
}

/// Map a character to its US-QWERTY AT scancode.
///
/// Returns `(base_scancode, needs_shift)` or `None` if the character has no US-QWERTY
/// representation.
fn char_to_scancode(c: char) -> Option<(u32, bool)> {
    match c {
        // Lowercase letters (unshifted)
        'a' => Some((0x1E, false)),
        'b' => Some((0x30, false)),
        'c' => Some((0x2E, false)),
        'd' => Some((0x20, false)),
        'e' => Some((0x12, false)),
        'f' => Some((0x21, false)),
        'g' => Some((0x22, false)),
        'h' => Some((0x23, false)),
        'i' => Some((0x17, false)),
        'j' => Some((0x24, false)),
        'k' => Some((0x25, false)),
        'l' => Some((0x26, false)),
        'm' => Some((0x32, false)),
        'n' => Some((0x31, false)),
        'o' => Some((0x18, false)),
        'p' => Some((0x19, false)),
        'q' => Some((0x10, false)),
        'r' => Some((0x13, false)),
        's' => Some((0x1F, false)),
        't' => Some((0x14, false)),
        'u' => Some((0x16, false)),
        'v' => Some((0x2F, false)),
        'w' => Some((0x11, false)),
        'x' => Some((0x2D, false)),
        'y' => Some((0x15, false)),
        'z' => Some((0x2C, false)),

        // Uppercase letters (shifted)
        'A' => Some((0x1E, true)),
        'B' => Some((0x30, true)),
        'C' => Some((0x2E, true)),
        'D' => Some((0x20, true)),
        'E' => Some((0x12, true)),
        'F' => Some((0x21, true)),
        'G' => Some((0x22, true)),
        'H' => Some((0x23, true)),
        'I' => Some((0x17, true)),
        'J' => Some((0x24, true)),
        'K' => Some((0x25, true)),
        'L' => Some((0x26, true)),
        'M' => Some((0x32, true)),
        'N' => Some((0x31, true)),
        'O' => Some((0x18, true)),
        'P' => Some((0x19, true)),
        'Q' => Some((0x10, true)),
        'R' => Some((0x13, true)),
        'S' => Some((0x1F, true)),
        'T' => Some((0x14, true)),
        'U' => Some((0x16, true)),
        'V' => Some((0x2F, true)),
        'W' => Some((0x11, true)),
        'X' => Some((0x2D, true)),
        'Y' => Some((0x15, true)),
        'Z' => Some((0x2C, true)),

        // Digits (unshifted)
        '0' => Some((0x0B, false)),
        '1' => Some((0x02, false)),
        '2' => Some((0x03, false)),
        '3' => Some((0x04, false)),
        '4' => Some((0x05, false)),
        '5' => Some((0x06, false)),
        '6' => Some((0x07, false)),
        '7' => Some((0x08, false)),
        '8' => Some((0x09, false)),
        '9' => Some((0x0A, false)),

        // Shifted digit-row symbols
        '!' => Some((0x02, true)),
        '@' => Some((0x03, true)),
        '#' => Some((0x04, true)),
        '$' => Some((0x05, true)),
        '%' => Some((0x06, true)),
        '^' => Some((0x07, true)),
        '&' => Some((0x08, true)),
        '*' => Some((0x09, true)),
        '(' => Some((0x0A, true)),
        ')' => Some((0x0B, true)),

        // Unshifted punctuation
        '-' => Some((0x0C, false)),
        '=' => Some((0x0D, false)),
        '[' => Some((0x1A, false)),
        ']' => Some((0x1B, false)),
        '\\' => Some((0x2B, false)),
        ';' => Some((0x27, false)),
        '\'' => Some((0x28, false)),
        '`' => Some((0x29, false)),
        ',' => Some((0x33, false)),
        '.' => Some((0x34, false)),
        '/' => Some((0x35, false)),

        // Shifted punctuation
        '_' => Some((0x0C, true)),
        '+' => Some((0x0D, true)),
        '{' => Some((0x1A, true)),
        '}' => Some((0x1B, true)),
        '|' => Some((0x2B, true)),
        ':' => Some((0x27, true)),
        '"' => Some((0x28, true)),
        '~' => Some((0x29, true)),
        '<' => Some((0x33, true)),
        '>' => Some((0x34, true)),
        '?' => Some((0x35, true)),

        // Whitespace
        ' ' => Some((0x39, false)),
        '\t' => Some((0x0F, false)),
        '\n' => Some((0x1C, false)),

        _ => None,
    }
}

/// Translate a string into a sequence of scancode triples for typing on a US-QWERTY keyboard.
///
/// Returns one `PasteKey` per typeable character. CRLF sequences are collapsed to a single Enter.
/// Bare `\r` is also treated as Enter. The input is pre-validated: if any character cannot be
/// mapped, nothing is returned and the error reports which characters failed.
///
/// This function does not enforce the 4096-character cap (that is the caller's responsibility).
pub fn translate_paste(text: &str) -> Result<Vec<PasteKey>, PasteError> {
    // Pre-validation pass: collect unrepresentable characters.
    let mut bad_chars: Vec<char> = Vec::new();
    for c in text.chars() {
        if c == '\r' {
            continue; // handled by CRLF collapsing
        }
        if char_to_scancode(c).is_none() && !bad_chars.contains(&c) {
            bad_chars.push(c);
        }
    }
    if !bad_chars.is_empty() {
        let count = bad_chars.len();
        let sample = bad_chars.into_iter().take(3).collect();
        return Err(PasteError::Unrepresentable { count, sample });
    }

    // Translation pass: convert characters to PasteKey triples.
    let mut keys = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let effective = if c == '\r' {
            // Collapse \r\n to single \n; bare \r becomes \n.
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            '\n'
        } else {
            c
        };

        let (base, shift) = char_to_scancode(effective)
            .expect("pre-validation guarantees all characters are representable");
        keys.push(PasteKey {
            press: make_scancode(base, false),
            release: make_scancode(base, true),
            shift,
        });
    }

    Ok(keys)
}

#[cfg(any(test, feature = "harness"))]
impl crate::channels::test_support::HarnessDispatch for InputsChannel {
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
    use super::{
        scancode_for_logical_key, translate_paste, Direction, LogicalKey, MotionRoundTrip,
        MotionWedgeDetector, PasteError, PasteKey, WSKey, MAX_ROUND_TRIPS_PENDING,
        MOTION_ACK_BUNCH, MOTION_WEDGE_THRESHOLD,
    };
    use std::time::{Duration, Instant};

    /// A burst that clears is not a wedge, and must say nothing.
    #[test]
    fn a_short_run_of_drops_does_not_warn() {
        let mut d = MotionWedgeDetector::default();
        for _ in 0..(MOTION_WEDGE_THRESHOLD - 1) {
            assert!(!d.note_drop(), "warned before the threshold");
        }
        d.note_ack();
        assert_eq!(d.drops(), 0, "an ack should clear the run");
    }

    /// Past the threshold, warn — but only once, or a wedged session
    /// emits a line per pointer event for as long as it lasts.
    #[test]
    fn a_wedged_window_warns_exactly_once() {
        let mut d = MotionWedgeDetector::default();
        let warnings = (0..(MOTION_WEDGE_THRESHOLD * 3))
            .filter(|_| d.note_drop())
            .count();
        assert_eq!(warnings, 1, "expected one warning for one wedge");
    }

    /// A session that wedges, recovers and wedges again is two
    /// faults. Reporting only the first hides the one the user is
    /// looking at, so an ack re-arms the warning.
    #[test]
    fn a_second_wedge_after_recovery_warns_again() {
        let mut d = MotionWedgeDetector::default();
        let first = (0..MOTION_WEDGE_THRESHOLD)
            .filter(|_| d.note_drop())
            .count();
        assert_eq!(first, 1);

        d.note_ack();

        let second = (0..MOTION_WEDGE_THRESHOLD)
            .filter(|_| d.note_drop())
            .count();
        assert_eq!(second, 1, "the second wedge went unreported");
    }

    /// Each ack is timed from the message that completed its bunch, not
    /// from the bunch's first message or from the previous ack.
    #[test]
    fn a_round_trip_runs_from_the_bunchs_last_message_to_its_ack() {
        let mut rt = MotionRoundTrip::default();
        let t0 = Instant::now();
        for i in 0..MOTION_ACK_BUNCH {
            rt.note_sent(t0 + Duration::from_millis(u64::from(i) * 10));
        }
        let completed = t0 + Duration::from_millis(u64::from(MOTION_ACK_BUNCH - 1) * 10);
        let rtt = rt
            .note_ack(completed + Duration::from_millis(25))
            .expect("a completed bunch is timed");
        assert!((rtt - 25.0).abs() < 0.5, "expected 25 ms, got {rtt}");
    }

    /// Two bunches outstanding are answered in order.
    #[test]
    fn round_trips_pair_acks_with_bunches_in_order() {
        let mut rt = MotionRoundTrip::default();
        let t0 = Instant::now();
        for _ in 0..MOTION_ACK_BUNCH {
            rt.note_sent(t0);
        }
        let t1 = t0 + Duration::from_millis(100);
        for _ in 0..MOTION_ACK_BUNCH {
            rt.note_sent(t1);
        }
        let first = rt.note_ack(t1 + Duration::from_millis(5)).expect("first");
        let second = rt.note_ack(t1 + Duration::from_millis(6)).expect("second");
        assert!((first - 105.0).abs() < 0.5, "first bunch: {first}");
        assert!((second - 6.0).abs() < 0.5, "second bunch: {second}");
    }

    /// An incomplete bunch, or an ack nothing is waiting on, gives no
    /// sample rather than a made-up one.
    #[test]
    fn an_ack_without_a_completed_bunch_is_not_timed() {
        let mut rt = MotionRoundTrip::default();
        let now = Instant::now();
        assert_eq!(rt.note_ack(now), None);
        for _ in 0..MOTION_ACK_BUNCH - 1 {
            rt.note_sent(now);
        }
        assert_eq!(rt.note_ack(now), None);
    }

    /// A server that stops acknowledging cannot grow the queue without
    /// bound.
    #[test]
    fn unanswered_bunches_are_bounded() {
        let mut rt = MotionRoundTrip::default();
        let t0 = Instant::now();
        for _ in 0..(3 * MAX_ROUND_TRIPS_PENDING as u32 * MOTION_ACK_BUNCH) {
            rt.note_sent(t0);
        }
        assert_eq!(rt.pending.len(), MAX_ROUND_TRIPS_PENDING);
    }

    /// A server that falls behind and then catches up answers the
    /// forgotten bunches first. Those acks give no sample, and the
    /// bunches still waiting are each timed from their own send, not
    /// from a neighbour's.
    #[test]
    fn acks_resuming_after_overflow_pair_with_their_own_bunches() {
        let mut rt = MotionRoundTrip::default();
        let t0 = Instant::now();
        let dropped = 2;
        let bunches = MAX_ROUND_TRIPS_PENDING as u64 + dropped;
        // Bunch b is completed at t0 + b x 100 ms.
        for b in 1..=bunches {
            for _ in 0..MOTION_ACK_BUNCH {
                rt.note_sent(t0 + Duration::from_millis(b * 100));
            }
        }
        let acked = t0 + Duration::from_secs(5);
        for b in 1..=dropped {
            assert_eq!(rt.note_ack(acked), None, "forgotten bunch {b} was timed");
        }
        for b in (dropped + 1)..=bunches {
            let rtt = rt.note_ack(acked).expect("a waiting bunch is timed");
            let expected = 5000.0 - (b * 100) as f32;
            assert!(
                (rtt - expected).abs() < 0.5,
                "bunch {b}: expected {expected} ms, got {rtt}"
            );
        }
        assert!(rt.pending.is_empty());
    }

    /// An ack that arrives before any bunch is complete does not shift
    /// the pairing of the acks after it.
    #[test]
    fn a_premature_ack_does_not_misalign_later_ones() {
        let mut rt = MotionRoundTrip::default();
        let t0 = Instant::now();
        assert_eq!(rt.note_ack(t0), None);
        for _ in 0..MOTION_ACK_BUNCH {
            rt.note_sent(t0);
        }
        let rtt = rt
            .note_ack(t0 + Duration::from_millis(7))
            .expect("the bunch is timed");
        assert!((rtt - 7.0).abs() < 0.5, "expected 7 ms, got {rtt}");
    }

    // make_scancode logic for reference:
    //   normal key:   press = base,            release = base | 0x80
    //   extended key: press = (base & 0xFF) << 8 | 0xE0,
    //                 release = ((base | 0x80) & 0xFF) << 8 | 0xE0

    #[test]
    fn test_key_a_letter() {
        // Letter 'A' → base 0x1E (normal key)
        let result = scancode_for_logical_key(LogicalKey::Letter('A'));
        assert_eq!(result, Some((0x1E, 0x9E)));
    }

    #[test]
    fn test_key_num0_digit() {
        // Digit 0 → base 0x0B (normal key)
        let result = scancode_for_logical_key(LogicalKey::Digit(0));
        assert_eq!(result, Some((0x0B, 0x8B)));
    }

    #[test]
    fn test_key_f1_function() {
        // Function 1 (F1) → base 0x3B (normal key)
        let result = scancode_for_logical_key(LogicalKey::Function(1));
        assert_eq!(result, Some((0x3B, 0xBB)));
    }

    #[test]
    fn test_key_arrow_up_extended() {
        // Arrow::Up → base 0x148 (extended, E0-prefixed)
        // press:   (0x48 << 8) | 0xE0 = 0x48E0
        // release: (0xC8 << 8) | 0xE0 = 0xC8E0
        let result = scancode_for_logical_key(LogicalKey::Arrow(Direction::Up));
        assert_eq!(result, Some((0x48E0, 0xC8E0)));
    }

    #[test]
    fn test_key_space() {
        // Whitespace::Space → base 0x39 (normal key)
        let result = scancode_for_logical_key(LogicalKey::Whitespace(WSKey::Space));
        assert_eq!(result, Some((0x39, 0xB9)));
    }

    #[test]
    fn test_key_enter() {
        // Whitespace::Enter → base 0x1C (normal key)
        let result = scancode_for_logical_key(LogicalKey::Whitespace(WSKey::Enter));
        assert_eq!(result, Some((0x1C, 0x9C)));
    }

    #[test]
    fn test_key_escape() {
        // Escape → base 0x01 (normal key)
        let result = scancode_for_logical_key(LogicalKey::Escape);
        assert_eq!(result, Some((0x01, 0x81)));
    }

    #[test]
    fn test_unmapped_key_returns_none() {
        // Function(13) is not in the table (only F1–F12 are mapped)
        let result = scancode_for_logical_key(LogicalKey::Function(13));
        assert_eq!(result, None);
    }

    #[test]
    fn paste_empty_string() {
        let result = translate_paste("");
        assert_eq!(result, Ok(vec![]));
    }

    #[test]
    fn paste_lowercase_letters() {
        let result = translate_paste("abc").unwrap();
        assert_eq!(result.len(), 3);
        // a: base 0x1E
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x1E,
                release: 0x9E,
                shift: false
            }
        );
        // b: base 0x30
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x30,
                release: 0xB0,
                shift: false
            }
        );
        // c: base 0x2E
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x2E,
                release: 0xAE,
                shift: false
            }
        );
    }

    #[test]
    fn paste_uppercase_letters() {
        let result = translate_paste("ABC").unwrap();
        assert_eq!(result.len(), 3);
        // A: base 0x1E (same as 'a'), shifted
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x1E,
                release: 0x9E,
                shift: true
            }
        );
        // B: base 0x30 (same as 'b'), shifted
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x30,
                release: 0xB0,
                shift: true
            }
        );
        // C: base 0x2E (same as 'c'), shifted
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x2E,
                release: 0xAE,
                shift: true
            }
        );
    }

    #[test]
    fn paste_mixed_case() {
        let result = translate_paste("Hello").unwrap();
        assert_eq!(result.len(), 5);
        // H: base 0x23, shifted
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x23,
                release: 0xA3,
                shift: true
            }
        );
        // e: base 0x12, unshifted
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x12,
                release: 0x92,
                shift: false
            }
        );
        // l: base 0x26, unshifted
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x26,
                release: 0xA6,
                shift: false
            }
        );
        assert_eq!(
            result[3],
            PasteKey {
                press: 0x26,
                release: 0xA6,
                shift: false
            }
        );
        // o: base 0x18, unshifted
        assert_eq!(
            result[4],
            PasteKey {
                press: 0x18,
                release: 0x98,
                shift: false
            }
        );
    }

    #[test]
    fn paste_digits() {
        let result = translate_paste("0123456789").unwrap();
        assert_eq!(result.len(), 10);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x0B,
                release: 0x8B,
                shift: false
            }
        ); // 0
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x02,
                release: 0x82,
                shift: false
            }
        ); // 1
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x03,
                release: 0x83,
                shift: false
            }
        ); // 2
        assert_eq!(
            result[3],
            PasteKey {
                press: 0x04,
                release: 0x84,
                shift: false
            }
        ); // 3
        assert_eq!(
            result[4],
            PasteKey {
                press: 0x05,
                release: 0x85,
                shift: false
            }
        ); // 4
        assert_eq!(
            result[5],
            PasteKey {
                press: 0x06,
                release: 0x86,
                shift: false
            }
        ); // 5
        assert_eq!(
            result[6],
            PasteKey {
                press: 0x07,
                release: 0x87,
                shift: false
            }
        ); // 6
        assert_eq!(
            result[7],
            PasteKey {
                press: 0x08,
                release: 0x88,
                shift: false
            }
        ); // 7
        assert_eq!(
            result[8],
            PasteKey {
                press: 0x09,
                release: 0x89,
                shift: false
            }
        ); // 8
        assert_eq!(
            result[9],
            PasteKey {
                press: 0x0A,
                release: 0x8A,
                shift: false
            }
        ); // 9
    }

    #[test]
    fn paste_shifted_digit_symbols() {
        let result = translate_paste("!@#$%^&*()").unwrap();
        assert_eq!(result.len(), 10);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x02,
                release: 0x82,
                shift: true
            }
        ); // ! (1)
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x03,
                release: 0x83,
                shift: true
            }
        ); // @ (2)
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x04,
                release: 0x84,
                shift: true
            }
        ); // # (3)
        assert_eq!(
            result[3],
            PasteKey {
                press: 0x05,
                release: 0x85,
                shift: true
            }
        ); // $ (4)
        assert_eq!(
            result[4],
            PasteKey {
                press: 0x06,
                release: 0x86,
                shift: true
            }
        ); // % (5)
        assert_eq!(
            result[5],
            PasteKey {
                press: 0x07,
                release: 0x87,
                shift: true
            }
        ); // ^ (6)
        assert_eq!(
            result[6],
            PasteKey {
                press: 0x08,
                release: 0x88,
                shift: true
            }
        ); // & (7)
        assert_eq!(
            result[7],
            PasteKey {
                press: 0x09,
                release: 0x89,
                shift: true
            }
        ); // * (8)
        assert_eq!(
            result[8],
            PasteKey {
                press: 0x0A,
                release: 0x8A,
                shift: true
            }
        ); // ( (9)
        assert_eq!(
            result[9],
            PasteKey {
                press: 0x0B,
                release: 0x8B,
                shift: true
            }
        ); // ) (0)
    }

    #[test]
    fn paste_unshifted_punctuation() {
        let result = translate_paste("-=[]\\;',./ ").unwrap();
        assert_eq!(result.len(), 11);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x0C,
                release: 0x8C,
                shift: false
            }
        ); // -
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x0D,
                release: 0x8D,
                shift: false
            }
        ); // =
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x1A,
                release: 0x9A,
                shift: false
            }
        ); // [
        assert_eq!(
            result[3],
            PasteKey {
                press: 0x1B,
                release: 0x9B,
                shift: false
            }
        ); // ]
        assert_eq!(
            result[4],
            PasteKey {
                press: 0x2B,
                release: 0xAB,
                shift: false
            }
        ); // \
        assert_eq!(
            result[5],
            PasteKey {
                press: 0x27,
                release: 0xA7,
                shift: false
            }
        ); // ;
        assert_eq!(
            result[6],
            PasteKey {
                press: 0x28,
                release: 0xA8,
                shift: false
            }
        ); // '
        assert_eq!(
            result[7],
            PasteKey {
                press: 0x33,
                release: 0xB3,
                shift: false
            }
        ); // ,
        assert_eq!(
            result[8],
            PasteKey {
                press: 0x34,
                release: 0xB4,
                shift: false
            }
        ); // .
        assert_eq!(
            result[9],
            PasteKey {
                press: 0x35,
                release: 0xB5,
                shift: false
            }
        ); // /
        assert_eq!(
            result[10],
            PasteKey {
                press: 0x39,
                release: 0xB9,
                shift: false
            }
        ); // space (added for test)
    }

    #[test]
    fn paste_shifted_punctuation() {
        let result = translate_paste("_+{}|:\"<>?").unwrap();
        assert_eq!(result.len(), 10);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x0C,
                release: 0x8C,
                shift: true
            }
        ); // _
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x0D,
                release: 0x8D,
                shift: true
            }
        ); // +
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x1A,
                release: 0x9A,
                shift: true
            }
        ); // {
        assert_eq!(
            result[3],
            PasteKey {
                press: 0x1B,
                release: 0x9B,
                shift: true
            }
        ); // }
        assert_eq!(
            result[4],
            PasteKey {
                press: 0x2B,
                release: 0xAB,
                shift: true
            }
        ); // |
        assert_eq!(
            result[5],
            PasteKey {
                press: 0x27,
                release: 0xA7,
                shift: true
            }
        ); // :
        assert_eq!(
            result[6],
            PasteKey {
                press: 0x28,
                release: 0xA8,
                shift: true
            }
        ); // "
        assert_eq!(
            result[7],
            PasteKey {
                press: 0x33,
                release: 0xB3,
                shift: true
            }
        ); // <
        assert_eq!(
            result[8],
            PasteKey {
                press: 0x34,
                release: 0xB4,
                shift: true
            }
        ); // >
        assert_eq!(
            result[9],
            PasteKey {
                press: 0x35,
                release: 0xB5,
                shift: true
            }
        ); // ?
    }

    #[test]
    fn paste_backtick_and_tilde() {
        // Backtick unshifted
        let result = translate_paste("`").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x29,
                release: 0xA9,
                shift: false
            }
        );

        // Tilde shifted
        let result = translate_paste("~").unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x29,
                release: 0xA9,
                shift: true
            }
        );
    }

    #[test]
    fn paste_whitespace() {
        let result = translate_paste("a b").unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x1E,
                release: 0x9E,
                shift: false
            }
        ); // a
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x39,
                release: 0xB9,
                shift: false
            }
        ); // space
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x30,
                release: 0xB0,
                shift: false
            }
        ); // b
    }

    #[test]
    fn paste_tab() {
        let result = translate_paste("a\tb").unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x1E,
                release: 0x9E,
                shift: false
            }
        ); // a
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x0F,
                release: 0x8F,
                shift: false
            }
        ); // tab
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x30,
                release: 0xB0,
                shift: false
            }
        ); // b
    }

    #[test]
    fn paste_newline() {
        let result = translate_paste("a\nb").unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x1E,
                release: 0x9E,
                shift: false
            }
        ); // a
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x1C,
                release: 0x9C,
                shift: false
            }
        ); // enter
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x30,
                release: 0xB0,
                shift: false
            }
        ); // b
    }

    #[test]
    fn paste_crlf_collapsed() {
        let result = translate_paste("a\r\nb").unwrap();
        assert_eq!(result.len(), 3); // Not 4 — CRLF collapsed to single Enter
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x1E,
                release: 0x9E,
                shift: false
            }
        ); // a
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x1C,
                release: 0x9C,
                shift: false
            }
        ); // enter
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x30,
                release: 0xB0,
                shift: false
            }
        ); // b
    }

    #[test]
    fn paste_bare_cr() {
        let result = translate_paste("a\rb").unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(
            result[0],
            PasteKey {
                press: 0x1E,
                release: 0x9E,
                shift: false
            }
        ); // a
        assert_eq!(
            result[1],
            PasteKey {
                press: 0x1C,
                release: 0x9C,
                shift: false
            }
        ); // enter
        assert_eq!(
            result[2],
            PasteKey {
                press: 0x30,
                release: 0xB0,
                shift: false
            }
        ); // b
    }

    #[test]
    fn paste_non_ascii_rejected() {
        let result = translate_paste("café");
        assert!(result.is_err());
        match result {
            Err(PasteError::Unrepresentable { count, sample }) => {
                assert_eq!(count, 1);
                assert_eq!(sample, vec!['é']);
            }
            _ => panic!("Expected Unrepresentable error"),
        }
    }

    #[test]
    fn paste_multiple_non_ascii() {
        let result = translate_paste("αβγδ hello");
        assert!(result.is_err());
        match result {
            Err(PasteError::Unrepresentable { count, sample }) => {
                assert_eq!(count, 4);
                assert_eq!(sample, vec!['α', 'β', 'γ']);
            }
            _ => panic!("Expected Unrepresentable error"),
        }
    }

    #[test]
    fn paste_all_printable_ascii() {
        for code in 0x20u8..=0x7Eu8 {
            let c = code as char;
            let s = c.to_string();
            let result = translate_paste(&s);
            assert!(
                result.is_ok(),
                "Character '{}' (0x{:02X}) should be translatable",
                c,
                code
            );
            assert_eq!(
                result.unwrap().len(),
                1,
                "Character '{}' should produce exactly one PasteKey",
                c
            );
        }
    }

    /// The bytes ryll sends for each input message, built the way the
    /// channel builds them. These are the bytes the old `io::Result`
    /// writers produced, and moving `MouseButton`'s mask-to-id mapping
    /// out of its writer must not change them.
    #[test]
    fn sent_input_payloads_are_unchanged() {
        use shakenfist_spice_protocol::messages::{
            KeyEvent, KeyModifiers, MouseButton, MouseMotion, MousePosition, WireType,
        };
        fn bytes(value: &impl WireType) -> Vec<u8> {
            let mut out = Vec::new();
            value.write(&mut out);
            out
        }

        assert_eq!(bytes(&KeyEvent { scancode: 0xe048 }), [0x48, 0xe0, 0, 0]);
        assert_eq!(bytes(&KeyModifiers { modifiers: 0x0005 }), [5, 0]);

        // The channel's button state is a u32 truncated to the wire's u16.
        let button_state: u32 = 0x0001_01ff;
        assert_eq!(
            bytes(&MousePosition {
                x: 0x0102_0304,
                y: 0x0a0b_0c0d,
                buttons_state: button_state as u16,
                display_id: 0,
            }),
            [4, 3, 2, 1, 0x0d, 0x0c, 0x0b, 0x0a, 0xff, 0x01, 0]
        );
        assert_eq!(
            bytes(&MouseMotion {
                dx: -2,
                dy: 3,
                buttons_state: button_state as u16,
            }),
            [0xfe, 0xff, 0xff, 0xff, 3, 0, 0, 0, 0xff, 0x01]
        );
        for (mask, id) in [
            (0x01u32, 1u8),
            (0x02, 2),
            (0x04, 3),
            (0x08, 4),
            (0x10, 5),
            (0x20, 0),
            (0x40, 0),
            (0x00, 0),
            (0x03, 0),
            (0x101, 1),
            (0x104, 3),
            (0x200, 0),
        ] {
            assert_eq!(
                bytes(&MouseButton {
                    button: MouseButton::id_for_mask(mask),
                    buttons_state: button_state as u16,
                }),
                [id, 0xff, 0x01],
                "mask {:#x}",
                mask
            );
        }
    }

    #[test]
    fn paste_scancode_values_match_scancode_for_logical_key() {
        // For representative characters, verify that translate_paste produces the same
        // press/release codes as scancode_for_logical_key for the corresponding LogicalKey.

        // 'a' -> LogicalKey::Letter('A')
        let paste_result = translate_paste("a").unwrap();
        let key_result = scancode_for_logical_key(LogicalKey::Letter('A')).unwrap();
        assert_eq!(paste_result[0].press, key_result.0);
        assert_eq!(paste_result[0].release, key_result.1);

        // '1' -> LogicalKey::Digit(1)
        let paste_result = translate_paste("1").unwrap();
        let key_result = scancode_for_logical_key(LogicalKey::Digit(1)).unwrap();
        assert_eq!(paste_result[0].press, key_result.0);
        assert_eq!(paste_result[0].release, key_result.1);

        // ' ' -> LogicalKey::Whitespace(WSKey::Space)
        let paste_result = translate_paste(" ").unwrap();
        let key_result = scancode_for_logical_key(LogicalKey::Whitespace(WSKey::Space)).unwrap();
        assert_eq!(paste_result[0].press, key_result.0);
        assert_eq!(paste_result[0].release, key_result.1);

        // '\t' -> LogicalKey::Whitespace(WSKey::Tab)
        let paste_result = translate_paste("\t").unwrap();
        let key_result = scancode_for_logical_key(LogicalKey::Whitespace(WSKey::Tab)).unwrap();
        assert_eq!(paste_result[0].press, key_result.0);
        assert_eq!(paste_result[0].release, key_result.1);

        // '\n' -> LogicalKey::Whitespace(WSKey::Enter)
        let paste_result = translate_paste("\n").unwrap();
        let key_result = scancode_for_logical_key(LogicalKey::Whitespace(WSKey::Enter)).unwrap();
        assert_eq!(paste_result[0].press, key_result.0);
        assert_eq!(paste_result[0].release, key_result.1);
    }

    // Failure policy for malformed messages: which end the channel and
    // which are skipped.

    mod failure_policy {
        use std::sync::{Arc, Mutex};

        use std::time::Duration;

        use crate::channels::PasteFailureKind;
        use shakenfist_spice_protocol::messages::{
            make_message, InputsInit, KeyModifiers, MessageHeader, Ping, ReceiveBuffer, SetAck,
            WireType,
        };
        use shakenfist_spice_protocol::{inputs_client, inputs_server, keyboard_modifiers};

        use crate::lock_keys::LockKeys;
        use tokio::io::AsyncWriteExt;
        use tokio::sync::mpsc;

        use super::super::{InputEvent, InputsChannel, MAX_MESSAGE_BODY};
        use crate::channels::test_support::{loopback, NullTraffic, TestChannelPeers};
        use crate::snapshots::InputsSnapshot;
        use crate::{ByteCounter, LogConfig};

        async fn test_inputs_channel() -> (InputsChannel, TestChannelPeers) {
            test_inputs_channel_with_paste(false).await
        }

        /// A channel whose frontend reported `locks` as the client
        /// keyboard's lock state at connect.
        async fn test_inputs_channel_with_locks(
            locks: Option<LockKeys>,
        ) -> (InputsChannel, TestChannelPeers) {
            let (stream, events, peers) = loopback().await;
            let (_input_tx, input_rx) = mpsc::channel(1);
            let channel = InputsChannel::new(
                stream,
                events,
                input_rx,
                None,
                Arc::new(ByteCounter::new()),
                Arc::new(NullTraffic::new()),
                Arc::new(Mutex::new(InputsSnapshot::default())),
                false,
                LogConfig::default(),
                locks,
            );
            (channel, peers)
        }

        /// A channel whose session was (or was not) started with
        /// `--enable-paste-as-keystrokes`.
        async fn test_inputs_channel_with_paste(
            enable_paste: bool,
        ) -> (InputsChannel, TestChannelPeers) {
            let (stream, events, peers) = loopback().await;
            let (_input_tx, input_rx) = mpsc::channel(1);
            let channel = InputsChannel::new(
                stream,
                events,
                input_rx,
                None,
                Arc::new(ByteCounter::new()),
                Arc::new(NullTraffic::new()),
                Arc::new(Mutex::new(InputsSnapshot::default())),
                enable_paste,
                LogConfig::default(),
                None,
            );
            (channel, peers)
        }

        /// A `PasteText` for request `id`.
        fn paste_request(id: i64) -> InputEvent {
            InputEvent::PasteText {
                text: "ab".to_string(),
                char_delay_ms: 0,
                request_id: Some(crate::channels::RequestId::Int(id)),
                cancel: None,
            }
        }

        /// The reason and kind of the next `PasteFailed` the channel
        /// emitted, and the request it belongs to.
        fn next_paste_failure(
            peers: &mut TestChannelPeers,
        ) -> (String, PasteFailureKind, Option<i64>) {
            while let Ok(event) = peers.events.try_recv() {
                if let crate::channels::ChannelEvent::PasteFailed {
                    reason,
                    kind,
                    request_id,
                } = event
                {
                    let id = match request_id {
                        Some(crate::channels::RequestId::Int(i)) => Some(i),
                        _ => None,
                    };
                    return (reason, kind, id);
                }
            }
            panic!("the channel emitted no PasteFailed");
        }

        // A paste the channel will not type still owes its requester an
        // outcome: a control-socket client told to wait for
        // `paste_completed` or `paste_failed` otherwise waits forever,
        // and the server's in-flight entry is never cleared (#589).
        #[tokio::test]
        async fn a_paste_dropped_because_it_is_not_enabled_is_reported() {
            let (mut channel, mut peers) = test_inputs_channel_with_paste(false).await;
            channel
                .handle_input_event(paste_request(5))
                .await
                .expect("a dropped paste is not an error");
            let (reason, kind, request_id) = next_paste_failure(&mut peers);
            assert_eq!(request_id, Some(5));
            assert_eq!(kind, PasteFailureKind::NotEnabled);
            assert!(
                reason.contains("--enable-paste-as-keystrokes"),
                "the reason should name the flag: {reason}"
            );
            assert!(
                channel.paste_state.is_none(),
                "nothing should be typing after a refused paste"
            );
        }

        #[tokio::test]
        async fn a_paste_dropped_because_one_is_in_flight_is_reported() {
            let (mut channel, mut peers) = test_inputs_channel_with_paste(true).await;
            channel
                .handle_input_event(paste_request(5))
                .await
                .expect("the first paste starts");
            assert!(
                channel.paste_state.is_some(),
                "the first paste should be typing"
            );
            channel
                .handle_input_event(paste_request(6))
                .await
                .expect("a dropped paste is not an error");
            let (reason, kind, request_id) = next_paste_failure(&mut peers);
            assert_eq!(request_id, Some(6), "the failure named the wrong request");
            // What lets the GUI answer a second Ctrl+Alt+V with a note
            // rather than the blocking paste-error window.
            assert_eq!(kind, PasteFailureKind::InProgress);
            assert!(
                reason.contains("already in progress"),
                "the reason should say why: {reason}"
            );
        }

        #[tokio::test]
        async fn short_init_and_key_modifiers_are_ignored() {
            let (mut channel, _peers) = test_inputs_channel().await;
            channel
                .handle_message(inputs_server::INIT, &[0; InputsInit::SIZE - 1])
                .await
                .expect("a short INIT is no error");
            channel
                .handle_message(inputs_server::KEY_MODIFIERS, &[0; KeyModifiers::SIZE - 1])
                .await
                .expect("a short KEY_MODIFIERS is ignored");
        }

        /// Read the lock bitmask from the channel's opening
        /// `KEY_MODIFIERS`, which is the first thing it sends.
        async fn opening_modifiers(locks: Option<LockKeys>) -> u16 {
            let (channel, mut peers) = test_inputs_channel_with_locks(locks).await;
            let _task = tokio::spawn(async move {
                let mut channel = channel;
                channel.run().await
            });
            let mut sent = ReceiveBuffer::new();
            sent.extend_from_slice(
                &peers
                    .read_sent(MessageHeader::SIZE + KeyModifiers::SIZE)
                    .await,
            );
            let opening = sent
                .take_message(MAX_MESSAGE_BODY)
                .expect("a well-formed message")
                .expect("a whole message");
            assert_eq!(opening.header.message_type, inputs_client::KEY_MODIFIERS);
            KeyModifiers::decode(opening.payload()).unwrap().modifiers
        }

        /// The point of #523: the guest is told what the client's
        /// keyboard actually shows, not a fixed guess. A client with
        /// Caps on and Num off must not have Num asserted for it.
        #[tokio::test]
        async fn the_opening_locks_are_the_clients_own() {
            let locks = LockKeys {
                caps_lock: true,
                num_lock: false,
                scroll_lock: false,
            };
            assert_eq!(
                opening_modifiers(Some(locks)).await,
                keyboard_modifiers::CAPS_LOCK
            );
        }

        /// A frontend that cannot read the locks -- headless, a
        /// browser that has not attached, a Wayland session -- must
        /// leave the guest exactly as ryll always did.
        #[tokio::test]
        async fn an_unreadable_lock_state_keeps_the_old_assertion() {
            assert_eq!(opening_modifiers(None).await, keyboard_modifiers::NUM_LOCK);
        }

        /// All three locks on, to show nothing is dropped between the
        /// frontend's answer and the wire.
        #[tokio::test]
        async fn every_lock_reaches_the_wire() {
            let locks = LockKeys {
                caps_lock: true,
                num_lock: true,
                scroll_lock: true,
            };
            assert_eq!(
                opening_modifiers(Some(locks)).await,
                keyboard_modifiers::CAPS_LOCK
                    | keyboard_modifiers::NUM_LOCK
                    | keyboard_modifiers::SCROLL_LOCK
            );
        }

        /// The server applies KEY_MODIFIERS by toggling every lock that
        /// differs from its own record, so ryll sends it once, at open,
        /// and never again. A periodic restatement (the old idle
        /// keepalive) undid locks changed from inside the guest or by
        /// another client (#517).
        #[tokio::test(start_paused = true)]
        async fn an_idle_channel_sends_only_its_opening_key_modifiers() {
            let (channel, mut peers) = test_inputs_channel().await;
            let task = tokio::spawn(async move {
                let mut channel = channel;
                channel.run().await
            });

            let mut sent = ReceiveBuffer::new();
            sent.extend_from_slice(
                &peers
                    .read_sent(MessageHeader::SIZE + KeyModifiers::SIZE)
                    .await,
            );
            let opening = sent
                .take_message(MAX_MESSAGE_BODY)
                .expect("a well-formed message")
                .expect("a whole message");
            assert_eq!(opening.header.message_type, inputs_client::KEY_MODIFIERS);
            assert_eq!(
                KeyModifiers::decode(opening.payload()).unwrap().modifiers,
                keyboard_modifiers::NUM_LOCK
            );

            // A server that reports a lock change, then a long silence.
            let report = make_message(
                inputs_server::KEY_MODIFIERS,
                &(keyboard_modifiers::NUM_LOCK | keyboard_modifiers::CAPS_LOCK).to_le_bytes(),
            );
            peers.peer.write_all(&report).await.unwrap();
            tokio::time::sleep(Duration::from_secs(120)).await;

            let mut byte = [0u8; 1];
            assert!(
                matches!(
                    peers.peer.try_read(&mut byte),
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                ),
                "an idle inputs channel sent something after its opening KEY_MODIFIERS"
            );
            task.abort();
        }

        async fn dispatched_key_modifiers(bits: u16) -> u16 {
            let (mut channel, mut peers) = test_inputs_channel().await;
            channel
                .handle_input_event(InputEvent::KeyModifiers(bits))
                .await
                .expect("the event is sent");
            let mut sent = ReceiveBuffer::new();
            sent.extend_from_slice(
                &peers
                    .read_sent(MessageHeader::SIZE + KeyModifiers::SIZE)
                    .await,
            );
            let msg = sent
                .take_message(MAX_MESSAGE_BODY)
                .expect("a well-formed message")
                .expect("a whole message");
            assert_eq!(msg.header.message_type, inputs_client::KEY_MODIFIERS);
            assert!(sent.take_message(MAX_MESSAGE_BODY).unwrap().is_none());
            KeyModifiers::decode(msg.payload()).unwrap().modifiers
        }

        #[tokio::test]
        async fn key_modifiers_event_sends_one_key_modifiers_message() {
            let bits = keyboard_modifiers::CAPS_LOCK | keyboard_modifiers::SCROLL_LOCK;
            assert_eq!(dispatched_key_modifiers(bits).await, bits);
        }

        #[tokio::test]
        async fn key_modifiers_event_passes_unknown_bits_through() {
            let bits = 0x8000 | keyboard_modifiers::NUM_LOCK;
            assert_eq!(dispatched_key_modifiers(bits).await, bits);
        }

        #[tokio::test]
        async fn short_set_ack_and_ping_end_the_channel() {
            let (mut channel, _peers) = test_inputs_channel().await;
            assert!(channel
                .handle_message(inputs_server::SET_ACK, &[0; SetAck::SIZE - 1])
                .await
                .is_err());
            assert!(channel
                .handle_message(inputs_server::PING, &[0; Ping::SIZE - 1])
                .await
                .is_err());
        }
    }

    // The ack window's accounting: what counts towards it, and whether
    // the throttle it drives ever engages.

    mod motion_accounting {
        use std::sync::{Arc, Mutex};

        use shakenfist_spice_protocol::{inputs_client, inputs_server};
        use tokio::sync::mpsc;

        use super::super::{
            InputEvent, InputsChannel, WedgeCause, MAX_RECENT_EVENTS, MAX_RECENT_MOTION,
            MOTION_ACK_BUNCH,
        };
        use crate::channels::test_support::{loopback, NullTraffic, TestChannelPeers};
        use crate::snapshots::InputsSnapshot;
        use crate::{ByteCounter, LogConfig};

        async fn test_inputs_channel() -> (InputsChannel, TestChannelPeers) {
            let (stream, events, peers) = loopback().await;
            let (_input_tx, input_rx) = mpsc::channel(1);
            let channel = InputsChannel::new(
                stream,
                events,
                input_rx,
                None,
                Arc::new(ByteCounter::new()),
                Arc::new(NullTraffic::new()),
                Arc::new(Mutex::new(InputsSnapshot::default())),
                false,
                LogConfig::default(),
                None,
            );
            (channel, peers)
        }

        async fn click(channel: &mut InputsChannel) {
            for event in [
                InputEvent::MouseDown {
                    button: 1,
                    x: 10,
                    y: 20,
                },
                InputEvent::MouseUp {
                    button: 1,
                    x: 10,
                    y: 20,
                },
            ] {
                channel.handle_input_event(event).await.expect("sent");
            }
        }

        async fn ack(channel: &mut InputsChannel) {
            channel
                .handle_message(inputs_server::MOUSE_MOTION_ACK, &[])
                .await
                .expect("an ack is handled");
        }

        /// The server counts the position sent with each press and
        /// release towards its acks, so ryll must too (#431).
        #[tokio::test]
        async fn a_click_counts_its_two_position_updates() {
            let (mut channel, _peers) = test_inputs_channel().await;
            click(&mut channel).await;
            assert_eq!(channel.motion_count, 2);
        }

        /// Clicks the server has not acknowledged fill the window, and
        /// the next move is throttled. Before #431 the window sat near
        /// zero and the throttle never engaged.
        #[tokio::test]
        async fn unacknowledged_clicks_engage_the_throttle() {
            let (mut channel, _peers) = test_inputs_channel().await;
            for _ in 0..MOTION_ACK_BUNCH {
                click(&mut channel).await;
            }
            assert_eq!(channel.motion_count, MOTION_ACK_BUNCH * 2);

            channel
                .handle_input_event(InputEvent::MouseMove { x: 1, y: 1 })
                .await
                .expect("a throttled move is not an error");
            assert_eq!(
                channel.motion_wedge.drops(),
                1,
                "the move was not throttled"
            );
            assert_eq!(channel.motion_count, MOTION_ACK_BUNCH * 2);
        }

        /// A click is never gated, even with the window full: a click
        /// that does not reach the guest is worse than a burst of
        /// position updates.
        #[tokio::test]
        async fn a_full_window_does_not_gate_a_click() {
            let (mut channel, _peers) = test_inputs_channel().await;
            for _ in 0..=MOTION_ACK_BUNCH {
                click(&mut channel).await;
            }
            assert_eq!(channel.motion_count, MOTION_ACK_BUNCH * 2 + 2);
            assert_eq!(channel.button_state, 0, "the last release was lost");
        }

        /// Each ack drains one bunch of what was sent, clicks
        /// included, and reopens the window to moves.
        #[tokio::test]
        async fn an_ack_drains_a_bunch_and_reopens_the_window() {
            let (mut channel, _peers) = test_inputs_channel().await;
            for _ in 0..MOTION_ACK_BUNCH {
                click(&mut channel).await;
            }
            ack(&mut channel).await;
            assert_eq!(channel.motion_count, MOTION_ACK_BUNCH);

            channel
                .handle_input_event(InputEvent::MouseMove { x: 1, y: 1 })
                .await
                .expect("sent");
            assert_eq!(channel.motion_wedge.drops(), 0, "the move was throttled");
            assert_eq!(channel.motion_count, MOTION_ACK_BUNCH + 1);
        }

        /// A window wedged while nothing at all arrives from the server
        /// is the server stalling, and the warning must not send the
        /// reader off to check the mouse mode (#574).
        #[tokio::test]
        async fn a_wedge_with_the_server_silent_blames_the_server() {
            let (mut channel, _peers) = test_inputs_channel().await;
            for _ in 0..MOTION_ACK_BUNCH {
                click(&mut channel).await;
            }
            assert_eq!(channel.wedge_cause(), WedgeCause::ServerQuiet);
            let warning = channel.wedge_warning(inputs_client::MOUSE_POSITION);
            assert!(
                warning.contains("appears to have stalled"),
                "the warning should blame the server: {warning}"
            );
            assert!(
                !warning.contains("Check the negotiated mouse mode"),
                "the warning should not blame the mouse mode: {warning}"
            );
        }

        /// With other channels still delivering, the server is alive
        /// and ignoring the pointer form ryll sends: the mouse-mode
        /// hint, naming the message and the mode it implies.
        #[tokio::test]
        async fn a_wedge_with_the_server_talking_blames_the_pointer_form() {
            let (mut channel, _peers) = test_inputs_channel().await;
            for _ in 0..MOTION_ACK_BUNCH {
                click(&mut channel).await;
            }
            channel.byte_counter.add(100);
            assert_eq!(channel.wedge_cause(), WedgeCause::PointerIgnored);

            let warning = channel.wedge_warning(inputs_client::MOUSE_POSITION);
            assert!(
                warning.contains("MOUSE_POSITION messages ryll sends in client mouse mode"),
                "{warning}"
            );
            assert!(
                warning.contains("100 bytes since its last ack"),
                "{warning}"
            );
            let warning = channel.wedge_warning(inputs_client::MOUSE_MOTION);
            assert!(
                warning.contains("MOUSE_MOTION messages ryll sends in server mouse mode"),
                "{warning}"
            );
        }

        /// Only traffic since the server's last ack counts: a server
        /// that was busy and then stopped is still a stalled server.
        #[tokio::test]
        async fn traffic_before_the_last_ack_does_not_count() {
            let (mut channel, _peers) = test_inputs_channel().await;
            channel.byte_counter.add(100);
            ack(&mut channel).await;
            assert_eq!(channel.wedge_cause(), WedgeCause::ServerQuiet);
        }

        /// A click followed by a long run of pointer motion keeps the
        /// click in the snapshot: motion ages out of its own ring and
        /// never evicts buttons or keys (#432).
        #[tokio::test]
        async fn motion_does_not_evict_clicks_from_the_snapshot() {
            let (mut channel, _peers) = test_inputs_channel().await;
            channel
                .handle_input_event(InputEvent::KeyDown(0x1E))
                .await
                .expect("sent");
            click(&mut channel).await;
            // Far more moves than either ring holds, each acknowledged
            // as the server would, so none is throttled.
            for i in 0..(MAX_RECENT_EVENTS + MAX_RECENT_MOTION) as u32 {
                channel
                    .handle_input_event(InputEvent::MouseMove { x: i, y: i })
                    .await
                    .expect("sent");
                if i % MOTION_ACK_BUNCH == MOTION_ACK_BUNCH - 1 {
                    ack(&mut channel).await;
                }
            }
            let snap = channel.snapshot.lock().unwrap().clone();
            let kinds: Vec<&str> = snap
                .recent_events
                .iter()
                .map(|e| e.event_type.as_str())
                .collect();
            assert_eq!(kinds, ["KeyDown", "MouseDown", "MouseUp"]);
            assert_eq!(snap.recent_motion.len(), MAX_RECENT_MOTION);
            assert!(snap
                .recent_motion
                .iter()
                .all(|e| e.event_type == "MouseMove"));
            let last = MAX_RECENT_EVENTS + MAX_RECENT_MOTION - 1;
            assert_eq!(snap.recent_motion.back().unwrap().x, last as u32);
        }

        /// The key ring is still bounded by its own cap.
        #[tokio::test]
        async fn the_key_and_button_ring_is_bounded() {
            let (mut channel, _peers) = test_inputs_channel().await;
            for _ in 0..MAX_RECENT_EVENTS {
                click(&mut channel).await;
                ack(&mut channel).await;
            }
            assert_eq!(channel.recent_events.len(), MAX_RECENT_EVENTS);
            assert!(channel.recent_motion.is_empty());
        }
    }
}
