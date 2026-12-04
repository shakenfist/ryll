/// Capture session for protocol and display debugging.
///
/// When `--capture <DIR>` is specified, all SPICE protocol
/// traffic and display frames are written to files in the
/// given directory. When not enabled, all methods are no-ops.
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pcap_file::pcap::{PcapHeader, PcapPacket, PcapWriteError, PcapWriter};
use pcap_file::DataLink;
use tracing::{debug, info, warn};

// ── Pcap capture ────────────────────────────────────────

/// Fake IP addresses for pcap headers.
const CLIENT_IP: [u8; 4] = [10, 0, 0, 1];
const SERVER_IP: [u8; 4] = [10, 0, 0, 2];
const SERVER_PORT: u16 = 5900;

/// The snapshot length in every pcap ryll writes: libpcap's maximum,
/// as tcpdump writes. pcap-file refuses a packet longer than the
/// header's snaplen, and its default of 65535 is shorter than a full
/// segment of a large SPICE message (14 bytes of Ethernet ahead of a
/// 65535-byte IPv4 packet), so the first segment of every message over
/// 64 KB used to be dropped.
pub(crate) const PCAP_SNAPLEN: u32 = 262_144;

/// The header for every pcap ryll writes, live capture and bug report
/// alike, so they cannot disagree about what they will accept.
pub(crate) fn pcap_header() -> PcapHeader {
    PcapHeader {
        datalink: DataLink::ETHERNET,
        snaplen: PCAP_SNAPLEN,
        ..Default::default()
    }
}

/// Per-channel pcap writer with TCP state tracking.
///
/// Uses unbuffered I/O so that every packet is flushed to disk
/// immediately.  This means the pcap files survive Ctrl+C / SIGINT
/// without needing an explicit flush on shutdown.
struct PcapChannelWriter {
    path: PathBuf,
    writer: PcapWriter<File>,
    client_seq: u32,
    server_seq: u32,
    client_port: u16,
    /// Frames the pcap refused, on construction or on write. The
    /// first is logged; a pcap missing frames is otherwise
    /// indistinguishable from a quiet one.
    refused_frames: u64,
}

impl PcapChannelWriter {
    fn new(path: PathBuf, client_port: u16) -> anyhow::Result<Self> {
        let file = File::create(&path)?;
        let writer = PcapWriter::with_header(file, pcap_header())?;
        info!("capture: opened {}", path.display());
        Ok(PcapChannelWriter {
            path,
            writer,
            client_seq: 1000,
            server_seq: 2000,
            client_port,
            refused_frames: 0,
        })
    }

    fn write_sent(&mut self, data: &[u8], elapsed: std::time::Duration) {
        self.write_segmented(
            CLIENT_IP,
            self.client_port,
            SERVER_IP,
            SERVER_PORT,
            data,
            elapsed,
        );
        self.client_seq = self.client_seq.wrapping_add(data.len() as u32);
    }

    fn write_received(&mut self, data: &[u8], elapsed: std::time::Duration) {
        self.write_segmented(
            SERVER_IP,
            SERVER_PORT,
            CLIENT_IP,
            self.client_port,
            data,
            elapsed,
        );
        self.server_seq = self.server_seq.wrapping_add(data.len() as u32);
    }

    /// Write data as one or more TCP segments, splitting payloads
    /// that exceed the IPv4 maximum. Delegates segmentation to
    /// the shared `segment_payload` helper; this wrapper handles
    /// the per-direction seq/ack lookup and writes each produced
    /// frame to the pcap.
    fn write_segmented(
        &mut self,
        src_ip: [u8; 4],
        src_port: u16,
        dst_ip: [u8; 4],
        dst_port: u16,
        data: &[u8],
        elapsed: std::time::Duration,
    ) {
        let is_client = src_ip == CLIENT_IP;
        let (seq, ack) = if is_client {
            (self.client_seq, self.server_seq)
        } else {
            (self.server_seq, self.client_seq)
        };
        for frame in segment_payload(src_ip, src_port, dst_ip, dst_port, seq, ack, data) {
            self.write_frame(&frame, elapsed);
        }
    }

    fn write_frame(&mut self, frame: &[u8], elapsed: std::time::Duration) {
        // pcap-file validates a packet on construction as well as on
        // write, and both mean the same thing here: a frame the pcap
        // will not carry. One `Result` keeps `refused_frames` honest.
        let written = PcapPacket::new(elapsed, frame.len() as u32, frame)
            .map_err(PcapWriteError::from)
            .and_then(|packet| self.writer.write_packet(&packet));
        if let Err(e) = written {
            self.refused_frames += 1;
            if self.refused_frames == 1 {
                warn!(
                    "capture: {} refused a {}-byte frame, so it is incomplete: {}",
                    self.path.display(),
                    frame.len(),
                    e
                );
            }
        }
    }
}

/// Split `data` into one or more TCP segments and produce the
/// pcap frame bytes for each. Per-segment seq numbers are
/// `seq + offset`; the caller is responsible for advancing
/// its own stream-wide seq tracking by `data.len()` after
/// this call returns.
///
/// `MAX_PAYLOAD = 65495 = 65535 − 20 (IP) − 20 (TCP)` is the
/// IPv4-frame payload ceiling; `build_tcp_frame` itself
/// fails closed above this, which is what the un-segmented
/// ring path used to trip over.
///
/// Always returns at least one frame. SPICE messages carry a
/// 6-byte header so `data` is non-empty in practice, but if
/// a caller ever passes an empty slice we fall through to a
/// single empty frame rather than returning an empty `Vec` —
/// keeps the "one push = one or more entries" invariant for
/// both the live and ring callers.
pub(crate) fn segment_payload(
    src_ip: [u8; 4],
    src_port: u16,
    dst_ip: [u8; 4],
    dst_port: u16,
    seq: u32,
    ack: u32,
    data: &[u8],
) -> Vec<Vec<u8>> {
    const MAX_PAYLOAD: usize = 65495; // 65535 − 20 (IP) − 20 (TCP)
    let mut frames = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let end = (offset + MAX_PAYLOAD).min(data.len());
        let chunk = &data[offset..end];
        let segment_seq = seq.wrapping_add(offset as u32);
        frames.push(build_tcp_frame(
            src_ip,
            src_port,
            dst_ip,
            dst_port,
            segment_seq,
            ack,
            chunk,
        ));
        offset = end;
    }
    if frames.is_empty() {
        // Pathological: empty payload. Produce a single empty
        // frame so callers don't have to special-case an empty
        // return vec.
        frames.push(build_tcp_frame(
            src_ip, src_port, dst_ip, dst_port, seq, ack, data,
        ));
    }
    frames
}

/// Build a fake Ethernet + IPv4 + TCP frame wrapping `payload`.
///
/// All current callers should route through `segment_payload`,
/// which chunks at `MAX_PAYLOAD = 65495` so the IPv4 ceiling is
/// never exceeded. The `> 65515` defensive check below is
/// therefore expected to be unreachable; if it fires, an
/// unsegmented caller has snuck in. The first hit per process
/// is instrumented with a `Backtrace::force_capture()` so
/// the offending call site can be identified — subsequent hits
/// log the bare warn without a backtrace to keep a busy session
/// from spamming thousands of stacks. Grep `payload too large
/// (FIRST HIT, backtrace follows)` to find the diagnostic line.
pub(crate) fn build_tcp_frame(
    src_ip: [u8; 4],
    src_port: u16,
    dst_ip: [u8; 4],
    dst_port: u16,
    seq: u32,
    ack: u32,
    payload: &[u8],
) -> Vec<u8> {
    use etherparse::{Ethernet2Header, IpNumber, Ipv4Header, TcpHeader};

    let tcp_payload_len = payload.len();

    let mut tcp = TcpHeader::new(src_port, dst_port, seq, 65535);
    tcp.acknowledgment_number = ack;
    tcp.ack = true;

    let ip_payload_len = tcp.header_len() + tcp_payload_len;
    if ip_payload_len > 65515 {
        // One-shot backtrace: AtomicBool guard so the first
        // firing per process captures a stack (via
        // force_capture, which ignores RUST_BACKTRACE — we want
        // the trace regardless of how the binary was launched),
        // and every subsequent firing emits only the bare warn.
        static BACKTRACE_CAPTURED: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if !BACKTRACE_CAPTURED.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let bt = std::backtrace::Backtrace::force_capture();
            warn!(
                "build_tcp_frame: payload too large for IPv4 ({} bytes), \
                 dropping (FIRST HIT, backtrace follows)\n{:?}",
                ip_payload_len, bt
            );
        } else {
            warn!(
                "build_tcp_frame: payload too large for IPv4 ({} bytes), dropping",
                ip_payload_len
            );
        }
        return Vec::new();
    }
    let mut ipv4 = Ipv4Header::new(ip_payload_len as u16, 64, IpNumber::TCP, src_ip, dst_ip)
        .expect("payload length checked above");
    ipv4.dont_fragment = true;

    tcp.checksum = tcp.calc_checksum_ipv4(&ipv4, payload).unwrap_or(0);

    let eth = Ethernet2Header {
        source: [0x02, 0x00, 0x00, 0x00, 0x00, 0x01],
        destination: [0x02, 0x00, 0x00, 0x00, 0x00, 0x02],
        ether_type: etherparse::ether_type::IPV4,
    };

    let mut frame = Vec::with_capacity(14 + 20 + tcp.header_len() + tcp_payload_len);
    eth.write(&mut frame).ok();
    ipv4.write(&mut frame).ok();
    tcp.write(&mut frame).ok();
    frame.extend_from_slice(payload);
    frame
}

/// Map channel name to a unique client port number.
pub(crate) fn channel_port(channel: &str) -> u16 {
    match channel {
        "main" => 10001,
        "display" => 10002,
        "inputs" => 10003,
        "cursor" => 10004,
        "usbredir" => 10009,
        _ => 10099,
    }
}

/// Known channel names that get pcap writers.
const CHANNELS: &[&str] = &["main", "display", "cursor", "inputs", "usbredir"];

/// Map an incoming channel name to its `&'static str` entry in
/// `CHANNELS`. Returning `&'static str` lets `PcapQueueItem`
/// carry the name without an allocation per enqueue. Names not
/// in `CHANNELS` (e.g. `"webdav"`, `"playback"`) return `None`
/// and are dropped at the call-site before any queue work.
fn channel_static(name: &str) -> Option<&'static str> {
    CHANNELS.iter().copied().find(|&c| c == name)
}

// ── Pcap writer thread ──────────────────────────────────

/// Bound on the queue feeding the dedicated pcap writer thread. In
/// steady state with a keeping-up writer the queue sits near zero;
/// the cap exists so a slow disk burst is dropped rather than
/// allowed to back-pressure the SPICE socket. See
/// `docs/diagnostics.md` ("Diagnosing video not keeping up").
const PCAP_QUEUE_CAPACITY: usize = 1024;

/// Direction of a queued packet.
#[derive(Debug, Clone, Copy)]
enum PcapDirection {
    Sent,
    Received,
}

/// One queued pcap write. `payload` is `Arc<[u8]>` so the
/// hot-path enqueue copies into a single allocation that the
/// writer thread consumes by reference. `elapsed` is captured at
/// enqueue time so pcap timestamps reflect wire arrival, not
/// the writer thread's later dequeue.
#[derive(Debug)]
struct PcapQueueItem {
    channel: &'static str,
    direction: PcapDirection,
    payload: Arc<[u8]>,
    elapsed: Duration,
}

/// Body of the long-lived thread that owns every
/// `PcapChannelWriter` and drains the shared queue. Returns when
/// the sender is dropped (signalled by `CaptureSession::close`).
fn pcap_writer_loop(
    rx: Receiver<PcapQueueItem>,
    mut writers: HashMap<&'static str, PcapChannelWriter>,
) {
    for item in rx {
        let Some(writer) = writers.get_mut(item.channel) else {
            // Channel name not in CHANNELS. channel_static would
            // have rejected this at enqueue time, but treat
            // defensively so a future channel-name typo doesn't
            // panic the writer thread.
            continue;
        };
        match item.direction {
            PcapDirection::Sent => writer.write_sent(&item.payload, item.elapsed),
            PcapDirection::Received => writer.write_received(&item.payload, item.elapsed),
        }
    }
    debug!("capture: pcap writer thread drained and exiting");
}

// ── Video capture ───────────────────────────────────────

/// Nominal frame rate handed to the H.264 encoder's rate
/// controller. Capture has no cadence of its own — it encodes
/// whatever the SPICE session delivers, whenever it arrives — but
/// the encoder needs a number to budget against, and the MP4
/// sample writer already assumes ~30fps (the 33ms placeholder
/// duration on the first sample, below).
const CAPTURE_NOMINAL_FPS: u32 = 30;

/// H.264 video writer with lazy initialisation.
///
/// Created on the first frame() call once we know the
/// surface dimensions. Encodes RGBA → YUV420 → H.264
/// and muxes into an MP4 container.
struct VideoWriter {
    encoder: shakenfist_spice_renderer::H264Encoder,
    mp4_writer: mp4::Mp4Writer<File>,
    track_id: u32,
    width: u32,
    height: u32,
    frame_count: u64,
    last_timestamp_ms: u64,
}

impl VideoWriter {
    /// Create a new video writer, encoding the first frame.
    fn new(
        dir: &std::path::Path,
        pixels: &[u8],
        width: u32,
        height: u32,
        timestamp_ms: u64,
    ) -> Option<Self> {
        use mp4::{AvcConfig, MediaConfig, Mp4Config, TrackConfig, TrackType};
        use shakenfist_spice_renderer::{even_dimensions, H264Encoder};

        // openh264 requires even dimensions; H264Encoder enforces this.
        let (w, h) = even_dimensions(width, height);

        let mut encoder = match H264Encoder::new(w, h, CAPTURE_NOMINAL_FPS) {
            Ok(e) => e,
            Err(e) => {
                warn!("capture: failed to create H.264 encoder: {}", e);
                return None;
            }
        };

        let source_len = (width as usize) * (height as usize) * 4;
        if pixels.len() < source_len {
            warn!(
                "capture: first frame too short: {} bytes, need {}",
                pixels.len(),
                source_len
            );
            return None;
        }
        // Hand the encoder the *source* rectangle and let it crop.
        // Taking the first w*h*4 bytes of an odd-width surface reads
        // across row boundaries and shears the picture by a pixel per
        // row, which is what this used to do.
        let rgba = &pixels[..source_len];

        // First frame is implicitly an IDR (openh264 default); no need
        // to force_keyframe.
        let frame = match encoder.encode_cropped(rgba, width, height, false) {
            Ok(f) => f,
            Err(e) => {
                warn!("capture: failed to encode first frame: {}", e);
                return None;
            }
        };

        // Strip Annex-B start codes and partition NALs.
        let mut sps: Vec<u8> = Vec::new();
        let mut pps: Vec<u8> = Vec::new();
        let mut avcc_frame_data: Vec<u8> = Vec::new();
        let mut is_sync = false;

        for annex_b_nal in &frame.nal_units {
            if annex_b_nal.len() < 5 {
                continue;
            }
            debug_assert_eq!(
                &annex_b_nal[0..4],
                &[0x00, 0x00, 0x00, 0x01],
                "H264Encoder must emit Annex-B start codes"
            );
            let raw_nal = &annex_b_nal[4..];
            let nal_type = raw_nal[0] & 0x1F;
            match nal_type {
                7 => sps = raw_nal.to_vec(),
                8 => pps = raw_nal.to_vec(),
                5 => {
                    is_sync = true;
                    // SPS/PPS go in the AvcConfig, not the sample.
                    // Slices go in the sample, AVCC-framed (each with
                    // its own length prefix).
                    append_avcc_nal(&mut avcc_frame_data, raw_nal);
                }
                _ => {
                    append_avcc_nal(&mut avcc_frame_data, raw_nal);
                }
            }
        }

        if sps.is_empty() || pps.is_empty() || avcc_frame_data.is_empty() {
            warn!(
                "capture: encoder did not produce SPS/PPS/IDR \
                 (sps={} pps={} frame={})",
                sps.len(),
                pps.len(),
                avcc_frame_data.len()
            );
            return None;
        }

        // Create MP4 writer
        let path = dir.join("display.mp4");
        let file = match File::create(&path) {
            Ok(f) => f,
            Err(e) => {
                warn!("capture: failed to create {}: {}", path.display(), e);
                return None;
            }
        };

        let fourcc = |s: &str| str::parse(s).expect("valid fourcc literal");
        let mp4_config = Mp4Config {
            major_brand: fourcc("isom"),
            minor_version: 512,
            compatible_brands: vec![
                fourcc("isom"),
                fourcc("iso2"),
                fourcc("avc1"),
                fourcc("mp41"),
            ],
            timescale: 1000,
        };

        let mut mp4_writer = match mp4::Mp4Writer::write_start(file, &mp4_config) {
            Ok(w) => w,
            Err(e) => {
                warn!("capture: failed to create MP4 writer: {}", e);
                return None;
            }
        };

        let avc_config = AvcConfig {
            width: w as u16,
            height: h as u16,
            seq_param_set: sps,
            pic_param_set: pps,
        };

        let track_config = TrackConfig {
            track_type: TrackType::Video,
            timescale: 1000,
            language: String::from("und"),
            media_conf: MediaConfig::AvcConfig(avc_config),
        };

        if let Err(e) = mp4_writer.add_track(&track_config) {
            warn!("capture: failed to add video track: {}", e);
            return None;
        }

        let track_id = 1;

        // avcc_frame_data is already properly AVCC-framed (each NAL
        // has its own 4-byte length prefix).
        let sample = mp4::Mp4Sample {
            start_time: timestamp_ms,
            duration: 33, // placeholder until next frame
            rendering_offset: 0,
            is_sync,
            bytes: bytes::Bytes::from(avcc_frame_data),
        };

        if let Err(e) = mp4_writer.write_sample(track_id, &sample) {
            warn!("capture: failed to write first video sample: {}", e);
            return None;
        }

        info!("capture: opened {} ({}x{} H.264)", path.display(), w, h);

        Some(VideoWriter {
            encoder,
            mp4_writer,
            track_id,
            width: w,
            height: h,
            frame_count: 1,
            last_timestamp_ms: timestamp_ms,
        })
    }

    /// Encode and write a subsequent frame.
    fn write_frame(&mut self, pixels: &[u8], width: u32, height: u32, timestamp_ms: u64) {
        // `self.width`/`self.height` are the encoder's rounded size,
        // so the incoming size has to be rounded before it is
        // compared — otherwise an odd surface reads as a resolution
        // change on its second frame and video stops.
        let (w, h) = shakenfist_spice_renderer::even_dimensions(width, height);
        if w != self.width || h != self.height {
            warn!(
                "capture: surface dimensions changed {}x{} -> {}x{}, stopping video",
                self.width, self.height, w, h
            );
            return;
        }

        let source_len = (width as usize) * (height as usize) * 4;
        if pixels.len() < source_len {
            return;
        }
        let rgba = &pixels[..source_len];

        let frame = match self.encoder.encode_cropped(rgba, width, height, false) {
            Ok(f) => f,
            Err(e) => {
                warn!("capture: H.264 encode failed: {}", e);
                return;
            }
        };

        let mut avcc_frame_data: Vec<u8> = Vec::new();
        let mut is_sync = false;

        for annex_b_nal in &frame.nal_units {
            if annex_b_nal.len() < 5 {
                continue;
            }
            let raw_nal = &annex_b_nal[4..];
            let nal_type = raw_nal[0] & 0x1F;
            if nal_type == 5 {
                is_sync = true;
            }
            // Skip in-band SPS/PPS: they're already in the AvcConfig.
            // The encoder may re-emit them after a forced keyframe;
            // capture mode never forces, so this is mostly defensive.
            if nal_type == 7 || nal_type == 8 {
                continue;
            }
            append_avcc_nal(&mut avcc_frame_data, raw_nal);
        }

        if avcc_frame_data.is_empty() {
            return;
        }

        let duration_ms = timestamp_ms.saturating_sub(self.last_timestamp_ms).max(1) as u32;

        let sample = mp4::Mp4Sample {
            start_time: timestamp_ms,
            duration: duration_ms,
            rendering_offset: 0,
            is_sync,
            bytes: bytes::Bytes::from(avcc_frame_data),
        };

        if let Err(e) = self.mp4_writer.write_sample(self.track_id, &sample) {
            warn!("capture: failed to write video sample: {}", e);
            return;
        }

        self.last_timestamp_ms = timestamp_ms;
        self.frame_count += 1;
    }

    /// Finalise the MP4 container.
    fn close(&mut self) {
        if let Err(e) = self.mp4_writer.write_end() {
            warn!("capture: failed to finalise MP4: {}", e);
        } else {
            info!("capture: video closed ({} frames)", self.frame_count);
        }
    }
}

/// Append a NAL body to an AVCC-framed buffer. AVCC requires each
/// NAL to be prefixed with its own 4-byte big-endian length.
fn append_avcc_nal(out: &mut Vec<u8>, raw_nal: &[u8]) {
    let len = raw_nal.len() as u32;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(raw_nal);
}

/// Re-export from bugreport module to avoid duplication.
fn chrono_now() -> String {
    crate::bugreport::chrono_now()
}

// ── Video writer thread ─────────────────────────────────

/// Bound on the queue feeding the dedicated video encoder thread.
/// Smaller than `PCAP_QUEUE_CAPACITY` because per-item payload is
/// dominated by full RGBA surface bytes (~8 MB at 1080p, ~33 MB
/// at 4K). Eight slots absorb ~100-250 ms of encoder backlog at
/// typical SPICE presentation rates before drops begin. See
/// `docs/diagnostics.md` ("Diagnosing video not keeping up").
const VIDEO_QUEUE_CAPACITY: usize = 8;

/// One queued frame for the encoder thread. `pixels` is
/// `Arc<[u8]>` so the egui hot-path enqueue copies the
/// surface once and the encoder thread consumes it by
/// reference. `timestamp_ms` is captured at enqueue time so
/// MP4 presentation timestamps reflect when the frame was
/// produced, not when the encoder caught up.
#[derive(Debug)]
struct VideoQueueItem {
    surface_id: u32,
    pixels: Arc<[u8]>,
    width: u32,
    height: u32,
    timestamp_ms: u64,
}

/// Body of the long-lived thread that owns the `VideoWriter`. Lazily
/// initialises it from the first received frame's dimensions
/// rather than requiring them up front. When the sender drops,
/// drains any in-flight items, then finalises the MP4 by calling
/// `VideoWriter::close()` — which writes the moov atom and makes
/// the file playable.
fn video_writer_loop(rx: Receiver<VideoQueueItem>, dir: PathBuf) {
    let mut writer: Option<VideoWriter> = None;
    let mut init_attempted = false;

    for item in rx {
        // Only surface 0 is recorded today; non-primary
        // surfaces are dropped silently. The filter lives in
        // the thread so the hot-path enqueue stays uniformly
        // cheap.
        if item.surface_id != 0 {
            debug!("capture: skipping non-primary surface {}", item.surface_id);
            continue;
        }
        if writer.is_none() && !init_attempted {
            init_attempted = true;
            writer = VideoWriter::new(
                &dir,
                &item.pixels,
                item.width,
                item.height,
                item.timestamp_ms,
            );
            // VideoWriter::new() writes the first frame as
            // part of init, so no separate write_frame call.
            continue;
        }
        if let Some(vw) = writer.as_mut() {
            vw.write_frame(&item.pixels, item.width, item.height, item.timestamp_ms);
        }
    }
    // Sender dropped → write the MP4 moov atom and exit.
    if let Some(mut vw) = writer.take() {
        vw.close();
    }
    debug!("capture: video writer thread drained and exiting");
}

// ── Capture session ─────────────────────────────────────

/// Optional gate a writer thread waits on before it starts
/// draining its queue. Production code passes `None`; tests hold
/// the write lock to stop the writers draining, so they can fill
/// the bounded queues deterministically, then drop the guard to
/// release them.
type StartGate = Option<Arc<RwLock<()>>>;

/// How long [`CaptureSession::close_and_wait`] waits for the
/// writer threads before giving up. A healthy encoder drains its
/// at most `VIDEO_QUEUE_CAPACITY` frames and writes the moov atom
/// in well under a second; this bound only matters when an
/// encode or a write is wedged (a stalled network filesystem,
/// say), and stops that from hanging process exit. The Ctrl+C
/// handler only raises a flag, so a second Ctrl+C would not help.
const WRITER_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// The writer threads, and a way to wait for them with a timeout.
struct WriterThreads {
    /// Every writer thread holds a clone of this channel's sender
    /// for its whole life and nothing ever sends on it, so a
    /// receive disconnects once every writer has exited. That
    /// includes exiting by panic: unwinding drops the sender too.
    /// `JoinHandle::join` has no timeout; this does.
    exited: Receiver<()>,
    /// Join handles, labelled for the panic log.
    handles: Vec<(&'static str, JoinHandle<()>)>,
}

/// Spawn a named writer thread that waits on `gate` (if any) and
/// then runs `body` until its queue's sender is dropped. The
/// thread holds `exited` until it ends; see [`WriterThreads`].
fn spawn_writer_thread<F>(
    name: &str,
    gate: StartGate,
    exited: Sender<()>,
    body: F,
) -> anyhow::Result<JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let _exited = exited;
            if let Some(gate) = gate {
                // A poisoned gate only means a test panicked while
                // holding it; either way the gate is open now.
                drop(gate.read());
            }
            body();
        })?;
    Ok(handle)
}

/// Holds state for an active capture session.
///
/// The pcap and MP4 writers each run on a dedicated OS thread
/// owned by the session, not on a tokio task. The session is
/// built in `main()` before any tokio runtime exists, and in GUI
/// mode it outlives each per-connection runtime (a reconnect
/// builds a fresh one), so it must not depend on whichever
/// runtime happens to be current. The writers' work — unbuffered
/// file writes and H.264 encoding — is blocking anyway.
pub struct CaptureSession {
    /// Output directory for capture files.
    pub dir: PathBuf,
    /// Timestamp of session start, for relative timing.
    pub start: Instant,
    /// Sender side of the queue feeding the dedicated pcap
    /// writer thread. Held inside `Mutex<Option<>>` so `close()`
    /// can `take()` it and drop it, signalling the writer thread
    /// to drain and exit.
    queue_tx: Mutex<Option<SyncSender<PcapQueueItem>>>,
    /// Sender side of the queue feeding the dedicated H.264/MP4
    /// encoder thread. Held inside `Mutex<Option<>>` so `close()`
    /// can `take()` it and drop it, signalling the encoder thread
    /// to drain, finalise the MP4 (moov atom), and exit.
    video_tx: Mutex<Option<SyncSender<VideoQueueItem>>>,
    /// The pcap and encoder threads. Taken by the first
    /// `close_and_wait()`, which holds the lock while it waits,
    /// so a concurrent caller blocks until that wait is over and
    /// later calls and `Drop` find `None` and return at once.
    writer_threads: Mutex<Option<WriterThreads>>,
    /// Guard against duplicate close() calls (explicit + Drop).
    closed: std::sync::atomic::AtomicBool,
}

impl CaptureSession {
    /// Create a new capture session writing to `dir`.
    ///
    /// Writes a `metadata.json` file with session context (platform,
    /// version, connection target) so that capture directories are
    /// self-describing when shared for bug reports, then starts the
    /// pcap and video writer threads. Needs no tokio runtime.
    ///
    /// `target` is
    /// [`ConnectionConfig::display_target`](shakenfist_spice_protocol::ConnectionConfig::display_target),
    /// not a raw
    /// `host:port`: under an HTTP CONNECT tunnel (a Proxmox `.vv`'s
    /// `proxy=`), `host` is a signed pseudo-hostname, and a capture
    /// directory is exactly the kind of artefact that gets attached
    /// to a bug report, so the ticket must not land in it either.
    pub fn new(dir: PathBuf, target: &str, tls_port: Option<u16>) -> anyhow::Result<Self> {
        Self::with_start_gate(dir, target, tls_port, None)
    }

    /// `new`, with an optional [`StartGate`] the writer threads
    /// wait on before draining. Only tests pass `Some`.
    fn with_start_gate(
        dir: PathBuf,
        target: &str,
        tls_port: Option<u16>,
        gate: StartGate,
    ) -> anyhow::Result<Self> {
        fs::create_dir_all(&dir)?;
        info!("capture: writing to {}", dir.display());

        // Write session metadata
        Self::write_metadata(&dir, target, tls_port)?;

        let mut writers: HashMap<&'static str, PcapChannelWriter> = HashMap::new();
        for &channel in CHANNELS {
            let path = dir.join(format!("{}.pcap", channel));
            let port = channel_port(channel);
            let writer = PcapChannelWriter::new(path, port)?;
            writers.insert(channel, writer);
        }

        let (exited_tx, exited_rx) = mpsc::channel();

        // If the second spawn fails, returning drops `queue_tx`,
        // so the first thread drains its empty queue and exits.
        let (queue_tx, queue_rx) = mpsc::sync_channel(PCAP_QUEUE_CAPACITY);
        let pcap_thread = spawn_writer_thread(
            "ryll-capture-pcap",
            gate.clone(),
            exited_tx.clone(),
            move || pcap_writer_loop(queue_rx, writers),
        )?;

        let (video_tx, video_rx) = mpsc::sync_channel(VIDEO_QUEUE_CAPACITY);
        let video_dir = dir.clone();
        let video_thread = spawn_writer_thread("ryll-capture-video", gate, exited_tx, move || {
            video_writer_loop(video_rx, video_dir)
        })?;

        Ok(CaptureSession {
            dir,
            start: Instant::now(),
            queue_tx: Mutex::new(Some(queue_tx)),
            video_tx: Mutex::new(Some(video_tx)),
            writer_threads: Mutex::new(Some(WriterThreads {
                exited: exited_rx,
                handles: vec![("pcap", pcap_thread), ("video", video_thread)],
            })),
            closed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Write a metadata.json file describing this capture session.
    fn write_metadata(
        dir: &std::path::Path,
        target: &str,
        tls_port: Option<u16>,
    ) -> anyhow::Result<()> {
        use std::io::Write;

        let path = dir.join("metadata.json");
        let mut f = File::create(&path)?;

        let version = env!("CARGO_PKG_VERSION");
        let git_sha = env!("RYLL_GIT_SHA");
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        let tls_str = match tls_port {
            Some(p) => format!("{}", p),
            None => String::from("null"),
        };

        // Simple hand-written JSON to avoid a serde dependency
        write!(
            f,
            "{{\n\
             \x20 \"ryll_version\": \"{}\",\n\
             \x20 \"ryll_git_sha\": \"{}\",\n\
             \x20 \"platform_os\": \"{}\",\n\
             \x20 \"platform_arch\": \"{}\",\n\
             \x20 \"target\": \"{}\",\n\
             \x20 \"target_tls_port\": {},\n\
             \x20 \"capture_started\": \"{}\"\n\
             }}\n",
            version,
            git_sha,
            os,
            arch,
            target.replace('\\', "\\\\").replace('"', "\\\""),
            tls_str,
            chrono_now(),
        )?;

        info!("capture: wrote {}", path.display());
        Ok(())
    }

    /// Record a packet sent by the client on the given channel.
    /// Returns `true` if the packet was queued to the writer
    /// thread, `false` if the queue was full (the packet was
    /// dropped) or the channel name is not in `CHANNELS` (no
    /// writer exists).
    pub fn packet_sent(&self, channel: &str, data: &[u8]) -> bool {
        self.enqueue(channel, PcapDirection::Sent, data)
    }

    /// Record a packet received from the server on the given
    /// channel. Same `bool` semantics as `packet_sent`.
    pub fn packet_received(&self, channel: &str, data: &[u8]) -> bool {
        self.enqueue(channel, PcapDirection::Received, data)
    }

    fn enqueue(&self, channel: &str, direction: PcapDirection, data: &[u8]) -> bool {
        let Some(channel) = channel_static(channel) else {
            // Channels not in CHANNELS (e.g. webdav, playback) have
            // no pcap writer. Matches today's silent-drop behaviour
            // at the writer-thread dispatch level, but avoids enqueue
            // and Arc allocation overhead for these channels.
            return true;
        };
        let tx_guard = self.queue_tx.lock().expect("lock poisoned");
        let Some(tx) = tx_guard.as_ref() else {
            // close() has run; treat as drop.
            return false;
        };
        let item = PcapQueueItem {
            channel,
            direction,
            payload: Arc::from(data),
            elapsed: self.start.elapsed(),
        };
        tx.try_send(item).is_ok()
    }

    /// Record a display frame after a MARK boundary. Returns
    /// `true` if the frame was enqueued to the encoder thread,
    /// `false` if the encoder's queue was full and the frame
    /// was dropped, or if the session has been closed. The
    /// surface-0 filter and lazy `VideoWriter::new()` both
    /// run on the encoder thread; this method only allocates
    /// the `Arc<[u8]>` for the pixel buffer and `try_send`s.
    pub fn frame(&self, surface_id: u32, pixels: &[u8], width: u32, height: u32) -> bool {
        let tx_guard = self.video_tx.lock().expect("lock poisoned");
        let Some(tx) = tx_guard.as_ref() else {
            return false; // close() has run
        };
        let item = VideoQueueItem {
            surface_id,
            pixels: Arc::from(pixels),
            width,
            height,
            timestamp_ms: self.start.elapsed().as_millis() as u64,
        };
        tx.try_send(item).is_ok()
    }

    /// Stop accepting capture data and let the writers finish.
    ///
    /// Takes `&self` so it can be called through an `Arc`
    /// (including from the sync egui frame-update path).
    /// Drops both queue senders; the dedicated writer threads
    /// observe the sender drop, drain any in-flight items,
    /// and exit on their own. The encoder thread additionally
    /// runs `VideoWriter::close()` (writes the MP4 moov atom)
    /// after its loop exits.
    ///
    /// `close()` does *not* wait for the writer threads: two of
    /// the four close call sites are inside the egui
    /// `App::update` method, which must not block on the encoder
    /// draining its queue. Use [`close_and_wait`] where blocking
    /// is acceptable.
    ///
    /// [`close_and_wait`]: CaptureSession::close_and_wait
    ///
    /// **Caveat**: MP4 finalisation is not synchronous with
    /// `close()`. A bug report assembled within milliseconds
    /// of `close()` may see a not-yet-finalised (unplayable)
    /// MP4. Finalising here instead would block the caller on
    /// the encoder draining, which the `App::update` call sites
    /// above must not do, so the moov atom is written on the
    /// encoder thread once the sender drops. [`close_and_wait`]
    /// waits for that, and the exit paths in `main` use it, so a
    /// clean exit still leaves a playable file. The trade-off is
    /// recorded under "Unbuffered capture I/O on dedicated
    /// threads" in `docs/design-decisions.md`.
    pub fn close(&self) {
        if self.closed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return; // already closed
        }
        // Drop the pcap sender so its writer thread drains and exits.
        drop(self.queue_tx.lock().expect("lock poisoned").take());
        // Drop the video sender so its encoder thread drains,
        // finalises the MP4 (writes the moov atom), and exits.
        drop(self.video_tx.lock().expect("lock poisoned").take());
        info!("capture: session closed ({})", self.dir.display());
    }

    /// `close()`, then block until both writer threads have
    /// drained their queues and exited, so the MP4 carries its
    /// moov atom when this returns. Gives up with a warning
    /// after [`WRITER_EXIT_TIMEOUT`], leaving the threads
    /// detached and the MP4 possibly unfinalised, rather than
    /// hang process exit on a wedged encoder or write.
    /// Idempotent, and safe to call concurrently: a second caller
    /// blocks until the first has finished waiting.
    ///
    /// The process exit paths in `main` call this on the main
    /// thread. They cannot rely on `Drop` alone: in GUI mode a
    /// detached connection thread holds its own clone of the
    /// session, so the last `Arc` may still be alive when `main`
    /// returns, and the process would exit with the encoder
    /// mid-finalisation.
    ///
    /// Blocks for as long as the encoder takes to drain at most
    /// `VIDEO_QUEUE_CAPACITY` frames — up to hundreds of
    /// milliseconds at 4K — so do not call it from the egui
    /// `App::update` path or a tokio worker.
    pub fn close_and_wait(&self) {
        self.close_and_wait_for(WRITER_EXIT_TIMEOUT);
    }

    /// [`close_and_wait`] with an explicit timeout, so tests need
    /// not wait out the production one.
    ///
    /// [`close_and_wait`]: CaptureSession::close_and_wait
    fn close_and_wait_for(&self, timeout: Duration) {
        self.close();
        // Held for the whole wait: see `writer_threads`.
        let mut guard = self.writer_threads.lock().expect("lock poisoned");
        let Some(writers) = guard.take() else {
            return;
        };
        match writers.exited.recv_timeout(timeout) {
            // Nothing sends, so `Ok` cannot happen; disconnection
            // means every writer thread has exited.
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
            Err(RecvTimeoutError::Timeout) => {
                warn!(
                    "capture: writer threads still running after {:?}, not waiting; \
                     display.mp4 in {} may be unfinalised",
                    timeout,
                    self.dir.display()
                );
                return;
            }
        }
        for (name, handle) in writers.handles {
            if handle.join().is_err() {
                warn!("capture: {} writer thread panicked", name);
            }
        }
    }
}

impl Drop for CaptureSession {
    /// Closes the session and waits for the writers, as
    /// [`CaptureSession::close_and_wait`]. When an exit path has
    /// already called that, there is nothing left to wait for;
    /// otherwise this blocks whichever thread drops the last
    /// `Arc`, for at most [`WRITER_EXIT_TIMEOUT`].
    fn drop(&mut self) {
        self.close_and_wait();
    }
}

/// Bridge `CaptureSession` into the renderer's `CaptureSink`
/// trait so that channel handlers can receive it as
/// `Arc<dyn CaptureSink>` without taking a concrete dependency
/// on this module.
impl shakenfist_spice_renderer::CaptureSink for CaptureSession {
    fn packet_sent(&self, channel: &str, data: &[u8]) -> bool {
        CaptureSession::packet_sent(self, channel, data)
    }

    fn packet_received(&self, channel: &str, data: &[u8]) -> bool {
        CaptureSession::packet_received(self, channel, data)
    }

    fn frame(&self, surface_id: u32, pixels: &[u8], width: u32, height: u32) -> bool {
        CaptureSession::frame(self, surface_id, pixels, width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_payload_single_segment_under_max() {
        // A 1000-byte payload fits in one IPv4 frame; the
        // helper must return exactly one frame with the full
        // payload appended after the headers.
        let frames = segment_payload(
            CLIENT_IP,
            10001,
            SERVER_IP,
            SERVER_PORT,
            1234,
            5678,
            &[0u8; 1000],
        );
        assert_eq!(frames.len(), 1);
        // Frame size = ethernet(14) + ipv4(20) + tcp(20) + payload(1000).
        assert_eq!(frames[0].len(), 14 + 20 + 20 + 1000);
    }

    #[test]
    fn segment_payload_split_at_max() {
        // A 130 000-byte payload must produce 2 frames: the first with
        // 65 495 bytes of payload, the second with the 64 505-byte tail.
        let payload = vec![0u8; 130_000];
        let frames = segment_payload(CLIENT_IP, 10002, SERVER_IP, SERVER_PORT, 0, 0, &payload);
        assert_eq!(frames.len(), 2, "130KB payload should split into 2 frames");
        const HEADERS: usize = 14 + 20 + 20;
        assert_eq!(frames[0].len(), HEADERS + 65_495);
        assert_eq!(frames[1].len(), HEADERS + (130_000 - 65_495));
    }

    #[test]
    fn segment_payload_seqs_chain_correctly() {
        // Per-segment seq must be base + offset. Parse the
        // 4-byte big-endian seq field out of each frame's TCP
        // header (offset 14 + 20 + 4 = 38 bytes into the frame).
        let payload = vec![0u8; 200_000];
        let base_seq: u32 = 0x1000_0000;
        let frames = segment_payload(
            CLIENT_IP,
            10003,
            SERVER_IP,
            SERVER_PORT,
            base_seq,
            0,
            &payload,
        );
        assert_eq!(frames.len(), 4, "200KB payload should split into 4 frames");
        let extract_seq = |frame: &[u8]| -> u32 {
            // Ethernet 14, IPv4 20, then TCP header. Seq is at
            // bytes 4..8 of the TCP header, big-endian.
            let off = 14 + 20 + 4;
            u32::from_be_bytes([frame[off], frame[off + 1], frame[off + 2], frame[off + 3]])
        };
        assert_eq!(extract_seq(&frames[0]), base_seq);
        assert_eq!(extract_seq(&frames[1]), base_seq.wrapping_add(65_495));
        assert_eq!(extract_seq(&frames[2]), base_seq.wrapping_add(130_990));
        assert_eq!(extract_seq(&frames[3]), base_seq.wrapping_add(196_485));
    }

    // ── Boundary + edge cases (wave 2b audit follow-up) ─────

    #[test]
    fn segment_payload_empty_data_returns_one_empty_frame() {
        // Pathological / hardening case from the function's
        // doc comment: empty payload must still produce
        // exactly one frame (the empty-frame fallback) so the
        // caller's "one push = one or more entries" invariant
        // holds. The frame contains only headers.
        let frames = segment_payload(CLIENT_IP, 10001, SERVER_IP, SERVER_PORT, 0, 0, &[]);
        assert_eq!(
            frames.len(),
            1,
            "empty payload must still produce one frame"
        );
        assert_eq!(frames[0].len(), 14 + 20 + 20, "empty frame is headers only");
    }

    #[test]
    fn segment_payload_exactly_at_max_payload_one_frame() {
        // MAX_PAYLOAD = 65 495 — the largest payload that fits
        // in a single IPv4 frame. Must produce exactly one
        // frame; off-by-one in the split condition would
        // silently produce two.
        let payload = vec![0u8; 65_495];
        let frames = segment_payload(CLIENT_IP, 10001, SERVER_IP, SERVER_PORT, 0, 0, &payload);
        assert_eq!(
            frames.len(),
            1,
            "exactly MAX_PAYLOAD bytes must fit in one frame"
        );
        assert_eq!(frames[0].len(), 14 + 20 + 20 + 65_495);
    }

    #[test]
    fn segment_payload_one_byte_over_max_payload_splits() {
        // The next byte past MAX_PAYLOAD must produce two
        // frames: the first with MAX_PAYLOAD bytes, the
        // second with 1 byte. Off-by-one in the other
        // direction would keep this in one frame.
        let payload = vec![0u8; 65_496];
        let frames = segment_payload(CLIENT_IP, 10001, SERVER_IP, SERVER_PORT, 0, 0, &payload);
        assert_eq!(frames.len(), 2, "one byte past MAX_PAYLOAD must split");
        assert_eq!(frames[0].len(), 14 + 20 + 20 + 65_495);
        assert_eq!(frames[1].len(), 14 + 20 + 20 + 1);
    }

    #[test]
    fn build_tcp_frame_oversized_payload_returns_empty_vec() {
        // Regression guard for the defensive branch in build_tcp_frame: an
        // over-65515-byte tcp_payload_len must return Vec::new() (and
        // warn), not panic. The warn itself is instrumented with a
        // one-shot backtrace; this test just pins the return contract so a
        // future refactor doesn't silently turn the warn into a panic or a
        // partial frame. We use 100 000 bytes — comfortably past the 65515
        // ceiling and matching the range this has been observed at in live
        // sessions.
        let payload = vec![0u8; 100_000];
        let frame = build_tcp_frame(CLIENT_IP, 10001, SERVER_IP, SERVER_PORT, 0, 0, &payload);
        assert!(
            frame.is_empty(),
            "oversized payload must return empty Vec, got {} bytes",
            frame.len()
        );
    }

    // ── Pcap writer-thread tests ─────────────────────────

    #[test]
    fn channel_static_resolves_known_channel_names() {
        // Every name in CHANNELS must resolve back to itself
        // as a &'static str so PcapQueueItem can carry it
        // without per-enqueue allocation.
        for &c in CHANNELS {
            let s = channel_static(c).expect("CHANNELS entry must resolve");
            assert_eq!(s, c);
        }
    }

    #[test]
    fn channel_static_rejects_unknown_channels() {
        // webdav and playback have packet_* call sites but no
        // pcap writer; channel_static filters them out before
        // we pay the Arc-allocation cost.
        assert!(channel_static("webdav").is_none());
        assert!(channel_static("playback").is_none());
        assert!(channel_static("nonexistent").is_none());
        assert!(channel_static("").is_none());
    }

    /// Open a pcap file and count its packets. Used by the
    /// writer-thread tests to assert end-to-end delivery without
    /// taking on a parser dependency.
    fn count_pcap_packets(path: &std::path::Path) -> usize {
        use pcap_file::pcap::PcapReader;
        let f = File::open(path).expect("pcap open");
        let mut rdr = PcapReader::new(f).expect("pcap header");
        let mut count = 0;
        while let Some(pkt) = rdr.next_packet() {
            pkt.expect("pcap next");
            count += 1;
        }
        count
    }

    #[test]
    fn pcap_writer_loop_writes_all_enqueued_frames() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Build one writer per channel like CaptureSession::new.
        let mut writers: HashMap<&'static str, PcapChannelWriter> = HashMap::new();
        for &c in CHANNELS {
            let path = dir.path().join(format!("{}.pcap", c));
            let w = PcapChannelWriter::new(path, channel_port(c)).expect("writer new");
            writers.insert(c, w);
        }

        let (tx, rx) = mpsc::sync_channel::<PcapQueueItem>(16);
        let handle = std::thread::spawn(move || pcap_writer_loop(rx, writers));

        // Enqueue 3 received + 2 sent on display, 1 received on main.
        for i in 0..3 {
            tx.send(PcapQueueItem {
                channel: "display",
                direction: PcapDirection::Received,
                payload: Arc::from(vec![i as u8; 100].as_slice()),
                elapsed: Duration::from_millis(i * 10),
            })
            .unwrap();
        }
        for i in 0..2 {
            tx.send(PcapQueueItem {
                channel: "display",
                direction: PcapDirection::Sent,
                payload: Arc::from(vec![i as u8; 50].as_slice()),
                elapsed: Duration::from_millis(40 + i * 10),
            })
            .unwrap();
        }
        tx.send(PcapQueueItem {
            channel: "main",
            direction: PcapDirection::Received,
            payload: Arc::from(vec![0u8; 30].as_slice()),
            elapsed: Duration::from_millis(60),
        })
        .unwrap();

        // Drop sender; writer thread should drain and exit.
        drop(tx);
        handle.join().expect("writer thread join");

        // Every enqueued item produces at least one pcap frame
        // (large payloads segment, small payloads stay as one).
        assert_eq!(count_pcap_packets(&dir.path().join("display.pcap")), 5);
        assert_eq!(count_pcap_packets(&dir.path().join("main.pcap")), 1);
        // Channels we didn't write to still have valid empty pcaps.
        assert_eq!(count_pcap_packets(&dir.path().join("cursor.pcap")), 0);
        assert_eq!(count_pcap_packets(&dir.path().join("inputs.pcap")), 0);
        assert_eq!(count_pcap_packets(&dir.path().join("usbredir.pcap")), 0);
    }

    /// A message over 64 KB is two segments, the first a full 65549-byte
    /// frame, and the live capture keeps both. With pcap-file's default
    /// snaplen the writer refused the first, silently.
    #[test]
    fn live_capture_keeps_a_full_size_segment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("display.pcap");
        let mut w = PcapChannelWriter::new(path.clone(), channel_port("display")).expect("writer");
        w.write_received(&vec![0u8; 130_000], Duration::from_millis(1));
        assert_eq!(w.refused_frames, 0);
        drop(w);
        assert_eq!(count_pcap_packets(&path), 2);
    }

    #[test]
    fn pcap_writer_loop_drops_unknown_channel_in_dispatch() {
        // If a PcapQueueItem reaches the thread with a channel
        // name that has no writer (shouldn't happen at the API
        // layer because channel_static filters), the thread must
        // skip it and keep processing the next item rather than
        // panic.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut writers: HashMap<&'static str, PcapChannelWriter> = HashMap::new();
        let path = dir.path().join("display.pcap");
        writers.insert(
            "display",
            PcapChannelWriter::new(path, channel_port("display")).expect("writer"),
        );

        let (tx, rx) = mpsc::sync_channel::<PcapQueueItem>(8);
        let handle = std::thread::spawn(move || pcap_writer_loop(rx, writers));

        // Mix one valid and one unknown-channel item.
        tx.send(PcapQueueItem {
            channel: "ghost",
            direction: PcapDirection::Sent,
            payload: Arc::from(vec![0u8; 10].as_slice()),
            elapsed: Duration::from_millis(0),
        })
        .unwrap();
        tx.send(PcapQueueItem {
            channel: "display",
            direction: PcapDirection::Received,
            payload: Arc::from(vec![0u8; 10].as_slice()),
            elapsed: Duration::from_millis(1),
        })
        .unwrap();

        drop(tx);
        handle.join().expect("writer thread join");

        // Only the valid item produced a frame.
        assert_eq!(count_pcap_packets(&dir.path().join("display.pcap")), 1);
    }

    #[test]
    fn capture_session_enqueue_returns_false_when_queue_full() {
        // Hold the writer threads at their start gate so the
        // queue cannot drain: exactly PCAP_QUEUE_CAPACITY items
        // are accepted and the rest are dropped. Validates the
        // bool contract CaptureSink callers rely on.
        let dir = tempfile::tempdir().expect("tempdir");
        let gate = Arc::new(RwLock::new(()));
        // `session` is declared before `held` so it drops after
        // the guard. Locals drop in reverse order; if an assertion
        // below panics, the gate must open before Drop joins the
        // writer threads waiting on it, or the test hangs instead
        // of failing.
        let session;
        let held = gate.write().expect("gate lock");
        session = CaptureSession::with_start_gate(
            dir.path().to_path_buf(),
            "test:5900",
            None,
            Some(gate.clone()),
        )
        .expect("session new");

        let mut accepted = 0usize;
        let mut dropped = 0usize;
        for i in 0..(PCAP_QUEUE_CAPACITY * 4) {
            let payload = vec![i as u8; 64];
            if session.packet_received("display", &payload) {
                accepted += 1;
            } else {
                dropped += 1;
            }
        }
        assert_eq!(accepted, PCAP_QUEUE_CAPACITY);
        assert_eq!(dropped, PCAP_QUEUE_CAPACITY * 3);

        // Release the writers; dropping the session joins them,
        // so every accepted packet is on disk afterwards.
        drop(held);
        drop(session);
        assert_eq!(
            count_pcap_packets(&dir.path().join("display.pcap")),
            PCAP_QUEUE_CAPACITY
        );
    }

    #[test]
    fn capture_session_close_is_idempotent_and_stops_accepting() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session =
            CaptureSession::new(dir.path().to_path_buf(), "test:5900", None).expect("session new");

        assert!(session.packet_received("display", &[0u8; 10]));
        session.close();
        // Second close() is a no-op (idempotent via self.closed).
        session.close();
        // After close() the queue sender is gone, so further
        // enqueues return false.
        assert!(!session.packet_received("display", &[0u8; 10]));
    }

    // ── Video writer-thread tests ────────────────────────

    /// Build an RGBA pixel buffer of the requested size with
    /// a simple gradient. Content doesn't matter for H.264
    /// (the encoder will compress whatever bytes it gets);
    /// we just need at least `w*h*4` bytes.
    fn rgba_test_frame(w: u32, h: u32) -> Vec<u8> {
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                pixels[i] = (x % 256) as u8;
                pixels[i + 1] = (y % 256) as u8;
                pixels[i + 2] = ((x + y) % 256) as u8;
                pixels[i + 3] = 255;
            }
        }
        pixels
    }

    /// Open an MP4 and return (track_count, sample_count_in_track_1).
    /// Used to verify the encoder task finalised the moov atom and
    /// wrote samples. If the file was never finalised (no moov),
    /// `Mp4Reader::read_header` returns an error.
    fn read_mp4_track1(path: &std::path::Path) -> anyhow::Result<(usize, u32)> {
        let f = File::open(path)?;
        let size = f.metadata()?.len();
        let reader = std::io::BufReader::new(f);
        let mp4 = mp4::Mp4Reader::read_header(reader, size)?;
        let tracks = mp4.tracks().len();
        let samples = mp4.tracks().get(&1).map(|t| t.sample_count()).unwrap_or(0);
        Ok((tracks, samples))
    }

    #[test]
    fn video_writer_loop_encodes_and_finalises_mp4() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, rx) = mpsc::sync_channel::<VideoQueueItem>(8);
        let video_dir = dir.path().to_path_buf();
        let handle = std::thread::spawn(move || video_writer_loop(rx, video_dir));

        let w: u32 = 64;
        let h: u32 = 64;
        let pixels = Arc::from(rgba_test_frame(w, h).as_slice());
        // Send 3 frames at 33 ms spacing.
        for i in 0..3u64 {
            tx.send(VideoQueueItem {
                surface_id: 0,
                pixels: Arc::clone(&pixels),
                width: w,
                height: h,
                timestamp_ms: i * 33,
            })
            .unwrap();
        }
        drop(tx);
        handle.join().expect("video thread join");

        // The encoder thread should have finalised the MP4. Read it
        // back and assert the moov atom is present (Mp4Reader
        // would otherwise fail) and that exactly one video track
        // exists with 3 samples.
        let mp4_path = dir.path().join("display.mp4");
        let (tracks, samples) = read_mp4_track1(&mp4_path).expect("read mp4 header");
        assert_eq!(tracks, 1, "expected one video track");
        assert_eq!(samples, 3, "expected three samples (frames)");
    }

    #[test]
    fn video_writer_loop_skips_non_primary_surfaces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (tx, rx) = mpsc::sync_channel::<VideoQueueItem>(8);
        let video_dir = dir.path().to_path_buf();
        let handle = std::thread::spawn(move || video_writer_loop(rx, video_dir));

        let w: u32 = 64;
        let h: u32 = 64;
        let pixels = Arc::from(rgba_test_frame(w, h).as_slice());
        // First item: non-primary surface — thread should skip it
        // without consuming the lazy-init slot.
        tx.send(VideoQueueItem {
            surface_id: 7,
            pixels: Arc::clone(&pixels),
            width: w,
            height: h,
            timestamp_ms: 0,
        })
        .unwrap();
        // Then a primary-surface frame that should init the writer.
        tx.send(VideoQueueItem {
            surface_id: 0,
            pixels: Arc::clone(&pixels),
            width: w,
            height: h,
            timestamp_ms: 33,
        })
        .unwrap();
        // Then another non-primary that should be dropped post-init.
        tx.send(VideoQueueItem {
            surface_id: 2,
            pixels: Arc::clone(&pixels),
            width: w,
            height: h,
            timestamp_ms: 66,
        })
        .unwrap();
        drop(tx);
        handle.join().expect("video thread join");

        // Only one surface-0 frame; expect exactly one sample.
        let mp4_path = dir.path().join("display.mp4");
        let (_, samples) = read_mp4_track1(&mp4_path).expect("read mp4 header");
        assert_eq!(samples, 1, "expected one sample from surface 0 only");
    }

    #[test]
    fn capture_session_frame_returns_false_when_video_queue_full() {
        // As for the pcap queue: hold the encoder thread at its
        // start gate so exactly VIDEO_QUEUE_CAPACITY frames fit.
        let dir = tempfile::tempdir().expect("tempdir");
        let gate = Arc::new(RwLock::new(()));
        // `session` is declared before `held` so it drops after
        // the guard. Locals drop in reverse order; if an assertion
        // below panics, the gate must open before Drop joins the
        // writer threads waiting on it, or the test hangs instead
        // of failing.
        let session;
        let held = gate.write().expect("gate lock");
        session = CaptureSession::with_start_gate(
            dir.path().to_path_buf(),
            "test:5900",
            None,
            Some(gate.clone()),
        )
        .expect("session new");

        let w: u32 = 64;
        let h: u32 = 64;
        let pixels = rgba_test_frame(w, h);

        let mut accepted = 0usize;
        let mut dropped = 0usize;
        for _ in 0..(VIDEO_QUEUE_CAPACITY * 4) {
            if session.frame(0, &pixels, w, h) {
                accepted += 1;
            } else {
                dropped += 1;
            }
        }
        assert_eq!(accepted, VIDEO_QUEUE_CAPACITY);
        assert_eq!(dropped, VIDEO_QUEUE_CAPACITY * 3);

        // Release the encoder; dropping the session joins it, so
        // the MP4 is finalised with every accepted frame.
        drop(held);
        drop(session);
        let (_, samples) =
            read_mp4_track1(&dir.path().join("display.mp4")).expect("read mp4 header");
        assert_eq!(samples as usize, VIDEO_QUEUE_CAPACITY);
    }

    #[test]
    fn capture_session_frame_returns_false_after_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let session =
            CaptureSession::new(dir.path().to_path_buf(), "test:5900", None).expect("session new");
        let w: u32 = 64;
        let h: u32 = 64;
        let pixels = rgba_test_frame(w, h);
        assert!(session.frame(0, &pixels, w, h));
        session.close();
        // Second close() is a no-op.
        session.close();
        assert!(!session.frame(0, &pixels, w, h));
    }

    #[test]
    fn capture_session_close_and_wait_finalises_while_shared() {
        // In GUI mode a detached connection thread holds a clone
        // of the session, so the last Arc can outlive main().
        // close_and_wait() must finalise the MP4 regardless.
        let dir = tempfile::tempdir().expect("tempdir");
        let session = Arc::new(
            CaptureSession::new(dir.path().to_path_buf(), "test:5900", None).expect("session new"),
        );
        let still_shared = session.clone();
        let (w, h) = (64u32, 64u32);
        assert!(session.frame(0, &rgba_test_frame(w, h), w, h));
        session.close_and_wait();
        // Idempotent: the writers are already joined.
        session.close_and_wait();
        assert!(!still_shared.frame(0, &rgba_test_frame(w, h), w, h));

        let (_, samples) =
            read_mp4_track1(&dir.path().join("display.mp4")).expect("read mp4 header");
        assert_eq!(samples, 1);
        drop(still_shared);
    }

    #[test]
    fn capture_session_close_and_wait_gives_up_on_stuck_writers() {
        // A wedged writer must not hang process exit: the wait
        // gives up after its timeout and leaves the threads
        // detached. Writers held at the start gate stand in for
        // a stuck encoder.
        let dir = tempfile::tempdir().expect("tempdir");
        let gate = Arc::new(RwLock::new(()));
        // Declared before `held`: see
        // capture_session_enqueue_returns_false_when_queue_full.
        let session;
        let held = gate.write().expect("gate lock");
        session = CaptureSession::with_start_gate(
            dir.path().to_path_buf(),
            "test:5900",
            None,
            Some(gate.clone()),
        )
        .expect("session new");

        let timeout = Duration::from_millis(100);
        let started = Instant::now();
        session.close_and_wait_for(timeout);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= timeout,
            "returned before the timeout: {:?}",
            elapsed
        );
        // Given up for good: Drop must not wait again.
        assert!(session.writer_threads.lock().expect("lock").is_none());

        drop(held);
        drop(session);
    }

    #[test]
    fn capture_session_concurrent_close_and_wait_both_wait() {
        // Two concurrent callers must both block until the
        // writers have exited, not just the one that took the
        // join handles.
        let dir = tempfile::tempdir().expect("tempdir");
        let gate = Arc::new(RwLock::new(()));
        // Declared before `held`: see
        // capture_session_enqueue_returns_false_when_queue_full.
        let session;
        let held = gate.write().expect("gate lock");
        session = Arc::new(
            CaptureSession::with_start_gate(
                dir.path().to_path_buf(),
                "test:5900",
                None,
                Some(gate.clone()),
            )
            .expect("session new"),
        );
        assert!(session.packet_received("display", &[1u8; 32]));

        let finished = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let session = session.clone();
                let finished = finished.clone();
                std::thread::spawn(move || {
                    session.close_and_wait();
                    finished.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })
            })
            .collect();

        // Both callers are waiting by now (one on the writers,
        // one on the lock). A slow start can only hide a
        // regression, never fail a correct implementation.
        std::thread::sleep(Duration::from_millis(200));
        let early = finished.load(std::sync::atomic::Ordering::SeqCst);
        drop(held);
        for caller in callers {
            caller.join().expect("caller thread");
        }
        assert_eq!(
            early, 0,
            "a caller returned while the writers were still held"
        );
        assert_eq!(count_pcap_packets(&dir.path().join("display.pcap")), 1);
    }

    #[test]
    fn writer_thread_exit_is_observed_when_it_panics() {
        // close_and_wait relies on a panicking writer still
        // dropping its `exited` sender during unwinding;
        // otherwise a panic would cost the full timeout.
        let (exited_tx, exited_rx) = mpsc::channel();
        let handle = spawn_writer_thread("test-panicking-writer", None, exited_tx, || {
            panic!("deliberate test panic");
        })
        .expect("spawn");
        assert_eq!(
            exited_rx.recv_timeout(Duration::from_secs(30)),
            Err(RecvTimeoutError::Disconnected)
        );
        assert!(handle.join().is_err());
    }

    // ── No tokio runtime required (shakenfist/ryll#399) ──

    /// Record one packet on each of two channels and one
    /// surface-0 frame, drop the session, and check everything
    /// reached disk. Dropping joins the writer threads, so the
    /// MP4 must already carry its moov atom.
    fn record_and_verify(session: CaptureSession, dir: &std::path::Path) {
        assert!(session.packet_received("display", &[1u8; 32]));
        assert!(session.packet_sent("main", &[2u8; 16]));
        let (w, h) = (64u32, 64u32);
        assert!(session.frame(0, &rgba_test_frame(w, h), w, h));
        drop(session);

        assert_eq!(count_pcap_packets(&dir.join("display.pcap")), 1);
        assert_eq!(count_pcap_packets(&dir.join("main.pcap")), 1);
        let (_, samples) = read_mp4_track1(&dir.join("display.mp4")).expect("read mp4 header");
        assert_eq!(samples, 1);
    }

    #[test]
    fn capture_session_works_without_a_tokio_runtime() {
        // main() builds the CaptureSession before any tokio
        // runtime exists. While the writers were tokio tasks,
        // CaptureSession::new panicked here with "there is no
        // reactor running", in every mode.
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "this test must run outside a tokio runtime"
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let session =
            CaptureSession::new(dir.path().to_path_buf(), "test:5900", None).expect("session new");
        record_and_verify(session, dir.path());
    }

    #[test]
    fn capture_session_outlives_the_runtime_it_was_built_in() {
        // GUI mode builds a tokio runtime per connection and
        // drops it on reconnect, while one capture session spans
        // every connection. The writers must not belong to
        // whichever runtime was current at construction.
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let session = runtime
            .block_on(async { CaptureSession::new(dir.path().to_path_buf(), "test:5900", None) })
            .expect("session new");
        drop(runtime);
        record_and_verify(session, dir.path());
    }
}
