/// USB redirection channel handler — SpiceVMC transport + usbredir lifecycle
///
/// Handles the SPICE SpiceVMC transport, usbredir hello handshake,
/// device attachment/detachment lifecycle, and delegates configuration
/// and transfer messages to the active device backend.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
#[cfg(target_os = "linux")]
use nusb::MaybeFuture;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::opcode_counters::OpcodeCounters;
#[cfg(target_os = "linux")]
use crate::usb::real::RealDevice;
use crate::usb::virtual_msc::VirtualMsc;
use crate::usb::{
    is_ep_in, ControlSetup, DeviceBackend, DeviceSource, InterruptData, UsbDeviceBackend,
};
use crate::{
    ByteCounter, CaptureSink, LogConfig, NotificationEntry, NotificationSource, TrafficSink,
    VirtualDiskConfig,
};
use shakenfist_spice_protocol::link::SpiceStream;
use shakenfist_spice_protocol::logging::{self, message_names};
use shakenfist_spice_protocol::messages::{
    make_message, Notify as NotifyMessage, Ping, ReceiveBuffer, SetAck, WireType,
};
use shakenfist_spice_protocol::{
    spicevmc_client, spicevmc_server, warn_once, ChannelType, NotifySeverity,
};
use shakenfist_spice_usbredir::constants::{self, msg_type, msg_type_name, Status, RYLL_CAPS};
use shakenfist_spice_usbredir::messages::{
    make_usbredir_message, AltSettingStatus, BulkPacketHeader, ConfigurationStatus,
    ControlPacketHeader, Hello, InterruptPacketHeader, UsbredirMessage, UsbredirPayload,
};
use shakenfist_spice_usbredir::parser::UsbredirParser;

use crate::snapshots::RedirectedDevice;

use super::{ChannelEvent, DisconnectReason, EventSink, UsbCommand, MAX_MESSAGE_BODY};

pub struct UsbredirChannel {
    stream: SpiceStream,
    events: EventSink,
    usb_rx: mpsc::Receiver<UsbCommand>,
    buffer: ReceiveBuffer,
    capture: Option<Arc<dyn CaptureSink>>,
    byte_counter: Arc<ByteCounter>,
    /// Traffic sink reference; used only for `elapsed()` to
    /// stamp disconnect-cause diagnostic timestamps. usbredir
    /// does not currently feed messages into the traffic ring
    /// buffers.
    traffic: Arc<dyn TrafficSink>,
    /// Disconnect-cause snapshot for the usbredir channel.
    snapshot: Arc<Mutex<crate::snapshots::UsbredirSnapshot>>,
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

    // usbredir protocol state
    parser: UsbredirParser,
    /// Capability bitmask received from the server Hello.
    server_caps: u32,
    /// Capability bitmask we sent in our Hello (RYLL_CAPS).
    client_caps: u32,
    backend: Option<DeviceBackend>,

    /// Bounded per-opcode message counters; flushed to the
    /// snapshot by `update_snapshot`. See `OpcodeCounters`.
    opcodes: OpcodeCounters,

    // USB device tracking.
    redirected_devices: Vec<RedirectedDevice>,
    device_connect_total: u64,
    device_disconnect_total: u64,
    last_device_event_ts_secs: Option<f64>,
    /// Cumulative count of mass-storage data-out phases a virtual disk
    /// refused because the server overshot the transfer its command
    /// declared. Drained from the device after every bulk OUT, because
    /// the device's own count goes away with the device. Mirrored into
    /// `UsbredirSnapshot::bulk_writes_refused`.
    bulk_writes_refused: u64,
    /// Count of `COMPRESSED_DATA` frames dropped because the declared
    /// uncompressed size exceeded the 64 MiB safety cap. Mirrored into
    /// `UsbredirSnapshot::decompressed_size_limit_exceeded_count`.
    decompressed_size_limit_exceeded_count: u64,

    // Virtual disks to auto-connect after hello exchange
    auto_connect_disks: Vec<VirtualDiskConfig>,

    // Interrupt polling
    interrupt_tx: mpsc::Sender<InterruptData>,
    interrupt_rx: mpsc::Receiver<InterruptData>,
    interrupt_handles: HashMap<u8, tokio::task::JoinHandle<()>>,

    /// See `MainChannel::capture_dropped_count`.
    capture_dropped_count: u64,
}

impl UsbredirChannel {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        stream: SpiceStream,
        events: EventSink,
        usb_rx: mpsc::Receiver<UsbCommand>,
        auto_connect_disks: Vec<VirtualDiskConfig>,
        capture: Option<Arc<dyn CaptureSink>>,
        byte_counter: Arc<ByteCounter>,
        traffic: Arc<dyn TrafficSink>,
        snapshot: Arc<Mutex<crate::snapshots::UsbredirSnapshot>>,
        log_config: LogConfig,
    ) -> Self {
        let (interrupt_tx, interrupt_rx) = mpsc::channel(64);
        UsbredirChannel {
            stream,
            events,
            usb_rx,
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
            parser: UsbredirParser::new(),
            server_caps: 0,
            client_caps: 0,
            backend: None,
            opcodes: OpcodeCounters::new(
                message_names::spicevmc_server,
                message_names::spicevmc_client,
            ),
            redirected_devices: Vec::new(),
            device_connect_total: 0,
            device_disconnect_total: 0,
            last_device_event_ts_secs: None,
            bulk_writes_refused: 0,
            decompressed_size_limit_exceeded_count: 0,
            auto_connect_disks,
            interrupt_tx,
            interrupt_rx,
            interrupt_handles: HashMap::new(),
            capture_dropped_count: 0,
        }
    }

    /// Run the usbredir channel event loop. Wraps `run_loop`
    /// so errors propagating out of the inner select! arms
    /// are logged before the task ends — see `MainChannel::run`
    /// for the rationale (including the `Box::pin` reason).
    pub async fn run(&mut self) -> Result<()> {
        let result = Box::pin(self.run_loop()).await;
        match &result {
            Ok(()) => info!("usbredir: run loop exited cleanly"),
            Err(e) => error!("usbredir: run loop exited with error: {:#}", e),
        }
        result
    }

    async fn run_loop(&mut self) -> Result<()> {
        info!("usbredir: channel started");
        self.events.emit(ChannelEvent::UsbChannelReady).await;

        // Send our hello immediately
        self.send_hello().await?;

        loop {
            let usb_rx = &mut self.usb_rx;
            let interrupt_rx = &mut self.interrupt_rx;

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
                        info!("usbredir: channel disconnected");
                        self.stop_all_interrupt_polls();
                        self.events.emit(ChannelEvent::Disconnected(ChannelType::Usbredir, DisconnectReason::ServerClosed)).await;
                        break;
                    }

                    self.byte_counter.add(n as u64);
                    if let Some(ref c) = self.capture {
                        if !c.packet_received("usbredir", &chunk[..n]) {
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

                // USB commands from the app
                Some(cmd) = usb_rx.recv() => {
                    self.handle_usb_command(cmd).await?;
                }

                // Interrupt data from polling tasks
                Some(idata) = interrupt_rx.recv() => {
                    self.forward_interrupt_data(idata).await?;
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
            let msg_type_str = message_names::spicevmc_server(msg_type);
            logging::log_message(
                "received",
                "usbredir",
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
                        warn!("usbredir: server notify (error): {}", message)
                    }
                    NotifySeverity::Warn => {
                        warn!("usbredir: server notify (warn): {}", message)
                    }
                    NotifySeverity::Info => {
                        info!("usbredir: server notify: {}", message)
                    }
                }
                let mut entry = NotificationEntry::new(
                    severity,
                    NotificationSource::Spice {
                        channel: ChannelType::Usbredir,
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
                logging::log_unknown_once("usbredir", unknown, payload);
                self.opcodes.note_unknown(unknown);
            }
        }

        Ok(())
    }

    async fn handle_vmc_data(&mut self, payload: &[u8]) -> Result<()> {
        self.record_device_bytes_from_guest(payload.len());
        self.parser.feed(payload);

        while let Some(msg) = self.parser.next_message()? {
            self.handle_usbredir_message(msg).await?;
        }

        Ok(())
    }

    async fn handle_vmc_compressed_data(&mut self, payload: &[u8]) -> Result<()> {
        if payload.len() < 5 {
            warn_once!(
                "usbredir:compressed_data:short",
                "usbredir: compressed_data too short: {} bytes",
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
                "usbredir:compressed_data:size_cap",
                "usbredir: decompressed size {} exceeds limit, dropping",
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
                let decompressed = lz4_flex::block::decompress(compressed, uncompressed_size)
                    .map_err(|e| anyhow::anyhow!("usbredir: LZ4 decompress failed: {}", e))?;
                if decompressed.len() != uncompressed_size {
                    warn_once!(
                        "usbredir:compressed_data:size_mismatch",
                        "usbredir: LZ4 size mismatch: expected {} got {}",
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
                    "usbredir:compressed_data:unknown_type",
                    "usbredir: unknown compression type {}",
                    compression_type
                );
            }
        }

        Ok(())
    }

    // ── usbredir message handling ──────────────────────

    #[expect(
        clippy::too_many_lines,
        reason = "the usbredir protocol's dispatch: fifteen arms, one per packet \
         the parser produces, plus a debug fallthrough, with the control, bulk \
         and interrupt arms doing their transfer bookkeeping inline. What the \
         arms share is the opened device in `backend` and the `send_usbredir` \
         reply helper, nine uses each, so pulling them apart would thread a \
         `&mut self` borrow through a dozen one-arm methods and leave the \
         dispatch reading no better"
    )]
    async fn handle_usbredir_message(&mut self, msg: UsbredirMessage) -> Result<()> {
        let type_name = payload_type_name(&msg.payload);

        match msg.payload {
            UsbredirPayload::Hello(hello) => {
                self.server_caps = hello.capabilities;
                info!(
                    "usbredir: server hello: version='{}' caps=0x{:08x}",
                    hello_version_for_log(&hello),
                    hello.capabilities,
                );

                // Auto-connect virtual disks if configured via CLI
                let disks = std::mem::take(&mut self.auto_connect_disks);
                if let Some(disk) = disks.into_iter().next() {
                    match VirtualMsc::open(disk.path.clone(), disk.read_only).await {
                        Ok(msc) => {
                            let backend = DeviceBackend::Virtual(msc);
                            self.connect_device(
                                backend,
                                DeviceSource::VirtualDisk {
                                    path: disk.path.clone(),
                                    read_only: disk.read_only,
                                },
                            )
                            .await?;
                        }
                        Err(e) => {
                            let msg = format!("Failed to open {}: {}", disk.path.display(), e);
                            warn!("usbredir: {}", msg);
                            self.events.emit(ChannelEvent::UsbConnectFailed(msg)).await;
                        }
                    }
                }
            }

            UsbredirPayload::SetConfiguration(sc) => {
                info!(
                    "usbredir: set_configuration={} (id={})",
                    sc.configuration, msg.id
                );
                if let Some(ref mut backend) = self.backend {
                    let status = backend.set_configuration(sc.configuration).await?;
                    let resp = ConfigurationStatus {
                        status: status as u8,
                        configuration: sc.configuration,
                    };
                    let mut buf = Vec::new();
                    resp.write(&mut buf)?;
                    self.send_usbredir(msg_type::CONFIGURATION_STATUS, msg.id, &buf)
                        .await?;
                } else {
                    warn!("usbredir: set_configuration but no device connected");
                }
            }

            UsbredirPayload::GetConfiguration => {
                info!("usbredir: get_configuration (id={})", msg.id);
                if let Some(ref mut backend) = self.backend {
                    let config = backend.get_configuration().await?;
                    let resp = ConfigurationStatus {
                        status: constants::Status::Success as u8,
                        configuration: config,
                    };
                    let mut buf = Vec::new();
                    resp.write(&mut buf)?;
                    self.send_usbredir(msg_type::CONFIGURATION_STATUS, msg.id, &buf)
                        .await?;
                } else {
                    warn!("usbredir: get_configuration but no device connected");
                }
            }

            UsbredirPayload::SetAltSetting(sa) => {
                info!(
                    "usbredir: set_alt_setting iface={} alt={} (id={})",
                    sa.interface, sa.alt_setting, msg.id,
                );
                if let Some(ref mut backend) = self.backend {
                    let status = backend
                        .set_alt_setting(sa.interface, sa.alt_setting)
                        .await?;
                    let resp = AltSettingStatus {
                        status: status as u8,
                        interface: sa.interface,
                        alt_setting: sa.alt_setting,
                    };
                    let mut buf = Vec::new();
                    resp.write(&mut buf)?;
                    self.send_usbredir(msg_type::ALT_SETTING_STATUS, msg.id, &buf)
                        .await?;
                } else {
                    warn!("usbredir: set_alt_setting but no device connected");
                }
            }

            UsbredirPayload::GetAltSetting(ga) => {
                info!(
                    "usbredir: get_alt_setting iface={} (id={})",
                    ga.interface, msg.id
                );
                if let Some(ref mut backend) = self.backend {
                    let alt = backend.get_alt_setting(ga.interface).await?;
                    let resp = AltSettingStatus {
                        status: constants::Status::Success as u8,
                        interface: ga.interface,
                        alt_setting: alt,
                    };
                    let mut buf = Vec::new();
                    resp.write(&mut buf)?;
                    self.send_usbredir(msg_type::ALT_SETTING_STATUS, msg.id, &buf)
                        .await?;
                } else {
                    warn!("usbredir: get_alt_setting but no device connected");
                }
            }

            UsbredirPayload::Reset => {
                info!("usbredir: reset requested (id={})", msg.id);
                if let Some(ref mut backend) = self.backend {
                    if let Err(e) = backend.reset().await {
                        warn!("usbredir: reset failed: {}", e);
                    }
                }
            }

            UsbredirPayload::CancelDataPacket => {
                debug!(
                    "usbredir: cancel_data_packet (id={}) — cancellation not yet supported",
                    msg.id
                );
            }

            UsbredirPayload::FilterReject => {
                info!("usbredir: filter_reject");
            }

            UsbredirPayload::DeviceDisconnectAck => {
                info!("usbredir: device_disconnect_ack");
                self.backend = None;
            }

            UsbredirPayload::ControlPacket { header, data } => {
                if let Some(ref mut backend) = self.backend {
                    let is_in = header.request_type & 0x80 != 0;
                    let setup = ControlSetup {
                        endpoint: header.endpoint,
                        request_type: header.request_type,
                        request: header.request,
                        value: header.value,
                        index: header.index,
                        length: header.length,
                    };

                    let result = backend.control_transfer(&setup, &data).await?;

                    if self.log_config.verbose {
                        debug!(
                            "usbredir: control {} ep={} req=0x{:02x} rtype=0x{:02x} \
                             val=0x{:04x} idx=0x{:04x} -> status={:?} {}B",
                            if is_in { "IN" } else { "OUT" },
                            header.endpoint,
                            header.request,
                            header.request_type,
                            header.value,
                            header.index,
                            result.status,
                            result.data.len(),
                        );
                    }

                    let resp_header = ControlPacketHeader {
                        endpoint: header.endpoint,
                        request: header.request,
                        request_type: header.request_type,
                        status: result.status as u8,
                        value: header.value,
                        index: header.index,
                        length: result.data.len() as u16,
                    };
                    let mut buf = Vec::new();
                    resp_header.write(&mut buf)?;
                    buf.extend_from_slice(&result.data);
                    self.send_usbredir(msg_type::CONTROL_PACKET, msg.id, &buf)
                        .await?;
                } else {
                    warn!("usbredir: control_packet but no device connected");
                }
            }

            UsbredirPayload::BulkPacket { header, data } => {
                if let Some(ref mut backend) = self.backend {
                    let ep_in = is_ep_in(header.endpoint);
                    let actual_len = header.actual_length();

                    // Cap bulk transfer size to prevent OOM from malicious server
                    if actual_len > 16 * 1024 * 1024 {
                        warn!("usbredir: bulk transfer too large: {} bytes", actual_len);
                        let resp_header = BulkPacketHeader {
                            endpoint: header.endpoint,
                            status: Status::Inval as u8,
                            length: 0,
                            stream_id: header.stream_id,
                            length_high: 0,
                        };
                        let mut buf = Vec::new();
                        resp_header.write(&mut buf)?;
                        self.send_usbredir(msg_type::BULK_PACKET, msg.id, &buf)
                            .await?;
                        return Ok(());
                    }

                    let result = if ep_in {
                        backend
                            .bulk_in(header.endpoint, actual_len as usize)
                            .await?
                    } else {
                        let result = backend.bulk_out(header.endpoint, &data).await?;
                        // A virtual disk refuses a data-out phase that
                        // overshoots the transfer its command declared,
                        // and counts it. Drained here, while the device
                        // is in hand, into a channel total that outlives
                        // the disk being detached.
                        if let DeviceBackend::Virtual(msc) = backend {
                            self.bulk_writes_refused = self
                                .bulk_writes_refused
                                .saturating_add(msc.take_bulk_writes_refused());
                        }
                        result
                    };

                    if self.log_config.verbose {
                        debug!(
                            "usbredir: bulk {} ep={} -> status={:?} {}B",
                            if ep_in { "IN" } else { "OUT" },
                            header.endpoint,
                            result.status,
                            result.data.len(),
                        );
                    }

                    let data_len = result.data.len() as u32;
                    let resp_header = BulkPacketHeader {
                        endpoint: header.endpoint,
                        status: result.status as u8,
                        length: (data_len & 0xFFFF) as u16,
                        stream_id: header.stream_id,
                        length_high: ((data_len >> 16) & 0xFFFF) as u16,
                    };
                    let mut buf = Vec::new();
                    resp_header.write(&mut buf)?;
                    buf.extend_from_slice(&result.data);
                    self.send_usbredir(msg_type::BULK_PACKET, msg.id, &buf)
                        .await?;
                } else {
                    warn!("usbredir: bulk_packet but no device connected");
                }
            }

            UsbredirPayload::InterruptPacket { header, data } => {
                if let Some(ref mut backend) = self.backend {
                    if is_ep_in(header.endpoint) {
                        // Server shouldn't send IN interrupt packets — we send those
                        debug!(
                            "usbredir: ignoring interrupt IN from server (ep={})",
                            header.endpoint
                        );
                    } else {
                        // Interrupt OUT: write data to the device
                        let result = backend.interrupt_out(header.endpoint, &data).await?;
                        let resp = InterruptPacketHeader {
                            endpoint: header.endpoint,
                            status: result.status as u8,
                            length: 0,
                        };
                        let mut buf = Vec::new();
                        resp.write(&mut buf)?;
                        self.send_usbredir(msg_type::INTERRUPT_PACKET, msg.id, &buf)
                            .await?;
                    }
                } else {
                    warn!("usbredir: interrupt_packet but no device connected");
                }
            }

            UsbredirPayload::StartInterruptReceiving(sir) => {
                info!(
                    "usbredir: start_interrupt_receiving ep={} (id={})",
                    sir.endpoint, msg.id
                );
                let status = self.start_interrupt_poll(sir.endpoint).await;
                let resp = shakenfist_spice_usbredir::messages::InterruptReceivingStatus {
                    status: status as u8,
                    endpoint: sir.endpoint,
                };
                let mut buf = Vec::new();
                resp.write(&mut buf)?;
                self.send_usbredir(msg_type::INTERRUPT_RECEIVING_STATUS, msg.id, &buf)
                    .await?;
            }

            UsbredirPayload::StopInterruptReceiving(sir) => {
                info!(
                    "usbredir: stop_interrupt_receiving ep={} (id={})",
                    sir.endpoint, msg.id
                );
                self.stop_interrupt_poll(sir.endpoint);
                let resp = shakenfist_spice_usbredir::messages::InterruptReceivingStatus {
                    status: Status::Success as u8,
                    endpoint: sir.endpoint,
                };
                let mut buf = Vec::new();
                resp.write(&mut buf)?;
                self.send_usbredir(msg_type::INTERRUPT_RECEIVING_STATUS, msg.id, &buf)
                    .await?;
            }

            UsbredirPayload::Unknown { msg_type: mt, data } => {
                debug!(
                    "usbredir: unknown message type={} ({}) len={} (id={})",
                    mt,
                    type_name,
                    data.len(),
                    msg.id,
                );
            }

            _ => {
                debug!("usbredir: {} (id={})", type_name, msg.id);
            }
        }

        Ok(())
    }

    // ── USB command handling ───────────────────────────

    async fn handle_usb_command(&mut self, cmd: UsbCommand) -> Result<()> {
        match cmd {
            #[cfg(target_os = "linux")]
            UsbCommand::ConnectPhysical { bus, address } => {
                // Disconnect existing device if any
                if self.backend.is_some() {
                    self.disconnect_device().await?;
                }

                // Re-enumerate to find the device
                let devices = match nusb::list_devices().wait() {
                    Ok(iter) => iter,
                    Err(e) => {
                        let msg = format!("Failed to enumerate USB devices: {}", e);
                        warn!("usbredir: {}", msg);
                        self.events.emit(ChannelEvent::UsbConnectFailed(msg)).await;
                        return Ok(());
                    }
                };

                let nusb_info = devices
                    .into_iter()
                    .find(|d| d.busnum() == bus && d.device_address() == address);

                match nusb_info {
                    None => {
                        let msg = format!(
                            "Device not found (bus {} addr {}) — may have been unplugged",
                            bus, address,
                        );
                        warn!("usbredir: {}", msg);
                        self.events.emit(ChannelEvent::UsbConnectFailed(msg)).await;
                    }
                    Some(info) => match RealDevice::open(&info).await {
                        Ok(dev) => {
                            self.connect_device(
                                DeviceBackend::Real(dev),
                                DeviceSource::Physical { bus, address },
                            )
                            .await?;
                        }
                        Err(e) => {
                            let msg = format!(
                                "Failed to open device (bus {} addr {}): {}",
                                bus, address, e,
                            );
                            warn!("usbredir: {}", msg);
                            self.events.emit(ChannelEvent::UsbConnectFailed(msg)).await;
                        }
                    },
                }
            }

            UsbCommand::ConnectVirtualDisk { path, read_only } => {
                // Disconnect existing device if any
                if self.backend.is_some() {
                    self.disconnect_device().await?;
                }

                match VirtualMsc::open(path.clone(), read_only).await {
                    Ok(msc) => {
                        self.connect_device(
                            DeviceBackend::Virtual(msc),
                            DeviceSource::VirtualDisk {
                                path: path.clone(),
                                read_only,
                            },
                        )
                        .await?;
                    }
                    Err(e) => {
                        let msg = format!("Failed to open {}: {}", path.display(), e);
                        warn!("usbredir: {}", msg);
                        self.events.emit(ChannelEvent::UsbConnectFailed(msg)).await;
                    }
                }
            }

            UsbCommand::DisconnectDevice => {
                self.disconnect_device().await?;
            }
        }
        Ok(())
    }

    /// Attach `backend` to the guest and announce it.
    ///
    /// `source` is the identity the command named, passed in rather
    /// than derived from the backend: the backend's `description` is
    /// formatted for a human and a frontend that tried to recognise a
    /// device by it could not (shakenfist/ryll#775, #837).
    async fn connect_device(&mut self, backend: DeviceBackend, source: DeviceSource) -> Result<()> {
        info!("usbredir: connecting device: {}", backend.description());

        // Send ep_info
        let ep = backend.endpoint_info();
        let mut buf = Vec::new();
        ep.write(&mut buf)?;
        self.send_usbredir(msg_type::EP_INFO, 0, &buf).await?;

        // Send interface_info
        let iface = backend.interface_info();
        buf.clear();
        iface.write(&mut buf)?;
        self.send_usbredir(msg_type::INTERFACE_INFO, 0, &buf)
            .await?;

        // Send device_connect and capture device metadata for tracking.
        let dev = backend.device_info();
        let attached_at_secs = self.traffic.elapsed().as_secs_f64();
        buf.clear();
        dev.write(&mut buf)?;
        self.send_usbredir(msg_type::DEVICE_CONNECT, 0, &buf)
            .await?;

        // Track the device in our active set.
        // Byte counters start at zero and accumulate for as long as
        // this attachment lasts; see `record_device_bytes_to_guest`.
        // The EP_INFO / INTERFACE_INFO / DEVICE_CONNECT messages sent
        // just above precede the entry and so are not counted against
        // it.
        self.redirected_devices.push(RedirectedDevice {
            vendor_id: dev.vendor_id,
            product_id: dev.product_id,
            device_class: dev.device_class,
            attached_at_secs,
            bytes_to_guest: 0,
            bytes_from_guest: 0,
        });
        self.device_connect_total += 1;
        self.last_device_event_ts_secs = Some(attached_at_secs);

        let desc = backend.description();
        self.backend = Some(backend);
        info!("usbredir: device connected: {}", desc);
        self.update_snapshot();
        self.events
            .emit(ChannelEvent::UsbDeviceConnected {
                source,
                description: desc,
            })
            .await;
        Ok(())
    }

    async fn disconnect_device(&mut self) -> Result<()> {
        if self.backend.is_some() {
            info!("usbredir: disconnecting device");
            self.stop_all_interrupt_polls();
            self.send_usbredir(msg_type::DEVICE_DISCONNECT, 0, &[])
                .await?;
            self.backend = None;
            // Remove all tracked devices on disconnect (we send a
            // single DEVICE_DISCONNECT that covers the one backend
            // connection we maintain).
            self.redirected_devices.clear();
            self.device_disconnect_total += 1;
            self.last_device_event_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
            self.update_snapshot();
            self.events.emit(ChannelEvent::UsbDeviceDisconnected).await;
        }
        Ok(())
    }

    // ── Interrupt polling ──────────────────────────────

    async fn start_interrupt_poll(&mut self, endpoint: u8) -> Status {
        // Limit active interrupt polls to prevent resource exhaustion
        if self.interrupt_handles.len() >= 32 {
            warn!("usbredir: too many active interrupt polls");
            return Status::Ioerror;
        }

        if self.interrupt_handles.contains_key(&endpoint) {
            debug!(
                "usbredir: interrupt poll already active for ep={}",
                endpoint
            );
            return Status::Success;
        }

        let Some(ref mut backend) = self.backend else {
            warn!("usbredir: start_interrupt_receiving but no device connected");
            return Status::Ioerror;
        };

        match backend
            .start_interrupt_in(endpoint, self.interrupt_tx.clone())
            .await
        {
            Ok(handle) => {
                self.interrupt_handles.insert(endpoint, handle);
                Status::Success
            }
            Err(e) => {
                warn!(
                    "usbredir: failed to start interrupt poll ep={}: {}",
                    endpoint, e
                );
                Status::Ioerror
            }
        }
    }

    fn stop_interrupt_poll(&mut self, endpoint: u8) {
        if let Some(handle) = self.interrupt_handles.remove(&endpoint) {
            handle.abort();
            debug!("usbredir: stopped interrupt poll ep={}", endpoint);
        }
    }

    fn stop_all_interrupt_polls(&mut self) {
        for (ep, handle) in self.interrupt_handles.drain() {
            handle.abort();
            debug!("usbredir: stopped interrupt poll ep={}", ep);
        }
    }

    async fn forward_interrupt_data(&mut self, idata: InterruptData) -> Result<()> {
        let header = InterruptPacketHeader {
            endpoint: idata.endpoint,
            status: idata.status as u8,
            length: idata.data.len() as u16,
        };
        let mut buf = Vec::new();
        header.write(&mut buf)?;
        buf.extend_from_slice(&idata.data);
        self.send_usbredir(msg_type::INTERRUPT_PACKET, 0, &buf)
            .await
    }

    // ── Hello exchange ─────────────────────────────────

    async fn send_hello(&mut self) -> Result<()> {
        let hello = Hello {
            version: "ryll usb-redir 0.1".to_string(),
            capabilities: RYLL_CAPS,
        };
        info!(
            "usbredir: sending hello: version='{}' caps=0x{:08x}",
            hello.version, hello.capabilities,
        );
        // Capture our caps so the snapshot can surface them.
        self.client_caps = hello.capabilities;
        let mut buf = Vec::new();
        hello.write(&mut buf)?;
        self.send_usbredir(msg_type::HELLO, 0, &buf).await
    }

    // ── Send helpers ───────────────────────────────────

    /// Send a usbredir message wrapped in a SPICEVMC_DATA SPICE message.
    async fn send_usbredir(&mut self, usbredir_type: u32, id: u32, payload: &[u8]) -> Result<()> {
        if self.log_config.verbose {
            let name = msg_type_name(usbredir_type);
            debug!(
                "usbredir: sending {} (id={}, {} bytes)",
                name,
                id,
                payload.len()
            );
        }
        let usbredir_msg = make_usbredir_message(usbredir_type, id, payload);
        self.record_device_bytes_to_guest(usbredir_msg.len());
        self.send_data(&usbredir_msg).await
    }

    /// Attribute `n` usbredir-protocol bytes to the attached device.
    ///
    /// The channel carries at most one backend at a time (see
    /// `connect_device` / `disconnect_device`), so `redirected_devices`
    /// holds at most one entry and "the attached device" is
    /// unambiguous. Bytes that flow before a device is attached — the
    /// hello exchange — belong to no device and are dropped here; the
    /// channel-wide `bytes_in` / `bytes_out` still count them.
    fn record_device_bytes_to_guest(&mut self, n: usize) {
        if let Some(device) = self.redirected_devices.last_mut() {
            device.bytes_to_guest = device.bytes_to_guest.saturating_add(n as u64);
        }
    }

    /// See [`record_device_bytes_to_guest`][Self::record_device_bytes_to_guest].
    fn record_device_bytes_from_guest(&mut self, n: usize) {
        if let Some(device) = self.redirected_devices.last_mut() {
            device.bytes_from_guest = device.bytes_from_guest.saturating_add(n as u64);
        }
    }

    /// Send raw bytes wrapped in a SPICEVMC_DATA SPICE message.
    async fn send_data(&mut self, data: &[u8]) -> Result<()> {
        let msg = make_message(spicevmc_client::DATA, data);
        self.send_with_log(spicevmc_client::DATA, &msg).await
    }

    async fn send_ack(&mut self) -> Result<()> {
        let msg = make_message(spicevmc_client::ACK, &[]);
        self.send_with_log(spicevmc_client::ACK, &msg).await?;
        self.last_ack = self.message_count;
        Ok(())
    }

    async fn send_with_log(&mut self, msg_type: u16, data: &[u8]) -> Result<()> {
        if self.log_config.verbose {
            let msg_type_str = message_names::spicevmc_client(msg_type);
            let payload_size = data.len().saturating_sub(6) as u32;
            logging::log_message("sent", "usbredir", msg_type, msg_type_str, payload_size);
        }
        // Single send path, so this is the only send-count site.
        self.opcodes.record_send(msg_type);
        self.send(data).await
    }

    async fn send(&mut self, data: &[u8]) -> Result<()> {
        if let Some(ref c) = self.capture {
            if !c.packet_sent("usbredir", data) {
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
            // USB-redirection specifics.
            snap.redirected_devices = self.redirected_devices.clone();
            snap.device_connect_total = self.device_connect_total;
            snap.device_disconnect_total = self.device_disconnect_total;
            snap.last_device_event_ts_secs = self.last_device_event_ts_secs;
            snap.bulk_writes_refused = self.bulk_writes_refused;
            snap.decompressed_size_limit_exceeded_count =
                self.decompressed_size_limit_exceeded_count;
            // Protocol caps.
            snap.server_caps = self.server_caps;
            snap.client_caps = self.client_caps;
        }
    }
}

/// Get a human-readable name for a UsbredirPayload variant.
fn payload_type_name(payload: &UsbredirPayload) -> &'static str {
    msg_type_name(match payload {
        UsbredirPayload::Hello(_) => msg_type::HELLO,
        UsbredirPayload::DeviceConnect(_) => msg_type::DEVICE_CONNECT,
        UsbredirPayload::DeviceDisconnect => msg_type::DEVICE_DISCONNECT,
        UsbredirPayload::Reset => msg_type::RESET,
        UsbredirPayload::InterfaceInfo(_) => msg_type::INTERFACE_INFO,
        UsbredirPayload::EpInfo(_) => msg_type::EP_INFO,
        UsbredirPayload::SetConfiguration(_) => msg_type::SET_CONFIGURATION,
        UsbredirPayload::GetConfiguration => msg_type::GET_CONFIGURATION,
        UsbredirPayload::ConfigurationStatus(_) => msg_type::CONFIGURATION_STATUS,
        UsbredirPayload::SetAltSetting(_) => msg_type::SET_ALT_SETTING,
        UsbredirPayload::GetAltSetting(_) => msg_type::GET_ALT_SETTING,
        UsbredirPayload::AltSettingStatus(_) => msg_type::ALT_SETTING_STATUS,
        UsbredirPayload::StartInterruptReceiving(_) => msg_type::START_INTERRUPT_RECEIVING,
        UsbredirPayload::StopInterruptReceiving(_) => msg_type::STOP_INTERRUPT_RECEIVING,
        UsbredirPayload::InterruptReceivingStatus(_) => msg_type::INTERRUPT_RECEIVING_STATUS,
        UsbredirPayload::CancelDataPacket => msg_type::CANCEL_DATA_PACKET,
        UsbredirPayload::FilterReject => msg_type::FILTER_REJECT,
        UsbredirPayload::DeviceDisconnectAck => msg_type::DEVICE_DISCONNECT_ACK,
        UsbredirPayload::ControlPacket { .. } => msg_type::CONTROL_PACKET,
        UsbredirPayload::BulkPacket { .. } => msg_type::BULK_PACKET,
        UsbredirPayload::InterruptPacket { .. } => msg_type::INTERRUPT_PACKET,
        UsbredirPayload::Unknown { msg_type: mt, .. } => *mt,
    })
}

/// The server hello's version string, made safe to log.
///
/// It is up to 64 bytes the server chose. It is sanitised here rather
/// than in an accessor because the usbredir crate does not depend on
/// the protocol crate, and this is its only consumer (STYLEGUIDE.md,
/// "Server-supplied text").
fn hello_version_for_log(hello: &Hello) -> std::borrow::Cow<'_, str> {
    shakenfist_spice_protocol::text::sanitise_untrusted(&hello.version)
}

#[cfg(any(test, feature = "harness"))]
impl crate::channels::test_support::HarnessDispatch for UsbredirChannel {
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
    use std::io::Write as _;
    use std::sync::{Arc, Mutex};

    use tempfile::NamedTempFile;
    use tokio::sync::mpsc;

    use super::{
        hello_version_for_log, BulkPacketHeader, DeviceBackend, Hello, UsbredirChannel,
        UsbredirMessage, UsbredirPayload, VirtualMsc,
    };
    use crate::channels::test_support::{loopback, NullTraffic, TestChannelPeers};
    use crate::channels::{ChannelEvent, DeviceSource, UsbCommand};
    use crate::snapshots::UsbredirSnapshot;
    use crate::{ByteCounter, LogConfig};

    #[test]
    fn a_hello_version_cannot_forge_a_log_line() {
        let hello = Hello {
            version: "qemu 9.0\nWARN forged\u{1b}[2J".to_string(),
            capabilities: 0,
        };
        assert_eq!(
            hello_version_for_log(&hello),
            "qemu 9.0\u{fffd}WARN forged\u{fffd}[2J"
        );
    }

    /// Connecting a virtual disk must announce the identity the
    /// command named, not something derived from it.
    ///
    /// This is the renderer's half of shakenfist/ryll#775 and #837.
    /// The frontend recognises the attached device by comparing this
    /// `source` against the devices it enumerated, so an arm that
    /// reported the wrong one -- a stale path, the read-only flag
    /// dropped -- would put the green dot and the Disconnect button on
    /// the wrong row, or on no row at all, exactly as comparing
    /// display strings did.
    #[tokio::test]
    async fn connecting_a_disk_announces_the_identity_it_was_asked_for() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("disk.img");
        let mut f = std::fs::File::create(&path).expect("create");
        f.write_all(&[0u8; 8192]).expect("write");
        drop(f);

        let (stream, events, mut peers) = loopback().await;
        let (_usb_tx, usb_rx) = mpsc::channel(4);
        let mut channel = UsbredirChannel::new(
            stream,
            events,
            usb_rx,
            Vec::new(),
            None,
            Arc::new(ByteCounter::new()),
            Arc::new(NullTraffic::new()),
            Arc::new(Mutex::new(crate::snapshots::UsbredirSnapshot::default())),
            LogConfig::default(),
        );

        channel
            .handle_usb_command(UsbCommand::ConnectVirtualDisk {
                path: path.clone(),
                read_only: true,
            })
            .await
            .expect("connect");

        let event = loop {
            match peers.events.try_recv() {
                Ok(ChannelEvent::UsbDeviceConnected { source, .. }) => break source,
                Ok(_) => continue,
                Err(e) => panic!("no UsbDeviceConnected event: {e:?}"),
            }
        };
        assert_eq!(
            event,
            DeviceSource::VirtualDisk {
                path,
                read_only: true,
            },
            "the event must name the disk the command named, read-only \
             flag included",
        );
    }

    /// A channel with a virtual disk of `blocks` blocks already
    /// attached, its snapshot, and the peers that keep it alive.
    async fn channel_with_virtual_disk(
        blocks: usize,
    ) -> (
        UsbredirChannel,
        Arc<Mutex<UsbredirSnapshot>>,
        NamedTempFile,
        TestChannelPeers,
    ) {
        let mut image = NamedTempFile::new().expect("temp image");
        image.write_all(&vec![0u8; blocks * 512]).expect("fill");
        image.flush().expect("flush");

        let (stream, events, peers) = loopback().await;
        let (_usb_tx, usb_rx) = mpsc::channel(8);
        let snapshot = Arc::new(Mutex::new(UsbredirSnapshot::default()));
        let mut channel = UsbredirChannel::new(
            stream,
            events,
            usb_rx,
            Vec::new(),
            None,
            Arc::new(ByteCounter::new()),
            Arc::new(NullTraffic::new()),
            Arc::clone(&snapshot),
            LogConfig::default(),
        );
        let msc = VirtualMsc::open(image.path().to_path_buf(), false)
            .await
            .expect("open the image");
        channel.backend = Some(DeviceBackend::Virtual(msc));
        (channel, snapshot, image, peers)
    }

    /// One `BULK_PACKET` on the mass-storage bulk OUT endpoint.
    ///
    /// The endpoint number and the CBW layout are spelled out rather
    /// than shared with `virtual_msc`, whose constants are private to
    /// it; this is the server's side of the wire, which is where the
    /// bytes come from anyway.
    fn bulk_out_message(id: u32, data: Vec<u8>) -> UsbredirMessage {
        UsbredirMessage {
            id,
            payload: UsbredirPayload::BulkPacket {
                header: BulkPacketHeader {
                    endpoint: 2,
                    status: 0,
                    length: (data.len() & 0xFFFF) as u16,
                    stream_id: 0,
                    length_high: ((data.len() >> 16) & 0xFFFF) as u16,
                },
                data,
            },
        }
    }

    /// The 31-byte CBW for a WRITE(10) of one block at LBA 0.
    fn write_one_block_cbw(tag: u32) -> Vec<u8> {
        let mut cbw = vec![0u8; 31];
        cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes()); // "USBC"
        cbw[4..8].copy_from_slice(&tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&512u32.to_le_bytes());
        cbw[12] = 0x00; // data-out
        cbw[14] = 10; // CDB length
        cbw[15] = 0x2A; // WRITE(10)
        cbw[23] = 1; // one block
        cbw
    }

    /// The device's refusal has to reach the bug report, and the
    /// device's own count goes away with the device, so the channel
    /// keeps the total.
    #[tokio::test]
    async fn an_overshooting_data_out_is_counted_in_the_snapshot() {
        let (mut channel, snapshot, _image, _peers) = channel_with_virtual_disk(4).await;

        channel
            .handle_usbredir_message(bulk_out_message(1, write_one_block_cbw(7)))
            .await
            .expect("the CBW opens the data-out phase");
        assert_eq!(snapshot.lock().unwrap().bulk_writes_refused, 0);

        channel
            .handle_usbredir_message(bulk_out_message(2, vec![0xAAu8; 513]))
            .await
            .expect("the overshoot is refused, not an error");
        assert_eq!(snapshot.lock().unwrap().bulk_writes_refused, 1);
    }

    #[tokio::test]
    async fn a_well_formed_data_out_leaves_the_counter_alone() {
        let (mut channel, snapshot, _image, _peers) = channel_with_virtual_disk(4).await;

        channel
            .handle_usbredir_message(bulk_out_message(1, write_one_block_cbw(8)))
            .await
            .expect("the CBW opens the data-out phase");
        channel
            .handle_usbredir_message(bulk_out_message(2, vec![0xAAu8; 512]))
            .await
            .expect("the write happens");
        assert_eq!(snapshot.lock().unwrap().bulk_writes_refused, 0);
    }

    fn compressed_frame(uncompressed_size: u32) -> Vec<u8> {
        let mut payload = vec![0u8]; // compression type 0: stored
        payload.extend_from_slice(&uncompressed_size.to_le_bytes());
        payload
    }

    /// A frame declaring more than the cap is dropped and counted, so
    /// the bug report shows it; one under the cap is not counted.
    #[tokio::test]
    async fn an_oversized_declared_decompression_is_counted_in_the_snapshot() {
        let (mut channel, snapshot, _image, _peers) = channel_with_virtual_disk(1).await;

        channel
            .handle_vmc_compressed_data(&compressed_frame(0))
            .await
            .expect("an empty frame under the cap is fine");
        assert_eq!(
            snapshot
                .lock()
                .unwrap()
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
                .unwrap()
                .decompressed_size_limit_exceeded_count,
            1
        );
    }
}
