/// WebDAV folder sharing channel handler — SpiceVMC transport
///
/// Handles the SPICE SpiceVMC transport for the WebDAV channel
/// (channel type 11). This carries multiplexed HTTP traffic between
/// the guest's spice-webdavd daemon and the client's embedded WebDAV
/// server. Each mux client gets a DuplexStream pair connecting the
/// mux layer to a per-client hyper/dav-server instance, and three
/// tasks of its own: the dav-server, a reader that carries responses
/// back to the channel task, and a writer that carries requests into
/// the duplex. The channel task never waits for any of them — see
/// `spawn_client_writer` for the cycle that would otherwise close.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt, WriteHalf};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::opcode_counters::OpcodeCounters;
use crate::webdav::mux::{self, MuxDemuxer, MuxFrame};
use crate::webdav::server::WebdavServer;
use crate::{
    ByteCounter, CaptureSink, LogConfig, NotificationEntry, NotificationSource, ShareDirConfig,
    TrafficSink,
};
use shakenfist_spice_protocol::link::SpiceStream;
use shakenfist_spice_protocol::logging::{self, message_names};
use shakenfist_spice_protocol::messages::{
    make_message, Notify as NotifyMessage, Ping, ReceiveBuffer, SetAck, WireType,
};
use shakenfist_spice_protocol::{
    port_server, spicevmc_client, spicevmc_server, warn_once, ChannelType, NotifySeverity,
};

use super::{ChannelEvent, DisconnectReason, EventSink, WebdavCommand, MAX_MESSAGE_BODY};

/// One client id ryll closed, and the channel clock reading at which
/// it was closed. See [`CLOSED_ID_HOLD`].
struct ClosedClient {
    id: i64,
    at: Duration,
}

/// Response data from a per-client reader task back to the main loop.
struct MuxResponse {
    client_id: i64,
    data: Vec<u8>, // empty = client connection finished
}

/// Bytes buffered in each direction of a client's `DuplexStream`
/// before a write to it blocks.
const DUPLEX_BUFFER_BYTES: usize = 65536;

/// Most mux clients served at once, to bound the tasks, duplex buffers
/// and outbound queues a guest can ask the channel to hold.
const MAX_CONCURRENT_CLIENTS: usize = 64;

/// Chunks of request data one client's outbound queue holds before the
/// client is dropped.
///
/// The queue only has to cover the time a client's server task spends
/// on a request before it reads from the duplex again — a disk write,
/// a directory walk, a scheduler hiccup — not to buffer a whole
/// upload: the duplex behind it already holds
/// `DUPLEX_BUFFER_BYTES`. Thirty-two chunks of at most
/// `mux::MAX_MUX_SIZE` bytes each bounds one client at about 2 MiB,
/// and the whole channel at about 128 MiB with
/// `MAX_CONCURRENT_CLIENTS` clients stalled at once — the same order
/// as the 64 MiB this channel already accepts for one compressed
/// message. Deeper would buy a stalled client a longer grace period at
/// a cost a guest can ask for sixty-four times over; shallower would
/// start dropping clients for ordinary disk latency.
const CLIENT_WRITE_QUEUE_DEPTH: usize = 32;

/// Client ids remembered after ryll itself closed them, so that data
/// already in flight for one cannot be read as a new client.
///
/// A close travels to the guest while frames it had already sent are
/// still in the channel's buffer, and those frames carry the middle of
/// an HTTP request. `MAX_CONCURRENT_CLIENTS` ids is more than that
/// in-flight window needs and costs one `i64` each; the oldest is
/// forgotten when a newer close needs the room, and an id is forgotten
/// outright as soon as the guest acknowledges the close with a
/// disconnect frame of its own.
const RECENTLY_CLOSED_IDS: usize = MAX_CONCURRENT_CLIENTS;

/// How long an id ryll closed stays closed when the guest never
/// acknowledges the close.
///
/// The count bound above is not enough on its own, because the guest
/// chooses the ids. spice-webdavd numbers its connections from a
/// per-process counter, so a daemon that restarts -- the channel
/// itself survives it, since the channel is to the SPICE server and
/// not to the daemon -- starts again at the low ids ryll may still be
/// holding, and the first frame of each such connection would be
/// discarded for as long as the id was held. Nothing in the protocol
/// distinguishes that frame from the tail of the request the previous
/// daemon was sending, so the two are told apart by age instead: the
/// tail arrives within one channel buffer's worth of reads, where a
/// daemon restart takes orders of magnitude longer. Five seconds is
/// far longer than the first and far shorter than the second.
///
/// A reused id inside the window still loses its first frames, which
/// `mux_frames_discarded_after_close` counts and
/// `webdav:mux:after_close` logs. It recovers without operator
/// action, either when the guest's own disconnect frame releases the
/// id or when the hold lapses.
const CLOSED_ID_HOLD: Duration = Duration::from_secs(5);

/// How long a mux client may go without a byte in either direction
/// before the channel closes it.
///
/// The SPICE channel is to the SPICE server, not to the guest's
/// `spice-webdavd`, so it survives that daemon's death and a guest
/// reboot. A daemon that dies mid-request leaves its client in
/// `clients` with hyper waiting for the rest of a body that will never
/// arrive, the reader task waiting on the duplex and the writer task
/// waiting on a queue nobody fills: none of the three teardown paths
/// (the guest's own disconnect frame, a finished or refused response,
/// the channel closing) can ever run. Each such client holds three
/// tasks, two `DUPLEX_BUFFER_BYTES` buffers and -- the part an operator
/// sees -- one of the `MAX_CONCURRENT_CLIENTS` slots, so after 64
/// deaths the shared folder stops working until the session
/// reconnects.
///
/// Five minutes rather than a tight bound. A stranded client is silent
/// for ever, so the timeout only has to be finite; what it must not do
/// is reap a live connection that is merely quiet, and the quiet case
/// has no upper bound ryll knows -- `spice-webdavd` holds HTTP
/// keep-alive connections open between requests, and a legitimate pause
/// between a request's head and its body is the guest's to choose.
/// Idleness is measured in both directions, so a slow transfer that is
/// still moving bytes is never idle.
const CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// How often the channel looks for idle clients. The sweep is
/// `CLIENT_IDLE_TIMEOUT`-grained, so the tick only has to be much
/// shorter than that.
const IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(15);

/// Per-client state for a mux-multiplexed HTTP connection.
struct MuxClient {
    /// Bytes of HTTP request data received so far.
    bytes_received: u64,
    /// Session-relative time at which this client last carried a byte
    /// in either direction, for [`CLIENT_IDLE_TIMEOUT`]. Set when the
    /// client is created, since its initial request data is what
    /// creates it. Taken from the traffic sink's clock, the same one
    /// the closed-id window and every published timestamp use.
    last_activity: Duration,
    /// Request data from the guest, on its way to the write half of
    /// the client end of the DuplexStream. The write half belongs to
    /// the writer task rather than to the channel task, for the reason
    /// `spawn_client_writer` gives.
    write_tx: mpsc::Sender<Vec<u8>>,
    /// Handle for the hyper server task.
    server_handle: tokio::task::JoinHandle<()>,
    /// Handle for the response reader task.
    reader_handle: tokio::task::JoinHandle<()>,
    /// Handle for the request writer task.
    writer_handle: tokio::task::JoinHandle<()>,
}

impl MuxClient {
    /// Abort every task this client owns.
    ///
    /// Every teardown path goes through here rather than aborting
    /// handles one at a time, so a task added later cannot be left
    /// running by the one path that forgot it.
    fn abort(self) {
        self.server_handle.abort();
        self.reader_handle.abort();
        self.writer_handle.abort();
    }
}

/// Spawn the task that owns one client's duplex write half and writes
/// the guest's request data into it.
///
/// This write cannot be awaited on the channel task. A client's
/// hyper/dav-server task stops reading its duplex while it is blocked
/// writing a response, and it blocks there when `response_tx` is full
/// — and the channel task is the only thing that drains
/// `response_tx`. Awaiting `write_all` on the channel task therefore
/// closes a cycle: the duplex fills, the channel task blocks in the
/// write, nothing drains the response queue, the client's server task
/// never moves again, and the channel stops answering even a `PING`.
/// Nothing in that cycle times out. With the write on a task of its
/// own the channel task only ever `try_send`s, so a wedged client
/// costs its own queue and nothing else.
fn spawn_client_writer(
    client_id: i64,
    mut write_half: WriteHalf<tokio::io::DuplexStream>,
    mut requests: mpsc::Receiver<Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(data) = requests.recv().await {
            if let Err(e) = write_half.write_all(&data).await {
                warn_once!(
                    "webdav:mux:write_failed",
                    "webdav: failed to write to client {}: {}",
                    client_id,
                    e
                );
                break;
            }
        }
        // Returning drops the write half, which gives hyper EOF — so
        // dropping a client's `write_tx` is enough to end its
        // connection, and the aborts on the teardown paths are a
        // safety net rather than the mechanism.
    })
}

pub struct WebdavChannel {
    stream: SpiceStream,
    events: EventSink,
    webdav_rx: mpsc::Receiver<WebdavCommand>,
    buffer: ReceiveBuffer,
    capture: Option<Arc<dyn CaptureSink>>,
    byte_counter: Arc<ByteCounter>,
    /// See `UsbredirChannel::traffic` — used only for `elapsed()`.
    traffic: Arc<dyn TrafficSink>,
    /// Disconnect-cause snapshot for the webdav channel.
    snapshot: Arc<Mutex<crate::snapshots::WebdavSnapshot>>,
    log_config: LogConfig,

    // BaseChannel ACK state
    ack_generation: u32,
    ack_window: u32,
    message_count: u32,
    last_ack: u32,

    // Statistics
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

    // HTTP / WebDAV specifics.
    http_requests_received: u64,
    http_response_bytes_sent: u64,
    last_request_ts_secs: Option<f64>,
    last_response_ts_secs: Option<f64>,
    decompressed_size_limit_exceeded_count: u64,
    mux_clients_dropped_backpressure: u64,
    mux_frames_discarded_after_close: u64,

    // Sharing state
    shared_dir: Option<ShareDirConfig>,

    // Mux protocol state
    demuxer: MuxDemuxer,
    clients: HashMap<i64, MuxClient>,
    /// Ids ryll closed itself, oldest first. See
    /// [`RECENTLY_CLOSED_IDS`] and [`CLOSED_ID_HOLD`].
    recently_closed: VecDeque<ClosedClient>,
    /// [`CLOSED_ID_HOLD`], as a field so that a test can shorten it
    /// and assert that the hold lapses rather than waiting for it.
    closed_id_hold: Duration,
    /// [`CLIENT_IDLE_TIMEOUT`], a field for the same reason.
    client_idle_timeout: Duration,
    /// [`IDLE_SWEEP_INTERVAL`], a field so that a test can shorten it
    /// and assert that the sweep is wired into the `select!` at all,
    /// rather than only that it works when called by hand.
    idle_sweep_interval: Duration,
    /// Cumulative count of clients closed by the idle sweep.
    mux_clients_reaped_idle: u64,

    // Response channel: per-client reader tasks send
    // response data here for muxing back to the guest.
    response_tx: mpsc::Sender<MuxResponse>,
    response_rx: mpsc::Receiver<MuxResponse>,

    // WebDAV server (None until sharing is started)
    server: Option<WebdavServer>,

    /// See `MainChannel::capture_dropped_count`. WebDAV is not in
    /// `CHANNELS` so the CaptureSink accepts items unconditionally;
    /// this counter therefore stays at zero in normal operation and
    /// only rises if the writer task's queue itself is full. Surfaced
    /// for uniformity with the other channels.
    capture_dropped_count: u64,
}

impl WebdavChannel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream: SpiceStream,
        events: EventSink,
        webdav_rx: mpsc::Receiver<WebdavCommand>,
        auto_share_dir: Option<ShareDirConfig>,
        capture: Option<Arc<dyn CaptureSink>>,
        byte_counter: Arc<ByteCounter>,
        traffic: Arc<dyn TrafficSink>,
        snapshot: Arc<Mutex<crate::snapshots::WebdavSnapshot>>,
        log_config: LogConfig,
    ) -> Self {
        let (response_tx, response_rx) = mpsc::channel(256);
        WebdavChannel {
            stream,
            events,
            webdav_rx,
            buffer: ReceiveBuffer::with_capacity(65536),
            capture,
            byte_counter,
            traffic,
            snapshot,
            log_config,
            ack_generation: 0,
            ack_window: 0,
            message_count: 0,
            last_ack: 0,
            bytes_in: 0,
            bytes_out: 0,
            last_recv_ts_secs: None,
            last_send_ts_secs: None,
            ping_recv_count: 0,
            pong_send_count: 0,
            last_ping_recv_ts_secs: None,
            opcodes: OpcodeCounters::new(message_names::port_server, message_names::port_client),
            http_requests_received: 0,
            http_response_bytes_sent: 0,
            last_request_ts_secs: None,
            last_response_ts_secs: None,
            decompressed_size_limit_exceeded_count: 0,
            mux_clients_dropped_backpressure: 0,
            mux_frames_discarded_after_close: 0,
            shared_dir: auto_share_dir,
            demuxer: MuxDemuxer::new(),
            clients: HashMap::new(),
            recently_closed: VecDeque::new(),
            closed_id_hold: CLOSED_ID_HOLD,
            client_idle_timeout: CLIENT_IDLE_TIMEOUT,
            idle_sweep_interval: IDLE_SWEEP_INTERVAL,
            mux_clients_reaped_idle: 0,
            response_tx,
            response_rx,
            server: None,
            capture_dropped_count: 0,
        }
    }

    /// Run the WebDAV channel event loop. Wraps `run_loop`
    /// so errors propagating out of the inner select! arms
    /// are logged before the task ends — see `MainChannel::run`
    /// for the rationale (including the `Box::pin` reason).
    pub async fn run(&mut self) -> Result<()> {
        let result = Box::pin(self.run_loop()).await;
        match &result {
            Ok(()) => info!("webdav: run loop exited cleanly"),
            Err(e) => error!("webdav: run loop exited with error: {:#}", e),
        }
        result
    }

    async fn run_loop(&mut self) -> Result<()> {
        info!("webdav: channel started");
        self.events.emit(ChannelEvent::WebdavChannelReady).await;

        // A directory given on the command line is shared through the
        // same command the GUI sends, rather than through a second
        // copy of the same twenty lines: `--share-dir-read-only` and
        // the GUI's "share this folder" cannot then drift apart, and
        // one set of tests covers both. `handle_command` re-sets
        // `shared_dir` to what it already holds, and reports a server
        // it cannot build as a `WebdavError` event rather than an
        // error, which is what this block did too.
        if let Some(dir) = self.shared_dir.clone() {
            // Logged here rather than left to `handle_command`,
            // which cannot tell the two provenances apart: a session
            // log or a bug report has to show whether a share came
            // from `--share-dir` or from the operator choosing a
            // folder in the GUI.
            info!("webdav: sharing the --share-dir directory on startup");
            self.handle_command(WebdavCommand::ShareDirectory {
                path: dir.path,
                read_only: dir.read_only,
            })
            .await?;
        }

        // `MissedTickBehavior::Delay` rather than the default burst:
        // a sweep that is late because the channel task was busy has
        // nothing to catch up on, and the clients it looks for have
        // been idle for minutes.
        let mut idle_sweep = tokio::time::interval(self.idle_sweep_interval);
        idle_sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            let webdav_rx = &mut self.webdav_rx;
            let response_rx = &mut self.response_rx;

            tokio::select! {
                // Network read
                result = async {
                    let mut chunk = [0u8; 65536];
                    let n = match &mut self.stream {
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
                    };
                    n.map(|n| (n, chunk))
                } => {
                    let (n, chunk) = result?;
                    if n == 0 {
                        info!("webdav: channel disconnected");
                        self.shutdown_all_clients();
                        self.events.emit(ChannelEvent::Disconnected(ChannelType::Webdav, DisconnectReason::ServerClosed)).await;
                        break;
                    }

                    self.byte_counter.add(n as u64);
                    if let Some(ref c) = self.capture {
                        if !c.packet_received("webdav", &chunk[..n]) {
                            self.capture_dropped_count =
                                self.capture_dropped_count.saturating_add(1);
                        }
                    }
                    self.buffer.extend_from_slice(&chunk[..n]);
                    self.bytes_in += n as u64;
                    self.last_recv_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
                    self.update_snapshot();

                    self.process_messages().await?;
                }

                // Response data from per-client reader tasks
                Some(resp) = response_rx.recv() => {
                    self.handle_response(resp).await?;
                }

                // WebDAV commands from the app
                Some(cmd) = webdav_rx.recv() => {
                    self.handle_command(cmd).await?;
                }

                // Idle-client sweep. The only arm that fires without
                // anything having happened, and the only thing that
                // can free a client whose guest-side daemon died
                // mid-request: see `CLIENT_IDLE_TIMEOUT`.
                _ = idle_sweep.tick() => {
                    let now = self.traffic.elapsed();
                    self.reap_idle_clients(now).await?;
                }
            }
        }

        Ok(())
    }

    // ── SPICE message processing ───────────────────────

    async fn process_messages(&mut self) -> Result<()> {
        while let Some(message) = self.buffer.take_message(MAX_MESSAGE_BODY)? {
            let msg_type = message.header.message_type;

            self.message_count += 1;
            self.handle_message(msg_type, message.payload()).await?;

            if self.ack_window > 0 && self.message_count - self.last_ack >= self.ack_window {
                self.send_ack().await?;
            }
        }

        Ok(())
    }

    async fn handle_message(&mut self, msg_type: u16, payload: &[u8]) -> Result<()> {
        if self.log_config.verbose {
            let msg_type_str = message_names::port_server(msg_type);
            logging::log_message(
                "received",
                "webdav",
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
            spicevmc_server::DATA => {
                self.handle_vmc_data(payload).await?;
            }
            spicevmc_server::COMPRESSED_DATA => {
                self.handle_vmc_compressed_data(payload).await?;
            }
            spicevmc_server::SET_ACK => {
                let set_ack = SetAck::decode(payload).context("malformed SET_ACK")?;
                if self.log_config.verbose {
                    logging::log_detail(&format!(
                        "generation={}, window={}",
                        set_ack.generation, set_ack.window
                    ));
                }
                self.ack_generation = set_ack.generation;
                self.ack_window = set_ack.window;

                let mut ack_payload = Vec::new();
                set_ack.ack_sync().write(&mut ack_payload);
                let response = make_message(spicevmc_client::ACK_SYNC, &ack_payload);
                self.send_with_log(spicevmc_client::ACK_SYNC, &response)
                    .await?;
            }
            spicevmc_server::PING => {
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
                let response = make_message(spicevmc_client::PONG, &pong_payload);
                self.send_with_log(spicevmc_client::PONG, &response).await?;
                self.pong_send_count = self.pong_send_count.saturating_add(1);
            }
            spicevmc_server::NOTIFY => {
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
                        warn!("webdav: server notify (error): {}", message)
                    }
                    NotifySeverity::Warn => {
                        warn!("webdav: server notify (warn): {}", message)
                    }
                    NotifySeverity::Info => {
                        info!("webdav: server notify: {}", message)
                    }
                }
                let mut entry = NotificationEntry::new(
                    severity,
                    NotificationSource::Spice {
                        channel: ChannelType::Webdav,
                        what: notify.what,
                    },
                    message,
                );
                if let Some(v) = notify.visibility_kind() {
                    entry = entry.with_visibility(v);
                }
                self.events.emit(ChannelEvent::Notification(entry)).await;
            }
            port_server::INIT | port_server::EVENT => {
                // The guest's open/closed state. ryll serves WebDAV
                // whenever the mux delivers a request, so neither
                // changes what it does; they are named only so they
                // are counted and logged as known traffic.
            }
            unknown => {
                logging::log_unknown_once("webdav", unknown, payload);
                self.opcodes.note_unknown(unknown);
            }
        }

        Ok(())
    }

    /// Handle raw VMC data from the server (mux frames from the guest).
    async fn handle_vmc_data(&mut self, payload: &[u8]) -> Result<()> {
        self.demuxer.feed(payload);

        while let Some(frame) = self.demuxer.next_frame() {
            self.handle_mux_frame(frame).await?;
        }

        Ok(())
    }

    /// Dispatch a single demuxed mux frame.
    async fn handle_mux_frame(&mut self, frame: MuxFrame) -> Result<()> {
        let now = self.traffic.elapsed();
        if frame.data.is_empty() {
            // Client disconnect. The guest acknowledging a close ryll
            // sent is what frees the id again: nothing more is in
            // flight for it, so a later connection may reuse it.
            self.forget_closed(frame.client_id);
            if let Some(client) = self.clients.remove(&frame.client_id) {
                debug!("webdav: client {} disconnected by guest", frame.client_id);
                // Dropping write_tx ends the writer task, which drops
                // the duplex write half and so causes hyper to see
                // EOF. Abort tasks as a safety net.
                client.abort();
            } else {
                debug!(
                    "webdav: client {} disconnect for unknown client (stale close)",
                    frame.client_id
                );
            }
        } else if let Some(client) = self.clients.get_mut(&frame.client_id) {
            // Existing client — hand the data to its writer task.
            // Never awaited; `spawn_client_writer` says why.
            client.bytes_received += frame.data.len() as u64;
            client.last_activity = now;
            if let Err(e) = client.write_tx.try_send(frame.data) {
                let full = matches!(e, mpsc::error::TrySendError::Full(_));
                let reason = if full {
                    "its request queue is full"
                } else {
                    "its writer task is gone"
                };
                warn_once!(
                    "webdav:mux:client_dropped",
                    "webdav: dropping client {}: {}",
                    frame.client_id,
                    reason
                );
                // Counted for a full queue only. `Closed` means the
                // writer task has already exited, which it does when
                // its write into the duplex fails -- hyper having
                // dropped the read end because dav-server answered and
                // closed while the guest was still sending the request
                // body, as it does for a rejected PUT. That is an
                // ordinary end to a request, not a client falling
                // behind, and a counter the troubleshooting guide
                // reads as backpressure must not carry it.
                if full {
                    self.mux_clients_dropped_backpressure =
                        self.mux_clients_dropped_backpressure.saturating_add(1);
                }
                // The client goes, not the bytes: a gap in the middle
                // of an HTTP request corrupts that request, where
                // closing the connection ends it cleanly and the guest
                // reconnects.
                self.close_client(frame.client_id).await?;
            }
        } else if self.is_closed(frame.client_id) {
            // Data for a client ryll closed itself, which the guest
            // sent before the close reached it. Taken for a new client
            // it would start an HTTP request in the middle, so the
            // bytes are discarded and the id stays closed until the
            // guest's own disconnect frame releases it or the hold
            // lapses -- see [`CLOSED_ID_HOLD`] for which of the two a
            // guest that has reused the id depends on.
            warn_once!(
                "webdav:mux:after_close",
                "webdav: discarding {} bytes for client {}, which ryll has closed",
                frame.data.len(),
                frame.client_id
            );
            self.mux_frames_discarded_after_close =
                self.mux_frames_discarded_after_close.saturating_add(1);
            self.update_snapshot();
        } else {
            // New client — create DuplexStream pair and spawn tasks.
            // The server is cloned out (it wraps an `Arc`) rather than
            // borrowed, so the paths below that refuse the client can
            // still close it towards the guest.
            let Some(server) = self.server.clone() else {
                warn_once!(
                    "webdav:mux:no_share",
                    "webdav: received data for client {} but no directory is shared",
                    frame.client_id
                );
                // Closed rather than ignored: silence leaves the guest
                // holding a connection nothing will ever answer, and
                // re-deciding this for every frame of a request it
                // keeps sending.
                return self.close_client(frame.client_id).await;
            };

            // Cap concurrent clients to prevent resource exhaustion.
            // Checked before any task is spawned, so a rejected client
            // has nothing to tear down.
            if self.clients.len() >= MAX_CONCURRENT_CLIENTS {
                warn_once!(
                    "webdav:mux:client_cap",
                    "webdav: rejecting client {} — too many concurrent clients ({})",
                    frame.client_id,
                    self.clients.len()
                );
                // Closed for the reason the no-share path gives: the
                // guest is told, rather than left waiting on a
                // connection ryll has decided not to serve.
                return self.close_client(frame.client_id).await;
            }

            info!(
                "webdav: new client {} ({} bytes initial data)",
                frame.client_id,
                frame.data.len(),
            );

            let (client_end, server_end) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);
            let (read_half, write_half) = tokio::io::split(client_end);

            // Spawn server task: hyper + dav-server on the server end
            let cid = frame.client_id;
            let server_handle = tokio::spawn(async move {
                if let Err(e) = server.serve_client(server_end).await {
                    debug!("webdav: server task for client {} ended: {}", cid, e);
                }
            });

            // Spawn reader task: reads response bytes from client end,
            // sends them back to the main loop via response_tx
            let tx = self.response_tx.clone();
            let reader_cid = frame.client_id;
            let reader_handle = tokio::spawn(async move {
                let mut read_half = read_half;
                let mut buf = [0u8; 65536];
                loop {
                    match read_half.read(&mut buf).await {
                        Ok(0) | Err(_) => {
                            // Connection closed or error — signal completion
                            tx.send(MuxResponse {
                                client_id: reader_cid,
                                data: vec![],
                            })
                            .await
                            .ok();
                            break;
                        }
                        Ok(n) => {
                            if tx
                                .send(MuxResponse {
                                    client_id: reader_cid,
                                    data: buf[..n].to_vec(),
                                })
                                .await
                                .is_err()
                            {
                                break; // Channel closed, main loop is gone
                            }
                        }
                    }
                }
            });

            // Spawn writer task: owns the duplex write half and writes
            // the guest's request data into it, off the channel task.
            let (write_tx, write_rx) = mpsc::channel(CLIENT_WRITE_QUEUE_DEPTH);
            let writer_handle = spawn_client_writer(frame.client_id, write_half, write_rx);

            let client = MuxClient {
                bytes_received: frame.data.len() as u64,
                last_activity: now,
                write_tx,
                server_handle,
                reader_handle,
                writer_handle,
            };

            // Queue the initial request data. The queue is empty and
            // its writer was spawned a moment ago, so this cannot
            // fail; it is handled rather than unwrapped because the
            // alternative is a client in the map whose first bytes
            // never arrive.
            if let Err(e) = client.write_tx.try_send(frame.data) {
                warn_once!(
                    "webdav:mux:initial_queue",
                    "webdav: failed to queue initial data for client {}: {}",
                    frame.client_id,
                    e
                );
                client.abort();
                // Not in the map yet, so this closes nothing here; it
                // is the guest that has to be told, and the id that
                // has to stay closed.
                return self.close_client(frame.client_id).await;
            }

            self.clients.insert(frame.client_id, client);

            // Count this new connection as an HTTP request received
            // and record when it arrived.
            self.http_requests_received = self.http_requests_received.saturating_add(1);
            self.last_request_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
            self.update_snapshot();
        }

        Ok(())
    }

    /// Handle response data from a per-client reader task.
    async fn handle_response(&mut self, resp: MuxResponse) -> Result<()> {
        if resp.data.is_empty() {
            // Client connection finished — send close frame to guest
            debug!("webdav: client {} finished, sending close", resp.client_id);
            self.close_client(resp.client_id).await?;
        } else {
            let n = resp.data.len() as u64;
            // Before the send, which can take the channel task a
            // while: the client is alive either way, and the sweep
            // measures silence rather than throughput.
            let now = self.traffic.elapsed();
            if let Some(client) = self.clients.get_mut(&resp.client_id) {
                client.last_activity = now;
            }
            self.send_mux_frame(resp.client_id, &resp.data).await?;
            self.http_response_bytes_sent = self.http_response_bytes_sent.saturating_add(n);
            self.last_response_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
            // The send above flushes the snapshot, and it does so
            // before these two are updated — so without a flush here
            // the published byte count and timestamp lag a whole chunk
            // behind, and stay at their initial values altogether for a
            // response that reached the guest in a single chunk.
            self.update_snapshot();
        }
        Ok(())
    }

    async fn handle_vmc_compressed_data(&mut self, payload: &[u8]) -> Result<()> {
        if payload.len() < 5 {
            warn_once!(
                "webdav:compressed_data:short",
                "webdav: compressed_data too short: {} bytes",
                payload.len()
            );
            return Ok(());
        }

        let compression_type = payload[0];
        let uncompressed_size =
            u32::from_le_bytes(payload[1..5].try_into().expect("length checked above")) as usize;
        let compressed = &payload[5..];

        // Cap decompression size to prevent OOM from malicious server
        if uncompressed_size > 64 * 1024 * 1024 {
            warn_once!(
                "webdav:compressed_data:size_cap",
                "webdav: decompressed size {} exceeds limit, dropping",
                uncompressed_size
            );
            self.decompressed_size_limit_exceeded_count = self
                .decompressed_size_limit_exceeded_count
                .saturating_add(1);
            self.update_snapshot();
            return Ok(());
        }

        if self.log_config.verbose {
            logging::log_detail(&format!(
                "type={} uncompressed={} compressed={}",
                compression_type,
                uncompressed_size,
                compressed.len(),
            ));
        }

        match compression_type {
            1 => {
                let decompressed = lz4_flex::decompress(compressed, uncompressed_size)
                    .map_err(|e| anyhow::anyhow!("webdav: LZ4 decompress failed: {}", e))?;
                if decompressed.len() != uncompressed_size {
                    warn_once!(
                        "webdav:compressed_data:size_mismatch",
                        "webdav: LZ4 size mismatch: expected {} got {}",
                        uncompressed_size,
                        decompressed.len(),
                    );
                }
                self.handle_vmc_data(&decompressed).await?;
            }
            0 => {
                self.handle_vmc_data(compressed).await?;
            }
            _ => {
                warn_once!(
                    "webdav:compressed_data:unknown_type",
                    "webdav: unknown compression type {}",
                    compression_type
                );
            }
        }

        Ok(())
    }

    // ── Command handling ──────────────────────────────

    async fn handle_command(&mut self, cmd: WebdavCommand) -> Result<()> {
        match cmd {
            WebdavCommand::ShareDirectory { path, read_only } => {
                let path_str = path.display().to_string();
                match WebdavServer::new(path.clone(), read_only) {
                    Ok(server) => {
                        info!(
                            "webdav: sharing directory: {} (read_only={})",
                            path_str, read_only
                        );
                        self.server = Some(server);
                        self.shared_dir = Some(ShareDirConfig { path, read_only });
                        self.events
                            .emit(ChannelEvent::WebdavSharingStarted {
                                path: path_str,
                                read_only,
                            })
                            .await;
                    }
                    Err(e) => {
                        error!("webdav: failed to create server for {}: {}", path_str, e);
                        self.events
                            .emit(ChannelEvent::WebdavError(format!(
                                "Failed to share {}: {}",
                                path_str, e
                            )))
                            .await;
                    }
                }
            }
            WebdavCommand::StopSharing => {
                info!("webdav: stopped sharing");
                self.shutdown_all_clients();
                self.server = None;
                self.shared_dir = None;
                self.events.emit(ChannelEvent::WebdavSharingStopped).await;
            }
        }
        Ok(())
    }

    // ── Client lifecycle ──────────────────────────────

    /// End one client that ryll, rather than the guest, decided to
    /// stop serving: tear down whatever it still holds for it, tell
    /// the guest the connection has ended, and hold the id closed.
    ///
    /// Every such path goes through here, for the reason
    /// `MuxClient::abort` is one function: a teardown that skipped the
    /// close frame would leave spice-webdavd holding a connection ryll
    /// no longer serves, and the next frame of the request it is still
    /// sending would arrive for an id the channel does not know — a
    /// new client, started from the middle of an HTTP request. The
    /// guest's own disconnect frame is not one of these paths: there
    /// the connection is already gone and there is nothing to tell it.
    ///
    /// The snapshot is published before the send, so a counter a bug
    /// report needs is already out even when it is the send that
    /// fails.
    async fn close_client(&mut self, client_id: i64) -> Result<()> {
        if let Some(client) = self.clients.remove(&client_id) {
            client.abort();
        }
        self.note_closed(client_id);
        self.update_snapshot();
        self.send_mux_close(client_id).await
    }

    /// Remember that ryll closed `client_id`, dropping the oldest id
    /// when the window is full. See [`RECENTLY_CLOSED_IDS`].
    ///
    /// Re-closing an id already held moves it to the back of the
    /// window with a fresh timestamp, so the deque stays ordered by
    /// age and the hold measures time since the most recent close.
    fn note_closed(&mut self, client_id: i64) {
        let at = self.traffic.elapsed();
        self.expire_closed(at);
        self.recently_closed.retain(|closed| closed.id != client_id);
        while self.recently_closed.len() >= RECENTLY_CLOSED_IDS {
            self.recently_closed.pop_front();
        }
        self.recently_closed
            .push_back(ClosedClient { id: client_id, at });
    }

    /// Whether `client_id` is still held closed, so that data for it
    /// is discarded rather than taken for a new client. See
    /// [`CLOSED_ID_HOLD`].
    fn is_closed(&mut self, client_id: i64) -> bool {
        let now = self.traffic.elapsed();
        self.expire_closed(now);
        self.recently_closed
            .iter()
            .any(|closed| closed.id == client_id)
    }

    /// Drop the ids held longer than [`CLOSED_ID_HOLD`]. The deque is
    /// ordered by close time, so the expired ones are a prefix.
    fn expire_closed(&mut self, now: Duration) {
        while let Some(oldest) = self.recently_closed.front() {
            if now.saturating_sub(oldest.at) < self.closed_id_hold {
                break;
            }
            self.recently_closed.pop_front();
        }
    }

    /// The clients that have been silent for longer than
    /// [`CLIENT_IDLE_TIMEOUT`], oldest first.
    ///
    /// Split from the closing so the decision can be tested without
    /// driving the channel's socket, and so the borrow of `clients`
    /// ends before `close_client` needs `&mut self`.
    fn idle_clients(&self, now: Duration) -> Vec<i64> {
        let mut idle: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, client)| {
                now.saturating_sub(client.last_activity) >= self.client_idle_timeout
            })
            .map(|(id, client)| (client.last_activity, *id))
            .collect();
        idle.sort_unstable();
        idle.into_iter().map(|(_, id)| id).collect()
    }

    /// Close every client that has gone quiet for longer than
    /// [`CLIENT_IDLE_TIMEOUT`], freeing its tasks, its buffers and its
    /// concurrent-client slot.
    ///
    /// Closed the same way a finished response is, so the guest is
    /// told and the id is held for [`CLOSED_ID_HOLD`]: a daemon that
    /// is in fact alive and merely silent then reconnects rather than
    /// resuming a request ryll has stopped serving.
    async fn reap_idle_clients(&mut self, now: Duration) -> Result<()> {
        for client_id in self.idle_clients(now) {
            warn_once!(
                "webdav:mux:idle_timeout",
                "webdav: closing client {}, idle for {:?}",
                client_id,
                self.client_idle_timeout
            );
            self.mux_clients_reaped_idle = self.mux_clients_reaped_idle.saturating_add(1);
            self.close_client(client_id).await?;
        }
        Ok(())
    }

    /// Release an id ryll had closed, so a later connection may use
    /// it.
    fn forget_closed(&mut self, client_id: i64) {
        self.recently_closed.retain(|closed| closed.id != client_id);
    }

    /// Abort all client tasks and clear the client map. Reached when
    /// the channel's own socket closes and when the app stops sharing.
    ///
    /// No close frames: the socket-close path has nowhere to send
    /// them, and on `StopSharing` the guest learns from the no-share
    /// path the moment it sends anything for one of these clients.
    ///
    /// The closed-id window goes with them. It exists only to protect
    /// a client that is being torn down from its own request's tail,
    /// and after this there is no client left to protect: every id is
    /// unknown, the no-share path closes whatever the guest keeps
    /// sending, and holding the ids on would only discard the first
    /// frame of each connection a later share serves.
    fn shutdown_all_clients(&mut self) {
        for (cid, client) in self.clients.drain() {
            debug!("webdav: shutting down client {}", cid);
            client.abort();
        }
        self.recently_closed.clear();
    }

    // ── Send helpers ───────────────────────────────────

    /// Send raw bytes wrapped in a SPICEVMC_DATA SPICE message.
    async fn send_data(&mut self, data: &[u8]) -> Result<()> {
        let msg = make_message(spicevmc_client::DATA, data);
        self.send_with_log(spicevmc_client::DATA, &msg).await
    }

    /// Send a mux-framed response to the guest.
    async fn send_mux_frame(&mut self, client_id: i64, data: &[u8]) -> Result<()> {
        let frame = mux::encode_mux_frame(client_id, data);
        self.send_data(&frame).await
    }

    /// Signal to the guest that we are closing a client connection.
    async fn send_mux_close(&mut self, client_id: i64) -> Result<()> {
        self.send_mux_frame(client_id, &[]).await
    }

    // Everything this channel sends goes out through `send_data`
    // uncompressed. There was a `send_compressed_data` here, dead since
    // it was written and wrong if it had ever been called: it framed the
    // payload as `[1][u32 uncompressed_len][compress_prepend_size(data)]`,
    // and `compress_prepend_size` writes a length of its own, so the
    // length went out twice and `handle_vmc_compressed_data` -- which
    // decompresses from byte 5 -- could not read ryll's own output.
    // Removed rather than fixed: it only pays on large GET responses, and
    // only if the server handles `COMPRESSED_DATA` from a client at all,
    // neither of which has been measured. See "WebDAV shares local
    // directory via embedded HTTP server" in docs/design-decisions.md;
    // measure both before writing it again.

    async fn send_ack(&mut self) -> Result<()> {
        let msg = make_message(spicevmc_client::ACK, &[]);
        self.send_with_log(spicevmc_client::ACK, &msg).await?;
        self.last_ack = self.message_count;
        Ok(())
    }

    async fn send_with_log(&mut self, msg_type: u16, data: &[u8]) -> Result<()> {
        if self.log_config.verbose {
            let msg_type_str = message_names::port_client(msg_type);
            let payload_size = data.len().saturating_sub(6) as u32;
            logging::log_message("sent", "webdav", msg_type, msg_type_str, payload_size);
        }
        // Single send path, so this is the only send-count site.
        self.opcodes.record_send(msg_type);
        self.send(data).await
    }

    async fn send(&mut self, data: &[u8]) -> Result<()> {
        if let Some(ref c) = self.capture {
            if !c.packet_sent("webdav", data) {
                self.capture_dropped_count = self.capture_dropped_count.saturating_add(1);
            }
        }
        self.stream.write_all(data).await?;
        self.stream.flush().await?;
        self.bytes_out += data.len() as u64;
        self.last_send_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
        self.update_snapshot();
        Ok(())
    }

    /// Sync local state to the shared snapshot.
    fn update_snapshot(&self) {
        if let Ok(mut snap) = self.snapshot.lock() {
            // Transport common.
            snap.bytes_in = self.bytes_in;
            snap.bytes_out = self.bytes_out;
            snap.last_recv_ts_secs = self.last_recv_ts_secs;
            snap.last_send_ts_secs = self.last_send_ts_secs;
            snap.ping_recv_count = self.ping_recv_count;
            snap.pong_send_count = self.pong_send_count;
            snap.last_ping_recv_ts_secs = self.last_ping_recv_ts_secs;
            snap.writer_dropped_count = self.capture_dropped_count;
            // Baseline additions (4B pattern).
            self.opcodes.publish_into(&mut *snap);
            // HTTP / WebDAV specifics.
            snap.http_requests_received = self.http_requests_received;
            snap.http_response_bytes_sent = self.http_response_bytes_sent;
            snap.active_session_count = self.clients.len() as u32;
            snap.last_request_ts_secs = self.last_request_ts_secs;
            snap.last_response_ts_secs = self.last_response_ts_secs;
            snap.decompressed_size_limit_exceeded_count =
                self.decompressed_size_limit_exceeded_count;
            snap.mux_clients_dropped_backpressure = self.mux_clients_dropped_backpressure;
            snap.mux_clients_reaped_idle = self.mux_clients_reaped_idle;
            snap.mux_frames_discarded_after_close = self.mux_frames_discarded_after_close;
        }
    }
}

#[cfg(any(test, feature = "harness"))]
impl crate::channels::test_support::HarnessDispatch for WebdavChannel {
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
    use std::time::Duration;

    use tokio::io::AsyncReadExt;

    use super::*;
    use crate::channels::test_support::{loopback, NullTraffic, TestChannelPeers};
    use crate::snapshots::WebdavSnapshot;
    use crate::webdav::mux::encode_mux_frame;
    use crate::ShareDirConfig;
    use shakenfist_spice_protocol::messages::MessageHeader;

    /// How long a test waits for the hyper task to answer. Generous
    /// because CI is slow, not because anything here is slow: the
    /// whole exchange is in-process over a `DuplexStream`.
    const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);

    /// A channel sharing `dir`, with the peer end of its socket and
    /// the command sender the GUI would hold.
    ///
    /// A convenience over `channel_with_share`, which establishes the
    /// share and documents which production path it takes.
    async fn channel_sharing(
        dir: &std::path::Path,
        read_only: bool,
    ) -> (WebdavChannel, TestChannelPeers, mpsc::Sender<WebdavCommand>) {
        channel_with_share(Some(ShareDirConfig {
            path: dir.to_path_buf(),
            read_only,
        }))
        .await
    }

    /// A channel with `share` as its `--share-dir` configuration, if
    /// any, already serving.
    ///
    /// The share is established through the production
    /// `ShareDirectory` command -- the same one `run_loop` issues for
    /// `--share-dir` on startup, and the one the GUI sends when the
    /// operator shares a folder -- so both provenances are covered by
    /// every test that shares a directory here. Setting
    /// `channel.server` directly instead would be a copy of the code
    /// under test; see the comment on the call below.
    async fn channel_with_share(
        share: Option<ShareDirConfig>,
    ) -> (WebdavChannel, TestChannelPeers, mpsc::Sender<WebdavCommand>) {
        let (stream, events, peers) = loopback().await;
        let (cmd_tx, cmd_rx) = mpsc::channel(4);
        let mut channel = WebdavChannel::new(
            stream,
            events,
            cmd_rx,
            share.clone(),
            None,
            Arc::new(ByteCounter::new()),
            Arc::new(NullTraffic::new()),
            Arc::new(Mutex::new(WebdavSnapshot::default())),
            LogConfig::default(),
        );
        // Share through the production command, which is what
        // `run_loop` does with `auto_share_dir` on startup. Setting
        // `channel.server` here instead would be a copy of the code
        // under test: a mutation check caught exactly that, by
        // breaking the `read_only` argument on the real path while
        // every test went on passing.
        if let Some(cfg) = share {
            channel
                .handle_command(WebdavCommand::ShareDirectory {
                    path: cfg.path,
                    read_only: cfg.read_only,
                })
                .await
                .expect("sharing a readable directory is not an error");
            assert!(
                channel.server.is_some(),
                "the share should have produced a server"
            );
        }
        (channel, peers, cmd_tx)
    }

    /// Hand the channel one mux frame, the way the server delivers
    /// one: a `SPICEVMC_DATA` message whose body is the frame.
    async fn feed_mux_frame(channel: &mut WebdavChannel, client_id: i64, data: &[u8]) {
        let frame = encode_mux_frame(client_id, data);
        channel
            .handle_message(spicevmc_server::DATA, &frame)
            .await
            .expect("a mux frame is not an error");
    }

    /// Run the channel's response pump until the client's connection
    /// finishes, as `run_loop`'s `select!` arm would.
    ///
    /// Returns once the reader task has reported EOF, which is the
    /// point at which the channel has sent the close frame.
    async fn pump_until_client_finishes(channel: &mut WebdavChannel, client_id: i64) {
        pump_until_clients_finish(channel, &[client_id]).await;
    }

    /// The same, for several clients at once.
    ///
    /// Taking the whole set matters: the clients finish in whatever
    /// order their tasks are scheduled, so pumping for one and then
    /// the other would consume the second's end-of-connection marker
    /// inside the first call and then wait forever for it in the
    /// second.
    async fn pump_until_clients_finish(channel: &mut WebdavChannel, client_ids: &[i64]) {
        let mut waiting: Vec<i64> = client_ids.to_vec();
        let pump = async {
            while !waiting.is_empty() {
                let resp = channel
                    .response_rx
                    .recv()
                    .await
                    .expect("the channel holds a response sender, so this cannot close");
                if resp.data.is_empty() {
                    waiting.retain(|id| *id != resp.client_id);
                }
                channel
                    .handle_response(resp)
                    .await
                    .expect("writing a response to the socket");
            }
        };
        tokio::time::timeout(RESPONSE_TIMEOUT, pump)
            .await
            .unwrap_or_else(|_| {
                panic!("clients {:?} did not finish inside the timeout", client_ids)
            });
    }

    /// Handle exactly one non-empty response, for a client the test
    /// does not expect to close.
    async fn pump_one_response(channel: &mut WebdavChannel) {
        let pump = async {
            let resp = channel
                .response_rx
                .recv()
                .await
                .expect("the channel holds a response sender, so this cannot close");
            assert!(
                !resp.data.is_empty(),
                "expected response data, got the end-of-connection marker"
            );
            channel
                .handle_response(resp)
                .await
                .expect("writing a response to the socket");
        };
        tokio::time::timeout(RESPONSE_TIMEOUT, pump)
            .await
            .expect("a response should arrive inside the timeout");
    }

    /// Every mux frame the channel wrote to its socket, up to and
    /// including the close frame of each of `closes` clients.
    ///
    /// The close frame rather than a frame count, because the count
    /// is not ours to predict: hyper decides how many writes a
    /// response takes, so headers and body may reach the socket as
    /// one frame or as several. Callers have already run
    /// `pump_until_clients_finish`, so every close frame is on the
    /// wire before the first read here. Use `mux_frames_sent` for a
    /// client that stays open and so sends none.
    async fn mux_frames_until_close(peers: &mut TestChannelPeers, closes: usize) -> Vec<MuxFrame> {
        read_mux_frames(peers, |frames| {
            frames.iter().filter(|f| f.data.is_empty()).count() >= closes
        })
        .await
    }

    /// The first `expected` mux frames, for a keep-alive client that
    /// sends no close frame to stop at.
    async fn mux_frames_sent(peers: &mut TestChannelPeers, expected: usize) -> Vec<MuxFrame> {
        read_mux_frames(peers, |frames| frames.len() >= expected).await
    }

    /// Read SPICE messages off the peer socket until `done` is
    /// satisfied, returning the mux frames they carried.
    ///
    /// Reads whole SPICE messages, asserts each is a
    /// `SPICEVMC_DATA`, and demuxes their bodies -- so the framing
    /// the guest has to parse is what the assertions see, rather than
    /// the channel's internal calls.
    async fn read_mux_frames(
        peers: &mut TestChannelPeers,
        done: impl Fn(&[MuxFrame]) -> bool,
    ) -> Vec<MuxFrame> {
        let read = async {
            let mut demuxer = MuxDemuxer::new();
            let mut frames: Vec<MuxFrame> = Vec::new();
            while !done(&frames) {
                let mut header = [0u8; MessageHeader::SIZE];
                peers
                    .peer
                    .read_exact(&mut header)
                    .await
                    .expect("the channel sent a message header");
                let header = MessageHeader::read(&header).expect("a well-formed header");
                assert_eq!(
                    header.message_type,
                    spicevmc_client::DATA,
                    "the channel should only ever send mux data here"
                );
                let mut body = vec![0u8; header.message_size as usize];
                peers
                    .peer
                    .read_exact(&mut body)
                    .await
                    .expect("the channel sent the body it declared");
                demuxer.feed(&body);
                while let Some(frame) = demuxer.next_frame() {
                    frames.push(frame);
                }
            }
            assert_eq!(
                demuxer.buffered(),
                0,
                "the channel left a partial mux frame on the wire"
            );
            frames
        };
        tokio::time::timeout(RESPONSE_TIMEOUT, read)
            .await
            .expect("the channel should have sent its frames inside the timeout")
    }

    /// The bytes of every non-empty frame, concatenated: one HTTP
    /// response as the guest would reassemble it.
    fn http_response(frames: &[MuxFrame], client_id: i64) -> String {
        let mut out = Vec::new();
        for frame in frames {
            assert_eq!(
                frame.client_id, client_id,
                "a frame came back for the wrong client"
            );
            out.extend_from_slice(&frame.data);
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// A GET for a shared file comes back through the mux, followed
    /// by a close frame.
    ///
    /// This is the end-to-end path the plan promised and never got: a
    /// `SPICEVMC_DATA` message in, the file's bytes out in mux
    /// frames, and the empty frame that tells the guest the
    /// connection is done. `webdav/server.rs` already tested the
    /// dav-server half over a bare `DuplexStream`; what was untested
    /// is everything this channel does around it -- the demuxer, the
    /// per-client duplex and tasks, the response route back, and the
    /// framing on the way out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_get_through_the_mux_serves_the_shared_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("hello.txt"), b"world").expect("write the fixture");

        let (mut channel, mut peers, _cmd_tx) = channel_sharing(dir.path(), false).await;

        feed_mux_frame(
            &mut channel,
            7,
            b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(
            channel.clients.len(),
            1,
            "the first frame for a client should create it"
        );
        assert_eq!(
            channel.http_requests_received, 1,
            "a new client counts as a request received"
        );

        pump_until_client_finishes(&mut channel, 7).await;

        // The response, in however many frames hyper wrote it, and
        // then the close frame.
        let frames = mux_frames_until_close(&mut peers, 1).await;
        let close = frames.last().expect("there is at least one frame");
        assert!(
            close.data.is_empty(),
            "the last frame should be the close frame, got {} bytes",
            close.data.len()
        );
        assert_eq!(close.client_id, 7, "the close frame named another client");

        let body = http_response(&frames, 7);
        assert!(
            body.starts_with("HTTP/1.1 200"),
            "expected a 200 for a shared file, got: {}",
            body.lines().next().unwrap_or("")
        );
        assert!(
            body.ends_with("world"),
            "the file's contents should be the response body: {:?}",
            body
        );
        assert!(
            !channel.clients.contains_key(&7),
            "a finished client should be forgotten"
        );
    }

    /// A PROPFIND lists the shared directory.
    ///
    /// PROPFIND is the request a mounted share actually makes first,
    /// and the one whose `Depth` handling distinguishes a working
    /// share from an empty one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_propfind_lists_the_shared_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("listed.txt"), b"contents").expect("write the fixture");

        let (mut channel, mut peers, _cmd_tx) = channel_sharing(dir.path(), false).await;

        feed_mux_frame(
            &mut channel,
            1,
            b"PROPFIND / HTTP/1.1\r\nHost: localhost\r\nDepth: 1\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        pump_until_client_finishes(&mut channel, 1).await;

        let frames = mux_frames_until_close(&mut peers, 1).await;
        let body = http_response(&frames, 1);
        assert!(
            body.starts_with("HTTP/1.1 207"),
            "PROPFIND should answer 207 Multi-Status, got: {}",
            body.lines().next().unwrap_or("")
        );
        assert!(
            body.contains("listed.txt"),
            "the listing should name the file in the share: {:?}",
            body
        );
    }

    /// A PUT into a read-only share is refused, and writes nothing.
    ///
    /// `--share-dir-read-only` is a promise about the host's files,
    /// so it is worth pinning through the channel and not only
    /// against the handler: the flag reaches `WebdavServer::new`
    /// through two layers, and a share created with the wrong
    /// argument would still serve GETs perfectly.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_put_into_a_read_only_share_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocked = dir.path().join("blocked.txt");

        let (mut channel, mut peers, _cmd_tx) = channel_sharing(dir.path(), true).await;

        feed_mux_frame(
            &mut channel,
            2,
            b"PUT /blocked.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 4\r\n\r\ndata",
        )
        .await;
        pump_until_client_finishes(&mut channel, 2).await;

        let frames = mux_frames_until_close(&mut peers, 1).await;
        let body = http_response(&frames, 2);
        let status = body.lines().next().unwrap_or("").to_string();
        assert!(
            status.starts_with("HTTP/1.1 403") || status.starts_with("HTTP/1.1 405"),
            "a read-only share should refuse a PUT, got: {}",
            status
        );
        assert!(
            !blocked.exists(),
            "a refused PUT must not leave a file behind"
        );
    }

    /// Stopping the share tears down the client that was mid-request.
    ///
    /// The GUI's "stop sharing" has to end connections as well as
    /// stop answering new ones, or the guest keeps a mount pointing
    /// at a directory the operator has just withdrawn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stop_sharing_tears_down_a_live_client() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("hello.txt"), b"world").expect("write the fixture");

        let (mut channel, _peers, _cmd_tx) = channel_sharing(dir.path(), false).await;

        // A request that is deliberately incomplete: no blank line,
        // so hyper is still waiting for the rest of the headers and
        // the client stays open.
        feed_mux_frame(&mut channel, 3, b"GET /hello.txt HTTP/1.1\r\n").await;
        assert_eq!(channel.clients.len(), 1, "the client should be open");

        channel
            .handle_command(WebdavCommand::StopSharing)
            .await
            .expect("stopping a share is not an error");

        assert!(
            channel.clients.is_empty(),
            "stopping the share should drop every client"
        );
        assert!(
            channel.server.is_none(),
            "stopping the share should drop the server"
        );
        assert!(
            channel.shared_dir.is_none(),
            "stopping the share should forget the directory"
        );

        // And a request arriving afterwards is answered by nothing
        // rather than by a server that is no longer shared.
        feed_mux_frame(
            &mut channel,
            4,
            b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(
            channel.clients.is_empty(),
            "no client should be created once the share has stopped"
        );
    }

    /// Data before anything is shared creates no client.
    ///
    /// The guest's daemon connects when it likes, which can be before
    /// the operator has picked a directory. The frame is dropped with
    /// a warning; what matters is that it does not build a client
    /// with no server behind it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn data_before_a_directory_is_shared_creates_no_client() {
        let (mut channel, _peers, _cmd_tx) = channel_with_share(None).await;

        feed_mux_frame(
            &mut channel,
            5,
            b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;

        assert!(
            channel.clients.is_empty(),
            "a frame with nothing shared should create no client"
        );
        assert_eq!(
            channel.http_requests_received, 0,
            "a dropped frame is not a request served"
        );
    }

    /// The guest's own close frame drops the client.
    ///
    /// A zero-length frame is how the guest says a connection has
    /// gone. The channel has to forget it, or the next client reusing
    /// that id writes into a dead duplex.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_close_frame_from_the_guest_drops_the_client() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("hello.txt"), b"world").expect("write the fixture");

        let (mut channel, _peers, _cmd_tx) = channel_sharing(dir.path(), false).await;

        feed_mux_frame(&mut channel, 6, b"GET /hello.txt HTTP/1.1\r\n").await;
        assert_eq!(channel.clients.len(), 1, "the client should be open");

        feed_mux_frame(&mut channel, 6, b"").await;
        assert!(
            channel.clients.is_empty(),
            "an empty frame should close the client"
        );

        // A close for a client that was never opened is ignored
        // rather than an error -- a stale close can arrive after
        // either side has already torn the client down.
        feed_mux_frame(&mut channel, 99, b"").await;
        assert!(channel.clients.is_empty());
    }

    /// A request split across two mux frames is reassembled.
    ///
    /// The demuxer has its own tests for frame boundaries, but
    /// nothing checked that a request arriving in pieces reaches the
    /// server as one: the second frame takes the
    /// existing-client branch, which writes into the duplex rather
    /// than creating anything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_request_split_across_frames_is_served_as_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("split.txt"), b"halves").expect("write the fixture");

        let (mut channel, mut peers, _cmd_tx) = channel_sharing(dir.path(), false).await;

        feed_mux_frame(&mut channel, 8, b"GET /split.txt HTTP/1.1\r\n").await;
        feed_mux_frame(
            &mut channel,
            8,
            b"Host: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(
            channel.clients.len(),
            1,
            "the second frame should go to the same client, not a new one"
        );
        assert_eq!(
            channel.http_requests_received, 1,
            "two frames of one request are one request"
        );

        pump_until_client_finishes(&mut channel, 8).await;

        let frames = mux_frames_until_close(&mut peers, 1).await;
        let body = http_response(&frames, 8);
        assert!(
            body.starts_with("HTTP/1.1 200") && body.ends_with("halves"),
            "the reassembled request should be served: {:?}",
            body
        );
    }

    /// Two mux frames packed into one `SPICEVMC_DATA` message both
    /// arrive, at the clients they name.
    ///
    /// The mux exists to carry more than one connection, and the
    /// server is free to pack several frames into one message. Until
    /// now nothing drove two clients through this channel at all.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_clients_in_one_message_are_both_served() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.txt"), b"alpha").expect("write a");
        std::fs::write(dir.path().join("b.txt"), b"bravo").expect("write b");

        let (mut channel, mut peers, _cmd_tx) = channel_sharing(dir.path(), false).await;

        let mut packed = encode_mux_frame(
            10,
            b"GET /a.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        packed.extend_from_slice(&encode_mux_frame(
            11,
            b"GET /b.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        ));
        channel
            .handle_message(spicevmc_server::DATA, &packed)
            .await
            .expect("two frames in one message is not an error");

        assert_eq!(
            channel.clients.len(),
            2,
            "both frames should have created a client"
        );
        assert_eq!(channel.http_requests_received, 2);

        pump_until_clients_finish(&mut channel, &[10, 11]).await;

        // One close frame per client, so both responses are complete
        // by the time the second arrives.
        let frames = mux_frames_until_close(&mut peers, 2).await;
        let mut alpha = Vec::new();
        let mut bravo = Vec::new();
        for frame in &frames {
            match frame.client_id {
                10 => alpha.extend_from_slice(&frame.data),
                11 => bravo.extend_from_slice(&frame.data),
                other => panic!("a frame came back for client {}", other),
            }
        }
        let alpha = String::from_utf8_lossy(&alpha);
        let bravo = String::from_utf8_lossy(&bravo);
        assert!(
            alpha.ends_with("alpha"),
            "client 10 should have been served a.txt: {:?}",
            alpha
        );
        assert!(
            bravo.ends_with("bravo"),
            "client 11 should have been served b.txt: {:?}",
            bravo
        );
    }
    /// A keep-alive client stays open after its response.
    ///
    /// This is what a mounted share actually does: one connection,
    /// many requests. The channel must answer and leave the client in
    /// place -- tearing it down after the first response would make
    /// every subsequent request open a new connection, and treating
    /// the absence of an EOF as a stall would wedge the channel.
    ///
    /// It is also the behaviour that makes `Connection: close`
    /// necessary in the tests above, so it is pinned rather than left
    /// as a remark in a helper's comment.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_keep_alive_client_stays_open_after_its_response() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("hello.txt"), b"world").expect("write the fixture");

        let (mut channel, mut peers, _cmd_tx) = channel_sharing(dir.path(), false).await;

        // No `Connection: close`, so hyper holds the connection open.
        feed_mux_frame(
            &mut channel,
            12,
            b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        pump_one_response(&mut channel).await;

        let frames = mux_frames_sent(&mut peers, 1).await;
        let body = http_response(&frames, 12);
        assert!(
            body.starts_with("HTTP/1.1 200"),
            "the request should still be answered: {:?}",
            body
        );
        assert!(
            frames.iter().all(|f| !f.data.is_empty()),
            "a keep-alive client should not have been sent a close frame"
        );
        assert!(
            channel.clients.contains_key(&12),
            "a keep-alive client should still be open for its next request"
        );
    }
    /// A compressed mux frame reaches the server, and an oversized
    /// one is refused and counted.
    ///
    /// The channel accepts `SPICEVMC_COMPRESSED_DATA` from the guest
    /// and caps what it will decompress at 64 MiB, which is the only
    /// thing standing between a hostile declared size and an
    /// allocation of that size. Nothing exercised either half: not
    /// the LZ4 path a real guest's daemon uses, and not the cap.
    ///
    /// The frame is compressed with plain `lz4_flex::compress`,
    /// because that is what `handle_vmc_compressed_data` decompresses
    /// -- `decompress(&payload[5..], size)` wants the bare block,
    /// with the uncompressed size carried in the header rather than
    /// in front of the block. #777 is about the send side writing
    /// that length twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_compressed_frame_is_served_and_an_oversized_one_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("zipped.txt"), b"squeezed").expect("write the fixture");

        let (mut channel, mut peers, _cmd_tx) = channel_sharing(dir.path(), false).await;

        // An oversized declaration first, so the test also pins that
        // a refusal leaves the channel able to serve what follows.
        let mut oversized = vec![1u8];
        oversized.extend_from_slice(&(64 * 1024 * 1024u32 + 1).to_le_bytes());
        oversized.extend_from_slice(&lz4_flex::compress(b"ignored"));
        channel
            .handle_message(spicevmc_server::COMPRESSED_DATA, &oversized)
            .await
            .expect("an oversized frame is dropped, not an error");
        assert_eq!(
            channel.decompressed_size_limit_exceeded_count, 1,
            "the refusal should be counted for the bug report"
        );
        assert!(
            channel.clients.is_empty(),
            "nothing should have been decompressed, so no client"
        );

        let frame = encode_mux_frame(
            13,
            b"GET /zipped.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        let mut compressed = vec![1u8];
        compressed.extend_from_slice(&(frame.len() as u32).to_le_bytes());
        compressed.extend_from_slice(&lz4_flex::compress(&frame));
        channel
            .handle_message(spicevmc_server::COMPRESSED_DATA, &compressed)
            .await
            .expect("a compressed frame is not an error");
        assert_eq!(
            channel.clients.len(),
            1,
            "the decompressed frame should have created a client"
        );

        pump_until_client_finishes(&mut channel, 13).await;
        let frames = mux_frames_until_close(&mut peers, 1).await;
        let body = http_response(&frames, 13);
        assert!(
            body.starts_with("HTTP/1.1 200") && body.ends_with("squeezed"),
            "a compressed request should be served like any other: {:?}",
            body
        );
    }

    /// The GUI's "share this directory" command starts serving it.
    ///
    /// `ShareDirectory` is the path every interactive share takes,
    /// and the tests above issue it on a channel that already holds
    /// a `--share-dir` configuration. Here it arrives on a channel
    /// that was sharing nothing, which is what the GUI does, and the
    /// command's own effects are pinned individually: a server
    /// appears, the directory is remembered, the GUI is told, and a
    /// request that would have been dropped a moment earlier is now
    /// served.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_share_directory_command_starts_serving() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("shared.txt"), b"later").expect("write the fixture");

        let (mut channel, mut peers, _cmd_tx) = channel_with_share(None).await;

        channel
            .handle_command(WebdavCommand::ShareDirectory {
                path: dir.path().to_path_buf(),
                read_only: false,
            })
            .await
            .expect("sharing a readable directory is not an error");

        assert!(channel.server.is_some(), "the server should now exist");
        let shared = channel
            .shared_dir
            .as_ref()
            .expect("the directory should be remembered");
        assert_eq!(shared.path, dir.path());
        assert!(!shared.read_only);

        match peers.events.try_recv() {
            Ok(ChannelEvent::WebdavSharingStarted { path, read_only }) => {
                assert_eq!(path, dir.path().display().to_string());
                assert!(!read_only);
            }
            other => panic!("expected WebdavSharingStarted, got {:?}", other),
        }

        feed_mux_frame(
            &mut channel,
            14,
            b"GET /shared.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        pump_until_client_finishes(&mut channel, 14).await;
        let frames = mux_frames_until_close(&mut peers, 1).await;
        assert!(
            http_response(&frames, 14).ends_with("later"),
            "the newly shared directory should serve its files"
        );
    }
}

#[cfg(test)]
/// Tests of the per-client writer task, which keeps a client whose stream nobody reads
/// from stopping the channel.
mod client_writer_tests {
    use std::future::pending;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::io::AsyncWriteExt;
    use tokio::sync::mpsc;

    use super::{
        mux, spawn_client_writer, MuxClient, MuxResponse, WebdavChannel, WebdavServer,
        CLIENT_WRITE_QUEUE_DEPTH, CLOSED_ID_HOLD, DUPLEX_BUFFER_BYTES, MAX_CONCURRENT_CLIENTS,
    };
    use crate::channels::test_support::{loopback, NullTraffic, TestChannelPeers};
    use crate::channels::WebdavCommand;
    use crate::snapshots::WebdavSnapshot;
    use crate::{ByteCounter, LogConfig};
    use shakenfist_spice_protocol::logging;
    use shakenfist_spice_protocol::messages::{MessageHeader, Ping, Pong, WireType};
    use shakenfist_spice_protocol::{spicevmc_client, spicevmc_server};

    /// Anything that may have to wait for a task to be scheduled, so a
    /// test that would otherwise hang fails with its own message
    /// instead. Only ever reached on failure, so the length costs
    /// nothing in the passing case.
    const TEST_TIMEOUT: Duration = Duration::from_secs(10);

    /// A channel sharing an empty temporary directory, its snapshot,
    /// the directory, and the peers that keep it alive.
    async fn channel_with_empty_share() -> (
        WebdavChannel,
        Arc<Mutex<WebdavSnapshot>>,
        tempfile::TempDir,
        TestChannelPeers,
    ) {
        let dir = tempfile::tempdir().expect("a temporary directory to share");
        let (stream, events, peers) = loopback().await;
        let (_webdav_tx, webdav_rx) = mpsc::channel(8);
        let snapshot = Arc::new(Mutex::new(WebdavSnapshot::default()));
        let mut channel = WebdavChannel::new(
            stream,
            events,
            webdav_rx,
            None,
            None,
            Arc::new(ByteCounter::new()),
            Arc::new(NullTraffic::new()),
            Arc::clone(&snapshot),
            LogConfig::default(),
        );
        channel.server =
            Some(WebdavServer::new(dir.path().to_path_buf(), false).expect("serve the directory"));
        (channel, snapshot, dir, peers)
    }

    /// Set when the task holding it is dropped, which is what
    /// `JoinHandle::abort` does to a task parked on `pending()`.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// One installed client's three tasks, each as a flag that becomes
    /// true once that task has been dropped.
    struct ClientTaskFlags {
        server: Arc<AtomicBool>,
        reader: Arc<AtomicBool>,
        writer: Arc<AtomicBool>,
    }

    impl ClientTaskFlags {
        fn all_aborted(&self) -> bool {
            self.server.load(Ordering::SeqCst)
                && self.reader.load(Ordering::SeqCst)
                && self.writer.load(Ordering::SeqCst)
        }

        fn any_aborted(&self) -> bool {
            self.server.load(Ordering::SeqCst)
                || self.reader.load(Ordering::SeqCst)
                || self.writer.load(Ordering::SeqCst)
        }
    }

    /// A task that never finishes and sets `flag` when it is dropped.
    fn parked_task(flag: &Arc<AtomicBool>) -> tokio::task::JoinHandle<()> {
        let guard = DropFlag(Arc::clone(flag));
        tokio::spawn(async move {
            let _guard = guard;
            pending::<()>().await
        })
    }

    /// Install a client whose three tasks are parked forever, so that
    /// what a teardown path aborts is observable. The writer stand-in
    /// holds the queue's receiver without ever reading it, so the queue
    /// fills after exactly `CLIENT_WRITE_QUEUE_DEPTH` chunks.
    fn install_parked_client(channel: &mut WebdavChannel, client_id: i64) -> ClientTaskFlags {
        let flags = ClientTaskFlags {
            server: Arc::new(AtomicBool::new(false)),
            reader: Arc::new(AtomicBool::new(false)),
            writer: Arc::new(AtomicBool::new(false)),
        };
        let (write_tx, write_rx) = mpsc::channel(CLIENT_WRITE_QUEUE_DEPTH);
        let writer_guard = DropFlag(Arc::clone(&flags.writer));
        let writer_handle = tokio::spawn(async move {
            let _guard = writer_guard;
            let _queue = write_rx;
            pending::<()>().await
        });
        channel.clients.insert(
            client_id,
            MuxClient {
                bytes_received: 0,
                last_activity: Duration::ZERO,
                write_tx,
                server_handle: parked_task(&flags.server),
                reader_handle: parked_task(&flags.reader),
                writer_handle,
            },
        );
        flags
    }

    /// Install a client whose request queue is already closed, which
    /// is what a writer task that has exited leaves behind: the
    /// receiver is dropped here rather than held by a parked stand-in,
    /// so the next `try_send` fails with `Closed` rather than `Full`.
    fn install_client_with_a_gone_writer(
        channel: &mut WebdavChannel,
        client_id: i64,
    ) -> ClientTaskFlags {
        let flags = ClientTaskFlags {
            server: Arc::new(AtomicBool::new(false)),
            reader: Arc::new(AtomicBool::new(false)),
            writer: Arc::new(AtomicBool::new(false)),
        };
        let (write_tx, write_rx) = mpsc::channel(CLIENT_WRITE_QUEUE_DEPTH);
        drop(write_rx);
        channel.clients.insert(
            client_id,
            MuxClient {
                bytes_received: 0,
                last_activity: Duration::ZERO,
                write_tx,
                server_handle: parked_task(&flags.server),
                reader_handle: parked_task(&flags.reader),
                writer_handle: parked_task(&flags.writer),
            },
        );
        flags
    }

    /// Wait for every task a client owned to be dropped. A leaked task
    /// is the failure mode the per-client writer invites, so each
    /// teardown path asserts this rather than assuming it.
    async fn assert_tasks_aborted(flags: &ClientTaskFlags) {
        tokio::time::timeout(TEST_TIMEOUT, async {
            while !flags.all_aborted() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("every task the client owned is aborted");
    }

    /// Read one outbound mux close frame and return the client id it
    /// names. The guest only stops writing into a connection ryll has
    /// given up on if it is told the connection ended, so every path
    /// where ryll closes a client asserts this.
    async fn read_mux_close(peers: &mut TestChannelPeers) -> i64 {
        // Timed out rather than simply read: a close that is never
        // sent leaves `read_exact` waiting for ever, and a test whose
        // whole point is that the frame goes out has to fail saying so
        // rather than hang the suite.
        let sent = tokio::time::timeout(
            TEST_TIMEOUT,
            peers.read_sent(MessageHeader::SIZE + mux::encode_mux_frame(0, &[]).len()),
        )
        .await
        .expect("a client ryll closed must be closed towards the guest");
        assert_eq!(
            u16::from_le_bytes([sent[0], sent[1]]),
            spicevmc_client::DATA,
            "a close frame goes out as VMC data"
        );
        let body = &sent[MessageHeader::SIZE..];
        assert_eq!(
            u16::from_le_bytes([body[8], body[9]]),
            0,
            "a close frame carries no payload"
        );
        i64::from_le_bytes(body[..8].try_into().expect("eight bytes of client id"))
    }

    /// The body of a `PING` as the server sends it.
    fn ping_message(id: u32) -> Vec<u8> {
        let mut payload = Vec::new();
        Ping {
            id,
            timestamp: 0x1234,
            padding_len: 0,
        }
        .write(&mut payload);
        payload
    }

    /// The deadlock the per-client writer task exists to prevent.
    ///
    /// A client whose stream nobody reads used to stop the channel
    /// outright: the write into its duplex was awaited on the channel
    /// task, and the channel task is the only drainer of the response
    /// queue the client's own server task fills. The duplex here is
    /// filled before the client is installed, so the first frame handed
    /// over is one the old layout would have waited on for good. The
    /// property is that the channel task stays able to answer the
    /// server and to drain the response queue — the two bodies of its
    /// `select!` — no matter how badly one client is stuck.
    #[tokio::test]
    async fn a_stalled_client_cannot_stop_the_channel() {
        let (mut channel, _snapshot, _dir, mut peers) = channel_with_empty_share().await;

        // A client with the real writer task behind it, whose duplex
        // nobody reads. Holding the server end keeps the duplex open,
        // so the writer stalls in `write_all` rather than failing, and
        // filling the duplex before the writer task is handed its write
        // half makes that stall a certainty rather than a race.
        let (client_end, _server_end) = tokio::io::duplex(DUPLEX_BUFFER_BYTES);
        let (_read_half, mut write_half) = tokio::io::split(client_end);
        write_half
            .write_all(&vec![0u8; DUPLEX_BUFFER_BYTES])
            .await
            .expect("the duplex takes exactly its buffer");
        let (write_tx, write_rx) = mpsc::channel(CLIENT_WRITE_QUEUE_DEPTH);
        channel.clients.insert(
            7,
            MuxClient {
                bytes_received: 0,
                last_activity: Duration::ZERO,
                write_tx,
                server_handle: tokio::spawn(pending()),
                reader_handle: tokio::spawn(pending()),
                writer_handle: spawn_client_writer(7, write_half, write_rx),
            },
        );

        // The assertion the old layout could not pass: a frame for a
        // client whose duplex is already full is handed over, and the
        // channel task carries on.
        let frame = mux::encode_mux_frame(7, &vec![0u8; mux::MAX_MUX_SIZE]);
        tokio::time::timeout(TEST_TIMEOUT, channel.handle_vmc_data(&frame))
            .await
            .expect("the channel task must not wait for a client whose duplex is full")
            .expect("the frame is accepted");

        // Back the queue up the rest of the way, so that what follows
        // is asserted with the client as stuck as it can get. Never
        // onto a full queue, so the client survives the setup.
        for _ in 0..1000 {
            tokio::task::yield_now().await;
            if channel.clients[&7].write_tx.capacity() == 0 {
                break;
            }
            tokio::time::timeout(TEST_TIMEOUT, channel.handle_vmc_data(&frame))
                .await
                .expect("the channel task never waits for a client")
                .expect("the frame is accepted");
        }
        assert_eq!(
            channel.clients[&7].write_tx.capacity(),
            0,
            "the setup has to leave the client's queue full"
        );

        // The channel still answers a PING.
        tokio::time::timeout(
            TEST_TIMEOUT,
            channel.handle_message(spicevmc_server::PING, &ping_message(99)),
        )
        .await
        .expect("a stalled client cannot stop the channel answering a PING")
        .expect("the PING is answered");
        let pong = peers.read_sent(MessageHeader::SIZE + Pong::SIZE).await;
        assert_eq!(
            u16::from_le_bytes([pong[0], pong[1]]),
            spicevmc_client::PONG,
            "the channel answered with something other than a PONG"
        );

        // And it still drains the response queue, which is the half of
        // the cycle a blocked channel task used to starve.
        let response = b"HTTP/1.1 200 OK\r\n\r\n";
        channel
            .response_tx
            .clone()
            .send(MuxResponse {
                client_id: 7,
                data: response.to_vec(),
            })
            .await
            .expect("the response queue has room");
        let resp = tokio::time::timeout(TEST_TIMEOUT, channel.response_rx.recv())
            .await
            .expect("a stalled client cannot stop the response queue draining")
            .expect("a response is waiting");
        channel
            .handle_response(resp)
            .await
            .expect("the response is muxed back to the guest");
        let framed = peers
            .read_sent(MessageHeader::SIZE + mux::encode_mux_frame(7, response).len())
            .await;
        assert_eq!(
            u16::from_le_bytes([framed[0], framed[1]]),
            spicevmc_client::DATA,
            "the response did not go out as VMC data"
        );
    }

    /// A client that cannot keep up is dropped, not fed a stream with a
    /// hole in it, and the drop is counted where a bug report will see
    /// it.
    #[tokio::test]
    async fn a_full_request_queue_drops_the_client() {
        let (mut channel, snapshot, _dir, mut peers) = channel_with_empty_share().await;
        let flags = install_parked_client(&mut channel, 9);

        let frame = mux::encode_mux_frame(9, b"GET / HTTP/1.1\r\n");
        for _ in 0..CLIENT_WRITE_QUEUE_DEPTH {
            channel
                .handle_vmc_data(&frame)
                .await
                .expect("the queue has room");
        }
        assert!(
            channel.clients.contains_key(&9),
            "a queue that is merely full is not yet a failure"
        );
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .mux_clients_dropped_backpressure,
            0
        );

        channel
            .handle_vmc_data(&frame)
            .await
            .expect("the overflow is handled, not an error");
        assert!(
            !channel.clients.contains_key(&9),
            "the client goes, not the bytes"
        );
        let (dropped, sessions) = {
            let snap = snapshot.lock().expect("snapshot lock");
            (
                snap.mux_clients_dropped_backpressure,
                snap.active_session_count,
            )
        };
        assert_eq!(dropped, 1);
        assert_eq!(sessions, 0);
        assert_tasks_aborted(&flags).await;
        assert_eq!(
            read_mux_close(&mut peers).await,
            9,
            "the guest has to be told the client it is writing to has ended"
        );
        // A guest can drive this path as often as it likes, so the log
        // line is bounded and the counter carries the repeats.
        assert!(
            logging::warn_once_keys().contains(&"webdav:mux:client_dropped"),
            "a dropped client has to log once per session, not once per frame"
        );
    }

    /// A `spice-webdavd` that dies mid-request leaves a client no
    /// teardown path can reach: the guest sends no disconnect frame,
    /// no response finishes, and the SPICE channel is to the server
    /// rather than to the daemon, so it does not close either. The
    /// idle sweep is the only thing that can free it, and what it
    /// frees that an operator sees is the concurrent-client slot.
    #[tokio::test]
    async fn an_idle_client_is_closed_and_its_slot_freed() {
        let (mut channel, snapshot, _dir, mut peers) = channel_with_empty_share().await;
        let flags = install_parked_client(&mut channel, 31);
        channel.update_snapshot();
        assert_eq!(
            snapshot.lock().expect("snapshot lock").active_session_count,
            1
        );

        // `install_parked_client` stamps the client at time zero, so
        // the timeout itself is the first moment it is idle.
        channel
            .reap_idle_clients(channel.client_idle_timeout)
            .await
            .expect("the sweep closes the client");

        assert!(
            !channel.clients.contains_key(&31),
            "an idle client has to leave the map, or it holds its slot for the life of the channel"
        );
        let (reaped, sessions) = {
            let snap = snapshot.lock().expect("snapshot lock");
            (snap.mux_clients_reaped_idle, snap.active_session_count)
        };
        assert_eq!(reaped, 1);
        assert_eq!(sessions, 0, "the slot has to come back");
        assert_tasks_aborted(&flags).await;
        assert_eq!(
            read_mux_close(&mut peers).await,
            31,
            "a daemon that is in fact alive has to be told, so it reconnects"
        );
        assert!(
            channel.is_closed(31),
            "the id is held, so the tail of a request cannot start a new client"
        );
        assert!(
            logging::warn_once_keys().contains(&"webdav:mux:idle_timeout"),
            "a sweep that closes clients has to say so once per session"
        );
    }

    /// The boundary, and the reason the timeout is five minutes rather
    /// than tight: a client that is merely quiet is a live HTTP
    /// keep-alive connection, and closing it costs the guest a
    /// reconnect.
    #[tokio::test]
    async fn a_client_inside_the_idle_window_is_left_alone() {
        let (mut channel, snapshot, _dir, _peers) = channel_with_empty_share().await;
        install_parked_client(&mut channel, 32);

        channel
            .reap_idle_clients(channel.client_idle_timeout - Duration::from_nanos(1))
            .await
            .expect("the sweep runs");

        assert!(
            channel.clients.contains_key(&32),
            "a nanosecond inside the window still leaves the client alone"
        );
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .mux_clients_reaped_idle,
            0
        );
    }

    /// Idleness is silence in both directions, so a transfer that is
    /// still moving bytes is never swept however long it runs.
    #[tokio::test]
    async fn traffic_in_either_direction_resets_the_idle_clock() {
        let (mut channel, _snapshot, _dir, _peers) = channel_with_empty_share().await;
        install_parked_client(&mut channel, 33);
        let timeout = channel.client_idle_timeout;
        assert_eq!(
            channel.idle_clients(timeout),
            vec![33],
            "the client starts out idle as of the timeout"
        );

        // Inbound: a frame of request data from the guest.
        channel
            .handle_vmc_data(&mux::encode_mux_frame(33, b"PUT /x HTTP/1.1\r\n"))
            .await
            .expect("the queue has room");
        let after_request = channel.clients[&33].last_activity;
        assert!(
            channel.idle_clients(timeout).is_empty(),
            "request data has to count as activity"
        );

        // Outbound: a chunk of response data on its way to the guest.
        channel
            .clients
            .get_mut(&33)
            .expect("the client")
            .last_activity = Duration::ZERO;
        channel
            .handle_response(MuxResponse {
                client_id: 33,
                data: b"HTTP/1.1 200 OK\r\n".to_vec(),
            })
            .await
            .expect("the frame reaches the guest");
        assert!(
            channel.idle_clients(timeout).is_empty(),
            "response data has to count as activity too"
        );
        assert!(
            after_request > Duration::ZERO,
            "the clock has to move off its initial value"
        );
    }

    /// The sweep has to be wired into the channel's own `select!`:
    /// nothing else ticks, so a sweep that only works when a test
    /// calls it would leave the clients stranded in production.
    #[tokio::test]
    async fn the_select_loop_sweeps_without_being_asked() {
        let (mut channel, snapshot, _dir, _peers) = channel_with_empty_share().await;
        install_parked_client(&mut channel, 34);
        channel.client_idle_timeout = Duration::ZERO;
        channel.idle_sweep_interval = Duration::from_millis(5);

        // The loop never returns on its own here -- the peer sends
        // nothing and nothing stops it -- so it races a watcher under
        // a timeout, and the assertion is on what the sweep
        // published. Boxed for the reason `run` boxes it: the future
        // is large enough to overflow a test thread's stack.
        let swept = tokio::time::timeout(TEST_TIMEOUT, async {
            tokio::select! {
                _ = Box::pin(channel.run_loop()) => false,
                _ = async {
                    loop {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        if snapshot
                            .lock()
                            .expect("snapshot lock")
                            .mux_clients_reaped_idle
                            > 0
                        {
                            break;
                        }
                    }
                } => true,
            }
        })
        .await
        .expect("the sweep has to fire from the select! loop");
        assert!(swept, "the run loop ended instead of sweeping");
    }

    /// Frames the guest had already sent when the close went out must
    /// not be taken for a new client: they are the middle of an HTTP
    /// request, and a fresh dav-server fed them would error, fill its
    /// queue and be dropped in turn. The guest's own disconnect frame
    /// is what frees the id again.
    #[tokio::test]
    async fn an_in_flight_frame_does_not_resurrect_a_closed_client() {
        let (mut channel, snapshot, _dir, mut peers) = channel_with_empty_share().await;
        install_parked_client(&mut channel, 11);

        let frame = mux::encode_mux_frame(11, b"GET / HTTP/1.1\r\n");
        for _ in 0..=CLIENT_WRITE_QUEUE_DEPTH {
            channel
                .handle_vmc_data(&frame)
                .await
                .expect("the overflow is handled, not an error");
        }
        assert!(!channel.clients.contains_key(&11), "the client was dropped");
        assert_eq!(read_mux_close(&mut peers).await, 11);

        // The rest of that request, still in flight when the close
        // went out.
        channel
            .handle_vmc_data(&frame)
            .await
            .expect("the stale frame is discarded, not an error");
        assert!(
            channel.clients.is_empty(),
            "a stale frame must not start a new client mid-request"
        );
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .mux_frames_discarded_after_close,
            1,
            "the discard is counted where a bug report will see it"
        );

        // The guest acknowledging the close releases the id, so a
        // genuinely new connection on it is served.
        channel
            .handle_vmc_data(&mux::encode_mux_frame(11, &[]))
            .await
            .expect("the guest's close is handled");
        channel
            .handle_vmc_data(&frame)
            .await
            .expect("a new client on a released id is served");
        assert!(
            channel.clients.contains_key(&11),
            "an id the guest has closed is free to use again"
        );
    }

    /// A `COMPRESSED_DATA` frame declaring `uncompressed_size` bytes,
    /// stored rather than compressed so the payload itself is empty.
    fn compressed_frame(uncompressed_size: u32) -> Vec<u8> {
        let mut payload = vec![0u8]; // compression type 0: stored
        payload.extend_from_slice(&uncompressed_size.to_le_bytes());
        payload
    }

    /// The mirror of usbredir's
    /// `an_oversized_declared_decompression_is_counted_in_the_snapshot`,
    /// for the cap this channel has carried for longer: a frame
    /// declaring more than the cap is dropped and counted, one under
    /// it is not.
    #[tokio::test]
    async fn an_oversized_declared_decompression_is_counted_in_the_snapshot() {
        let (mut channel, snapshot, _dir, _peers) = channel_with_empty_share().await;

        channel
            .handle_vmc_compressed_data(&compressed_frame(0))
            .await
            .expect("an empty frame under the cap is fine");
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .decompressed_size_limit_exceeded_count,
            0
        );

        channel
            .handle_vmc_compressed_data(&compressed_frame(64 * 1024 * 1024 + 1))
            .await
            .expect("an oversized frame is dropped, not an error");
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .decompressed_size_limit_exceeded_count,
            1
        );
    }

    /// The hold's boundary, in one place and without a clock: an id is
    /// held for `closed_id_hold` from its close and released at the
    /// end of it.
    #[tokio::test]
    async fn a_closed_id_is_held_for_the_hold_and_no_longer() {
        let (mut channel, _snapshot, _dir, _peers) = channel_with_empty_share().await;
        channel.note_closed(21);
        let at = channel.recently_closed.front().expect("the id is held").at;

        channel.expire_closed(at + channel.closed_id_hold - Duration::from_nanos(1));
        assert_eq!(
            channel.recently_closed.len(),
            1,
            "a nanosecond inside the hold still holds the id"
        );

        channel.expire_closed(at + channel.closed_id_hold);
        assert!(
            channel.recently_closed.is_empty(),
            "the hold has to end, or an id is held for the life of the channel"
        );
    }

    /// What the hold is sized for, asserted as the property rather
    /// than the number: long enough that the tail of a request cannot
    /// outlast it (that tail is whatever the guest had already
    /// written, bounded by the channel's own buffers, so milliseconds),
    /// and short enough that a guest whose daemon restarted and began
    /// numbering again recovers without anyone intervening.
    #[tokio::test]
    async fn the_closed_id_hold_outlasts_a_request_tail_but_not_an_operator() {
        let (channel, _snapshot, _dir, _peers) = channel_with_empty_share().await;
        assert_eq!(
            channel.closed_id_hold, CLOSED_ID_HOLD,
            "the channel holds ids for the production window"
        );
        assert!(
            CLOSED_ID_HOLD >= Duration::from_secs(1),
            "a hold under a second could lapse while a request's tail is still arriving: {CLOSED_ID_HOLD:?}"
        );
        assert!(
            CLOSED_ID_HOLD <= Duration::from_secs(30),
            "a hold this long is a shared folder that stays broken after a daemon restart: {CLOSED_ID_HOLD:?}"
        );
    }

    /// spice-webdavd numbers its clients from a per-process counter,
    /// and the channel outlives the daemon: a restarted daemon asks
    /// for ids ryll may still be holding closed. The hold covers the
    /// tail of the request the previous daemon was sending and then
    /// lapses, so the reused id is served rather than discarded for
    /// the life of the channel.
    #[tokio::test]
    async fn a_reused_client_id_is_served_once_the_hold_has_lapsed() {
        let (mut channel, snapshot, _dir, mut peers) = channel_with_empty_share().await;
        install_parked_client(&mut channel, 13);

        let frame = mux::encode_mux_frame(13, b"GET / HTTP/1.1\r\n");
        for _ in 0..=CLIENT_WRITE_QUEUE_DEPTH {
            channel
                .handle_vmc_data(&frame)
                .await
                .expect("the overflow is handled, not an error");
        }
        assert!(!channel.clients.contains_key(&13), "the client was dropped");
        assert_eq!(read_mux_close(&mut peers).await, 13);

        // Inside the hold: still the tail of that request.
        channel
            .handle_vmc_data(&frame)
            .await
            .expect("the stale frame is discarded, not an error");
        assert!(channel.clients.is_empty(), "the id is held while in hold");

        // The hold lapsed, which a zero window states without the test
        // measuring the machine it runs on. The guest has sent no
        // disconnect frame, which is the whole point: the daemon that
        // would have sent one is gone.
        channel.closed_id_hold = Duration::ZERO;
        channel
            .handle_vmc_data(&frame)
            .await
            .expect("a new client on a lapsed id is served");
        assert!(
            channel.clients.contains_key(&13),
            "a guest that restarted its daemon has to be served again"
        );
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .mux_frames_discarded_after_close,
            1,
            "only the in-hold frame is discarded"
        );
    }

    /// Stopping the share takes the closed-id window with the clients
    /// it belonged to. Nothing is in flight for a share that has gone,
    /// and ids held across a re-share would discard the first frame of
    /// each connection the new share is asked to serve.
    #[tokio::test]
    async fn stopping_the_share_frees_every_closed_id() {
        let (mut channel, _snapshot, dir, mut peers) = channel_with_empty_share().await;
        install_parked_client(&mut channel, 17);

        let frame = mux::encode_mux_frame(17, b"GET / HTTP/1.1\r\n");
        for _ in 0..=CLIENT_WRITE_QUEUE_DEPTH {
            channel
                .handle_vmc_data(&frame)
                .await
                .expect("the overflow is handled, not an error");
        }
        assert_eq!(read_mux_close(&mut peers).await, 17);
        assert_eq!(
            channel.recently_closed.len(),
            1,
            "test setup: id 17 is held"
        );

        channel
            .handle_command(WebdavCommand::StopSharing)
            .await
            .expect("the share stops");
        assert!(
            channel.recently_closed.is_empty(),
            "a share that has gone has nothing in flight to protect"
        );

        channel
            .handle_command(WebdavCommand::ShareDirectory {
                path: dir.path().to_path_buf(),
                read_only: false,
            })
            .await
            .expect("the directory is shared again");
        channel
            .handle_vmc_data(&frame)
            .await
            .expect("a client on the new share is served");
        assert!(
            channel.clients.contains_key(&17),
            "the first connection a new share is asked for must not be discarded"
        );
    }

    /// A writer task that has already exited is the ordinary end of a
    /// request whose response closed early -- hyper drops the read end
    /// of the duplex, the writer's next write fails, and the task
    /// goes. The client is still closed, because the bytes still
    /// cannot be delivered, but it is not backpressure and the counter
    /// the troubleshooting guide reads as backpressure must not say it
    /// was.
    #[tokio::test]
    async fn a_client_whose_writer_has_gone_is_dropped_without_counting_backpressure() {
        let (mut channel, snapshot, _dir, mut peers) = channel_with_empty_share().await;
        let flags = install_client_with_a_gone_writer(&mut channel, 19);

        channel
            .handle_vmc_data(&mux::encode_mux_frame(19, b"GET / HTTP/1.1\r\n"))
            .await
            .expect("a gone writer is handled, not an error");

        assert!(
            !channel.clients.contains_key(&19),
            "a client whose writer has gone cannot be served and is closed"
        );
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .mux_clients_dropped_backpressure,
            0,
            "an early-closing response is not a client falling behind"
        );
        assert_tasks_aborted(&flags).await;
        assert_eq!(
            read_mux_close(&mut peers).await,
            19,
            "the guest is still told the connection ended"
        );
    }

    /// The guest closing its end of a mux client.
    #[tokio::test]
    async fn a_guest_close_aborts_every_client_task() {
        let (mut channel, _snapshot, _dir, _peers) = channel_with_empty_share().await;
        let flags = install_parked_client(&mut channel, 3);

        channel
            .handle_vmc_data(&mux::encode_mux_frame(3, &[]))
            .await
            .expect("the close frame is handled");

        assert!(!channel.clients.contains_key(&3));
        assert_tasks_aborted(&flags).await;
    }

    /// The client's own reader reporting that its connection finished.
    #[tokio::test]
    async fn a_finished_client_aborts_every_client_task() {
        let (mut channel, _snapshot, _dir, _peers) = channel_with_empty_share().await;
        let flags = install_parked_client(&mut channel, 4);

        channel
            .handle_response(MuxResponse {
                client_id: 4,
                data: vec![],
            })
            .await
            .expect("the close is forwarded to the guest");

        assert!(!channel.clients.contains_key(&4));
        assert_tasks_aborted(&flags).await;
    }

    /// Stopping the share, which is also the path the channel's own
    /// socket closing takes — both go through `shutdown_all_clients`.
    #[tokio::test]
    async fn stopping_the_share_aborts_every_client_task() {
        let (mut channel, _snapshot, _dir, _peers) = channel_with_empty_share().await;
        let flags = install_parked_client(&mut channel, 5);

        channel
            .handle_command(WebdavCommand::StopSharing)
            .await
            .expect("sharing stops");

        assert!(channel.clients.is_empty());
        assert_tasks_aborted(&flags).await;
    }

    /// The concurrent-client cap is checked before any task is
    /// spawned, so the rejected client has nothing to tear down — and
    /// the clients already open keep everything they own.
    #[tokio::test]
    async fn the_client_cap_rejects_without_disturbing_the_open_clients() {
        let (mut channel, _snapshot, _dir, mut peers) = channel_with_empty_share().await;
        let flags: Vec<_> = (0..MAX_CONCURRENT_CLIENTS as i64)
            .map(|id| install_parked_client(&mut channel, id))
            .collect();

        channel
            .handle_vmc_data(&mux::encode_mux_frame(999, b"GET / HTTP/1.1\r\n"))
            .await
            .expect("the rejection is not an error");

        assert_eq!(channel.clients.len(), MAX_CONCURRENT_CLIENTS);
        assert!(!channel.clients.contains_key(&999));
        assert!(
            flags.iter().all(|f| !f.any_aborted()),
            "rejecting a new client must not disturb the open ones"
        );
        assert_eq!(
            read_mux_close(&mut peers).await,
            999,
            "a client ryll will not serve is closed, not left waiting"
        );
    }

    /// The happy path has to survive the restructure: a real request
    /// reaches the dav server through the writer task, and its response
    /// comes back through the response queue and out to the guest.
    #[tokio::test]
    async fn a_request_still_reaches_the_dav_server_and_its_response_the_guest() {
        let (mut channel, snapshot, dir, _peers) = channel_with_empty_share().await;
        std::fs::write(dir.path().join("hello.txt"), "world").expect("write the fixture");

        let request = b"GET /hello.txt HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
        channel
            .handle_vmc_data(&mux::encode_mux_frame(1, request))
            .await
            .expect("the client opens");
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .http_requests_received,
            1
        );

        // Collect the response the way the select! loop would, until
        // the client's reader reports the connection finished.
        let mut response = Vec::new();
        loop {
            let resp = tokio::time::timeout(TEST_TIMEOUT, channel.response_rx.recv())
                .await
                .expect("the dav server answers")
                .expect("the response queue stays open");
            if resp.data.is_empty() {
                break;
            }
            response.extend_from_slice(&resp.data);
            channel
                .handle_response(resp)
                .await
                .expect("the frame reaches the guest");
        }

        let text = String::from_utf8_lossy(&response);
        assert!(
            text.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {}",
            text
        );
        assert!(text.ends_with("world"), "unexpected body: {}", text);
        // Every byte muxed back to the guest, not merely some. How many
        // chunks the dav server's response arrives in is a scheduling
        // detail -- one read under load, two when the reader task is
        // polled between hyper's head and body writes -- so a `> 0` here
        // tracks the machine's load rather than the channel's
        // behaviour.
        assert_eq!(
            snapshot
                .lock()
                .expect("snapshot lock")
                .http_response_bytes_sent,
            response.len() as u64,
            "the snapshot undercounts the response bytes sent",
        );
    }
}
