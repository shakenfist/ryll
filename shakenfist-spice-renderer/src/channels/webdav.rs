/// WebDAV folder sharing channel handler — SpiceVMC transport
///
/// Handles the SPICE SpiceVMC transport for the WebDAV channel
/// (channel type 11). This carries multiplexed HTTP traffic between
/// the guest's spice-webdavd daemon and the client's embedded WebDAV
/// server. Each mux client gets a DuplexStream pair connecting the
/// mux layer to a per-client hyper/dav-server instance.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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
    port_server, spicevmc_client, spicevmc_server, ChannelType, NotifySeverity,
};

use super::{ChannelEvent, DisconnectReason, EventSink, WebdavCommand, MAX_MESSAGE_BODY};

/// Response data from a per-client reader task back to the main loop.
struct MuxResponse {
    client_id: i64,
    data: Vec<u8>, // empty = client connection finished
}

/// Per-client state for a mux-multiplexed HTTP connection.
struct MuxClient {
    /// Bytes of HTTP request data received so far.
    bytes_received: u64,
    /// Write half of the client end of the DuplexStream.
    /// Request data from the guest is written here.
    write_half: WriteHalf<tokio::io::DuplexStream>,
    /// Handle for the hyper server task.
    server_handle: tokio::task::JoinHandle<()>,
    /// Handle for the response reader task.
    reader_handle: tokio::task::JoinHandle<()>,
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

    // Sharing state
    shared_dir: Option<ShareDirConfig>,

    // Mux protocol state
    demuxer: MuxDemuxer,
    clients: HashMap<i64, MuxClient>,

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
            shared_dir: auto_share_dir,
            demuxer: MuxDemuxer::new(),
            clients: HashMap::new(),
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
        if frame.data.is_empty() {
            // Client disconnect
            if let Some(client) = self.clients.remove(&frame.client_id) {
                debug!("webdav: client {} disconnected by guest", frame.client_id);
                // Dropping write_half causes hyper to see EOF.
                // Abort tasks as a safety net.
                client.server_handle.abort();
                client.reader_handle.abort();
            } else {
                debug!(
                    "webdav: client {} disconnect for unknown client (stale close)",
                    frame.client_id
                );
            }
        } else if let Some(client) = self.clients.get_mut(&frame.client_id) {
            // Existing client — forward data to its DuplexStream
            client.bytes_received += frame.data.len() as u64;
            if let Err(e) = client.write_half.write_all(&frame.data).await {
                warn!(
                    "webdav: failed to write to client {}: {}",
                    frame.client_id, e
                );
                // Remove the broken client
                if let Some(client) = self.clients.remove(&frame.client_id) {
                    client.server_handle.abort();
                    client.reader_handle.abort();
                }
            }
        } else {
            // New client — create DuplexStream pair and spawn tasks
            let Some(ref server) = self.server else {
                warn!(
                    "webdav: received data for client {} but no directory is shared",
                    frame.client_id
                );
                return Ok(());
            };

            // Cap concurrent clients to prevent resource exhaustion
            if self.clients.len() >= 64 {
                warn!(
                    "webdav: rejecting client {} — too many concurrent clients ({})",
                    frame.client_id,
                    self.clients.len()
                );
                return Ok(());
            }

            info!(
                "webdav: new client {} ({} bytes initial data)",
                frame.client_id,
                frame.data.len(),
            );

            let (client_end, server_end) = tokio::io::duplex(65536);
            let (read_half, mut write_half) = tokio::io::split(client_end);

            // Spawn server task: hyper + dav-server on the server end
            let server_clone = server.clone();
            let cid = frame.client_id;
            let server_handle = tokio::spawn(async move {
                if let Err(e) = server_clone.serve_client(server_end).await {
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

            // Write initial request data
            if let Err(e) = write_half.write_all(&frame.data).await {
                warn!(
                    "webdav: failed to write initial data for client {}: {}",
                    frame.client_id, e
                );
                server_handle.abort();
                reader_handle.abort();
                return Ok(());
            }

            self.clients.insert(
                frame.client_id,
                MuxClient {
                    bytes_received: frame.data.len() as u64,
                    write_half,
                    server_handle,
                    reader_handle,
                },
            );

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
            self.send_mux_close(resp.client_id).await?;
            if let Some(client) = self.clients.remove(&resp.client_id) {
                client.server_handle.abort();
                client.reader_handle.abort();
            }
            // active_session_count decreased; flush snapshot.
            self.update_snapshot();
        } else {
            let n = resp.data.len() as u64;
            self.send_mux_frame(resp.client_id, &resp.data).await?;
            self.http_response_bytes_sent = self.http_response_bytes_sent.saturating_add(n);
            self.last_response_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
        }
        Ok(())
    }

    async fn handle_vmc_compressed_data(&mut self, payload: &[u8]) -> Result<()> {
        if payload.len() < 5 {
            warn!("webdav: compressed_data too short: {} bytes", payload.len());
            return Ok(());
        }

        let compression_type = payload[0];
        let uncompressed_size =
            u32::from_le_bytes(payload[1..5].try_into().expect("length checked above")) as usize;
        let compressed = &payload[5..];

        // Cap decompression size to prevent OOM from malicious server
        if uncompressed_size > 64 * 1024 * 1024 {
            warn!(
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
                    warn!(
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
                warn!("webdav: unknown compression type {}", compression_type);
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

    /// Abort all client tasks and clear the client map.
    fn shutdown_all_clients(&mut self) {
        for (cid, client) in self.clients.drain() {
            debug!("webdav: shutting down client {}", cid);
            client.server_handle.abort();
            client.reader_handle.abort();
        }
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

    /// Send data with LZ4 compression if it saves space, otherwise send uncompressed.
    #[allow(dead_code)]
    async fn send_compressed_data(&mut self, data: &[u8]) -> Result<()> {
        let compressed = lz4_flex::compress_prepend_size(data);

        // Only use compression if it actually saves space (compressed + 5-byte header < original)
        if compressed.len() + 5 < data.len() {
            let mut payload = Vec::with_capacity(5 + compressed.len());
            payload.push(1u8); // compression type: LZ4
            payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
            payload.extend_from_slice(&compressed);
            let msg = make_message(spicevmc_client::COMPRESSED_DATA, &payload);
            self.send_with_log(spicevmc_client::COMPRESSED_DATA, &msg)
                .await
        } else {
            self.send_data(data).await
        }
    }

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
        }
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
