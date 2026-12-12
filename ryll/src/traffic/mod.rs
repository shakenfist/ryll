//! Per-channel traffic ring buffers and the bug-report pcap
//! budget.
//!
//! `TrafficBuffers` holds one `TrafficRingBuffer` per SPICE
//! channel, shares a session-start `Instant` across them, and
//! bridges into the renderer's `TrafficSink` trait so channel
//! handlers can record traffic without taking a concrete
//! dependency on this module.
//!
//! Almost everything that reads these types lives in `app/`,
//! which is gated behind the `gui` feature: the traffic panel
//! reads the ring entries and the bug-report writer reads the
//! pcap budget.  A `--no-default-features` build therefore
//! records traffic that nothing reads, and the unused accessors
//! produce dead-code warnings.  Suppress those at the module
//! level only on slim builds so the code stays compiled (and
//! therefore type-checked) without poisoning `-D warnings`.  The
//! attribute descends into `ring` and `budget`, so neither needs
//! its own.

#![cfg_attr(not(feature = "gui"), allow(dead_code))]

mod budget;
mod ring;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::debug;

#[cfg(feature = "capture")]
use crate::capture;
use shakenfist_spice_renderer::traffic::TrafficSink;

#[cfg(feature = "capture")]
use budget::write_newest_pcap;
// `oversized_for_attachment` and `GITHUB_ATTACHMENT_LIMIT_BYTES`
// are read only by the GUI's save-bug-report affordance, so on a
// slim build this is an unused re-export rather than dead code,
// which the module-level `allow(dead_code)` above does not cover.
#[cfg_attr(not(feature = "gui"), allow(unused_imports))]
pub use budget::{oversized_for_attachment, TrafficCaptureSummary, GITHUB_ATTACHMENT_LIMIT_BYTES};
pub(crate) use budget::{report_pcap_budget, REPORT_OVERHEAD_BYTES};
pub use ring::{TrafficDirection, TrafficViewEntry};
use ring::{TrafficEntry, TrafficRingBuffer};

// Per-channel ring-buffer caps. Total = 50 MB, weighted by
// observed session-001 traffic rates. Weights are documented
// per-line so a retune is a one-line edit. The
// `const _: () = assert!(...)` immediately below pins the sum.
//
// Why these weights:
//   display:16 dominates because display is the channel the
//     rebalance exists to help. 32 MB covers ~5 s at 6 MB/s
//     peak and ~16 s at 2 MB/s typical from session-001.
//   usbredir:2 — active USB transfers hit ~50 MB/s, which no
//     realistic cap captures. 4 MB suffices for the idle /
//     control case and the protocol-state-change tail at the
//     start of a transfer.
//   playback / cursor / main : 2 each — all an order of
//     magnitude below display but with non-trivial sustained
//     rates. 4 MB is many minutes of retention.
//   inputs:1 is the lowest sustained-rate channel by a wide
//     margin; 2 MB holds hours of keystrokes / mouse events.
const DISPLAY_BUFFER_BYTES: usize = 32 * 1024 * 1024; // weight 16
const USBREDIR_BUFFER_BYTES: usize = 4 * 1024 * 1024; // weight  2
const PLAYBACK_BUFFER_BYTES: usize = 4 * 1024 * 1024; // weight  2
const CURSOR_BUFFER_BYTES: usize = 4 * 1024 * 1024; // weight  2
const MAIN_BUFFER_BYTES: usize = 4 * 1024 * 1024; // weight  2
const INPUTS_BUFFER_BYTES: usize = 2 * 1024 * 1024; // weight  1

/// Budget shared across all per-channel ring buffers. Pinned
/// at 50 MB rather than scaled to system memory: the static
/// per-channel weights above capture most of the diagnostic
/// value without the dynamic shrink/grow complexity. Revisit
/// if real-world reports show display-channel retention is
/// still too short to be useful; the reasoning is in
/// `docs/diagnostics.md`, "Traffic Ring Buffer".
const TOTAL_TRAFFIC_BUFFER_BYTES: usize = 50 * 1024 * 1024;

// Compile-time arithmetic guard: the per-channel caps must
// sum to TOTAL_TRAFFIC_BUFFER_BYTES. A typo in any of the
// constants above fails the build rather than silently
// changing the budget. Belt-and-suspenders with the runtime
// test traffic_buffer_total_budget_is_50mb below.
//
// clippy::assertions_on_constants warns on `assert!(<const>)`
// as dead code; here the const-time assert *is* the point.
#[allow(clippy::assertions_on_constants)]
const _: () = assert!(
    DISPLAY_BUFFER_BYTES
        + USBREDIR_BUFFER_BYTES
        + PLAYBACK_BUFFER_BYTES
        + CURSOR_BUFFER_BYTES
        + MAIN_BUFFER_BYTES
        + INPUTS_BUFFER_BYTES
        == TOTAL_TRAFFIC_BUFFER_BYTES,
    "per-channel caps must sum to TOTAL_TRAFFIC_BUFFER_BYTES",
);

/// Known channel names; the traffic viewer derives its filters from this.
pub(crate) const CHANNELS: [&str; 6] = [
    "main", "display", "inputs", "cursor", "usbredir", "playback",
];

/// Holds one ring buffer per channel in `CHANNELS`, plus a shared
/// session start timestamp.
pub struct TrafficBuffers {
    main: Mutex<TrafficRingBuffer>,
    display: Mutex<TrafficRingBuffer>,
    inputs: Mutex<TrafficRingBuffer>,
    cursor: Mutex<TrafficRingBuffer>,
    usbredir: Mutex<TrafficRingBuffer>,
    playback: Mutex<TrafficRingBuffer>,
    /// Session start time for relative timestamps.
    start: Instant,
}

impl TrafficBuffers {
    /// Create a new set of traffic buffers.
    pub fn new() -> Self {
        TrafficBuffers {
            main: Mutex::new(TrafficRingBuffer::new(MAIN_BUFFER_BYTES)),
            display: Mutex::new(TrafficRingBuffer::new(DISPLAY_BUFFER_BYTES)),
            inputs: Mutex::new(TrafficRingBuffer::new(INPUTS_BUFFER_BYTES)),
            cursor: Mutex::new(TrafficRingBuffer::new(CURSOR_BUFFER_BYTES)),
            usbredir: Mutex::new(TrafficRingBuffer::new(USBREDIR_BUFFER_BYTES)),
            playback: Mutex::new(TrafficRingBuffer::new(PLAYBACK_BUFFER_BYTES)),
            start: Instant::now(),
        }
    }

    /// Get the duration since session start.
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// Session-start `Instant`. Equal to the `Instant::now()`
    /// captured at `TrafficBuffers::new`. Surfaced so callers
    /// that need to convert renderer-side `*_at_secs: f64`
    /// timestamps back into wall-clock `Instant`s (e.g. the
    /// streaming-state classifier in `streaming_state.rs`) can
    /// do so without duplicating the elapsed-vs-now arithmetic.
    pub fn session_start(&self) -> Instant {
        self.start
    }

    /// Cheap deep-copy of the live ring state.
    ///
    /// Per-channel locks are held briefly to clone each ring;
    /// the underlying `TrafficEntry` clones are O(N atomic
    /// refcount bumps) because `pcap_frame` is an `Arc<[u8]>`
    /// and `additional_segments` a `Vec<Arc<[u8]>>`.
    ///
    /// The returned `TrafficBuffers` is a standalone value
    /// suitable for handing to `BugReport::assemble` /
    /// `write_notification` — its rings are immutable from
    /// the perspective of the notification-snapshot store
    /// (nothing pushes to them after capture), but the type
    /// shape is identical so the bug-report writer needs no
    /// changes to accept it.
    pub fn snapshot(&self) -> TrafficBuffers {
        TrafficBuffers {
            main: Mutex::new(self.main.lock().expect("lock poisoned").clone()),
            display: Mutex::new(self.display.lock().expect("lock poisoned").clone()),
            inputs: Mutex::new(self.inputs.lock().expect("lock poisoned").clone()),
            cursor: Mutex::new(self.cursor.lock().expect("lock poisoned").clone()),
            usbredir: Mutex::new(self.usbredir.lock().expect("lock poisoned").clone()),
            playback: Mutex::new(self.playback.lock().expect("lock poisoned").clone()),
            start: self.start,
        }
    }

    /// Get the ring buffer for a channel by name.
    ///
    /// **Webdav is deliberately absent**: the webdav channel
    /// (`shakenfist-spice-renderer/src/channels/webdav.rs`)
    /// does not call `traffic.record_*` today, so plumbing a
    /// `Mutex<TrafficRingBuffer>` for it would yield an
    /// always-empty ring. Covering it would require
    /// channel-side recording plumbing plus a slice of the
    /// byte budget taken from display, and has not been
    /// done. `ChannelSnapshots` does carry a
    /// `webdav` field for protocol-level state — that
    /// asymmetry is intentional, not an oversight.
    fn buffer_for(&self, channel: &str) -> Option<&Mutex<TrafficRingBuffer>> {
        match channel {
            "main" => Some(&self.main),
            "display" => Some(&self.display),
            "inputs" => Some(&self.inputs),
            "cursor" => Some(&self.cursor),
            "usbredir" => Some(&self.usbredir),
            "playback" => Some(&self.playback),
            _ => None,
        }
    }

    /// Record a message received from the server.
    pub fn record_received(
        &self,
        channel: &'static str,
        msg_type: u16,
        msg_name: &'static str,
        raw_message: &[u8],
    ) {
        let buf = match self.buffer_for(channel) {
            Some(b) => b,
            None => return,
        };

        let elapsed = self.elapsed();
        let wire_size = raw_message.len() as u32;
        let payload_size = wire_size.saturating_sub(6);

        let mut guard = match buf.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let mut frames = self.build_segmented_frames(channel, false, raw_message, &mut guard);
        // segment_payload guarantees ≥1 frame; the unwrap is
        // an invariant assertion, not a fallible operation.
        let pcap_frame = frames.remove(0);
        let additional_segments = frames;
        let entry = TrafficEntry {
            timestamp: elapsed,
            channel,
            direction: TrafficDirection::Received,
            message_type: msg_type,
            message_name: msg_name,
            wire_size,
            payload_size,
            pcap_frame,
            additional_segments,
        };
        guard.push(entry);
    }

    /// Record a message sent by the client.
    pub fn record_sent(
        &self,
        channel: &'static str,
        msg_type: u16,
        msg_name: &'static str,
        raw_message: &[u8],
    ) {
        let buf = match self.buffer_for(channel) {
            Some(b) => b,
            None => return,
        };

        let elapsed = self.elapsed();
        let wire_size = raw_message.len() as u32;
        let payload_size = wire_size.saturating_sub(6);

        let mut guard = buf.lock().expect("lock poisoned");
        let mut frames = self.build_segmented_frames(channel, true, raw_message, &mut guard);
        // segment_payload guarantees ≥1 frame.
        let pcap_frame = frames.remove(0);
        let additional_segments = frames;
        let entry = TrafficEntry {
            timestamp: elapsed,
            channel,
            direction: TrafficDirection::Sent,
            message_type: msg_type,
            message_name: msg_name,
            wire_size,
            payload_size,
            pcap_frame,
            additional_segments,
        };
        guard.push(entry);
    }

    /// Build one or more pcap frames for the given message, updating
    /// TCP sequence numbers on the ring buffer. Messages above the
    /// IPv4 frame limit are split via the shared
    /// `capture::segment_payload` helper. Always returns at least
    /// one frame.
    #[cfg(feature = "capture")]
    fn build_segmented_frames(
        &self,
        channel: &str,
        is_sent: bool,
        data: &[u8],
        ring: &mut TrafficRingBuffer,
    ) -> Vec<Arc<[u8]>> {
        let port = capture::channel_port(channel);
        let (src_ip, src_port, dst_ip, dst_port, seq, ack) = if is_sent {
            let s = ring.client_seq;
            let a = ring.server_seq;
            ring.client_seq = ring.client_seq.wrapping_add(data.len() as u32);
            ([10, 0, 0, 1], port, [10, 0, 0, 2], 5900u16, s, a)
        } else {
            let s = ring.server_seq;
            let a = ring.client_seq;
            ring.server_seq = ring.server_seq.wrapping_add(data.len() as u32);
            ([10, 0, 0, 2], 5900u16, [10, 0, 0, 1], port, s, a)
        };
        capture::segment_payload(src_ip, src_port, dst_ip, dst_port, seq, ack, data)
            .into_iter()
            .map(Arc::<[u8]>::from)
            .collect()
    }

    /// Stub when capture feature is disabled — produce a single
    /// empty frame since pcap construction is unavailable. Callers
    /// will treat this as "one entry, zero useful pcap data".
    #[cfg(not(feature = "capture"))]
    fn build_segmented_frames(
        &self,
        _channel: &str,
        _is_sent: bool,
        _data: &[u8],
        _ring: &mut TrafficRingBuffer,
    ) -> Vec<Arc<[u8]>> {
        vec![Arc::from(Vec::<u8>::new())]
    }

    /// Log a summary of ring buffer state (for verbose mode).
    #[allow(dead_code)]
    pub fn log_summary(&self) {
        for name in &CHANNELS {
            if let Some(buf) = self.buffer_for(name) {
                let guard = buf.lock().expect("lock poisoned");
                debug!(
                    "bugreport: {} ring buffer: {} entries, {} bytes",
                    name,
                    guard.len(),
                    guard.total_bytes()
                );
            }
        }
    }

    /// Every packet in the named channels' ring buffers, as
    /// (timestamp, segment) pairs in time order.
    ///
    /// Each ring's mutex is held only for its own copy loop, and is
    /// released before the sort and before the caller serialises
    /// anything. Holding it longer would block that channel's
    /// `record_sent` / `record_received` for the whole of a
    /// multi-megabyte write. The copies are `Arc` clones, not byte
    /// copies, and they are collected flat rather than one `Vec`
    /// per entry, which saves an allocation per entry in a list
    /// that runs to the hundreds of thousands.
    #[cfg(feature = "capture")]
    fn collect_segments(&self, channels: &[&str]) -> Vec<(Duration, Arc<[u8]>)> {
        let mut segments: Vec<(Duration, Arc<[u8]>)> = Vec::new();
        for name in channels {
            if let Some(buf) = self.buffer_for(name) {
                let guard = buf.lock().expect("lock poisoned");
                segments.reserve(guard.entries().len());
                for entry in guard.entries().iter() {
                    segments.push((entry.timestamp, entry.pcap_frame.clone()));
                    for seg in &entry.additional_segments {
                        segments.push((entry.timestamp, seg.clone()));
                    }
                }
            }
        }
        // Chronological across channels. `sort_by_key` is stable, so
        // the segments of a single entry keep their relative order
        // within one timestamp.
        segments.sort_by_key(|(ts, _)| *ts);
        segments
    }

    /// The newest of one channel's traffic that fits in
    /// `budget_bytes`, as pcap bytes, with a summary of what was
    /// kept. Returns `None` if the capture feature is disabled or
    /// the channel name is unknown.
    pub fn drain_channel_pcap_within(
        &self,
        channel: &str,
        budget_bytes: usize,
    ) -> Option<(Vec<u8>, TrafficCaptureSummary)> {
        #[cfg(feature = "capture")]
        {
            self.buffer_for(channel)?;
            write_newest_pcap(&self.collect_segments(&[channel]), budget_bytes)
        }
        #[cfg(not(feature = "capture"))]
        {
            let _ = (channel, budget_bytes);
            None
        }
    }

    /// As `drain_channel_pcap_within`, for all six channels merged
    /// into one chronological pcap. Used by
    /// `BugReportType::AutoSnapshot`, so its `traffic.pcap` carries
    /// the whole session picture rather than one channel's.
    pub fn drain_all_pcap_within(
        &self,
        budget_bytes: usize,
    ) -> Option<(Vec<u8>, TrafficCaptureSummary)> {
        #[cfg(feature = "capture")]
        {
            write_newest_pcap(&self.collect_segments(&CHANNELS), budget_bytes)
        }
        #[cfg(not(feature = "capture"))]
        {
            let _ = budget_bytes;
            None
        }
    }

    /// Collect recent entries from all channels for the traffic
    /// viewer.  Returns at most `max` entries sorted by timestamp
    /// (oldest first).  Does not copy pcap frame data.
    pub fn recent_view_entries(&self, max: usize) -> Vec<TrafficViewEntry> {
        let mut all = Vec::new();
        for name in &CHANNELS {
            if let Some(buf) = self.buffer_for(name) {
                let guard = buf.lock().expect("lock poisoned");
                for entry in guard.entries().iter().rev().take(max) {
                    all.push(TrafficViewEntry {
                        timestamp: entry.timestamp,
                        channel: entry.channel,
                        direction: entry.direction,
                        message_type: entry.message_type,
                        message_name: entry.message_name,
                        wire_size: entry.wire_size,
                        payload_size: entry.payload_size,
                    });
                }
            }
        }
        all.sort_by_key(|e| e.timestamp);
        if all.len() > max {
            all.drain(..all.len() - max);
        }
        all
    }
}

/// Bridge `TrafficBuffers` into the renderer's `TrafficSink`
/// trait so that channel handlers can receive it as
/// `Arc<dyn TrafficSink>` without taking a concrete dependency
/// on this module.
impl TrafficSink for TrafficBuffers {
    fn record_sent(
        &self,
        channel: &'static str,
        msg_type: u16,
        msg_name: &'static str,
        raw: &[u8],
    ) {
        TrafficBuffers::record_sent(self, channel, msg_type, msg_name, raw);
    }

    fn record_received(
        &self,
        channel: &'static str,
        msg_type: u16,
        msg_name: &'static str,
        raw: &[u8],
    ) {
        TrafficBuffers::record_received(self, channel, msg_type, msg_name, raw);
    }

    fn elapsed(&self) -> Duration {
        TrafficBuffers::elapsed(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_traffic_buffers_record() {
        let buffers = TrafficBuffers::new();

        // Record some messages
        buffers.record_sent("main", 101, "key_down", &[0u8; 10]);
        buffers.record_received("display", 302, "draw_copy", &[0u8; 100]);
        buffers.record_sent("inputs", 101, "key_down", &[0u8; 10]);

        // Check entries are in the right buffers
        let main = buffers.main.lock().unwrap();
        assert_eq!(main.len(), 1);
        assert_eq!(main.entries().front().unwrap().message_name, "key_down");

        let display = buffers.display.lock().unwrap();
        assert_eq!(display.len(), 1);

        let inputs = buffers.inputs.lock().unwrap();
        assert_eq!(inputs.len(), 1);

        let cursor = buffers.cursor.lock().unwrap();
        assert_eq!(cursor.len(), 0);
    }

    #[test]
    fn test_traffic_buffers_unknown_channel_ignored() {
        let buffers = TrafficBuffers::new();
        buffers.record_sent("nonexistent", 1, "test", &[0u8; 10]);
        // Should not panic
    }

    #[test]
    fn test_recent_view_entries() {
        let buffers = TrafficBuffers::new();

        // Push entries to multiple channels
        buffers.record_sent("main", 101, "attach_channels", &[0u8; 10]);
        buffers.record_received("display", 302, "draw_copy", &[0u8; 100]);
        buffers.record_sent("inputs", 101, "key_down", &[0u8; 10]);
        buffers.record_received("cursor", 401, "cursor_set", &[0u8; 50]);

        let entries = buffers.recent_view_entries(100);
        assert_eq!(entries.len(), 4);
        // Entries should be sorted by timestamp
        for w in entries.windows(2) {
            assert!(w[0].timestamp <= w[1].timestamp);
        }

        // Verify max limit
        let limited = buffers.recent_view_entries(2);
        assert_eq!(limited.len(), 2);
    }

    #[test]
    fn test_drain_unknown_channel() {
        let buffers = TrafficBuffers::new();
        assert!(buffers
            .drain_channel_pcap_within("nonexistent", usize::MAX)
            .is_none());
    }

    // ── Per-channel ring-buffer caps ───────────────────────

    #[test]
    fn traffic_buffer_per_channel_caps_match_plan() {
        // Pin each channel's ring buffer to its documented cap. Catches a
        // silent regression to the old even-split (~8.33 MB everywhere) or
        // a typo in any of the named constants.
        let bufs = TrafficBuffers::new();
        assert_eq!(
            bufs.main.lock().unwrap().max_bytes(),
            MAIN_BUFFER_BYTES,
            "main ring cap mismatch"
        );
        assert_eq!(
            bufs.display.lock().unwrap().max_bytes(),
            DISPLAY_BUFFER_BYTES,
            "display ring cap mismatch"
        );
        assert_eq!(
            bufs.inputs.lock().unwrap().max_bytes(),
            INPUTS_BUFFER_BYTES,
            "inputs ring cap mismatch"
        );
        assert_eq!(
            bufs.cursor.lock().unwrap().max_bytes(),
            CURSOR_BUFFER_BYTES,
            "cursor ring cap mismatch"
        );
        assert_eq!(
            bufs.usbredir.lock().unwrap().max_bytes(),
            USBREDIR_BUFFER_BYTES,
            "usbredir ring cap mismatch"
        );
        assert_eq!(
            bufs.playback.lock().unwrap().max_bytes(),
            PLAYBACK_BUFFER_BYTES,
            "playback ring cap mismatch"
        );
    }

    #[test]
    fn traffic_buffer_total_budget_is_50mb() {
        // Belt-and-suspenders with the compile-time
        // const _: () = assert!(...) check next to the
        // constants. Visible in CI test output if it ever
        // trips.
        let total = DISPLAY_BUFFER_BYTES
            + USBREDIR_BUFFER_BYTES
            + PLAYBACK_BUFFER_BYTES
            + CURSOR_BUFFER_BYTES
            + MAIN_BUFFER_BYTES
            + INPUTS_BUFFER_BYTES;
        assert_eq!(total, TOTAL_TRAFFIC_BUFFER_BYTES);
        assert_eq!(TOTAL_TRAFFIC_BUFFER_BYTES, 50 * 1024 * 1024);
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn traffic_buffer_display_holds_more_than_other_channels() {
        // Shape invariant — display is the channel the
        // rebalance exists to help. Catches a weight typo
        // (e.g. swapping display and inputs by mistake)
        // without overfitting to specific numbers, which the
        // per-channel-caps test already does. Clippy notes
        // these are compile-time-true, which is the point —
        // the test surfaces the failure in CI output too.
        assert!(DISPLAY_BUFFER_BYTES > MAIN_BUFFER_BYTES);
        assert!(DISPLAY_BUFFER_BYTES > INPUTS_BUFFER_BYTES);
        assert!(DISPLAY_BUFFER_BYTES > CURSOR_BUFFER_BYTES);
        assert!(DISPLAY_BUFFER_BYTES > PLAYBACK_BUFFER_BYTES);
        assert!(DISPLAY_BUFFER_BYTES > USBREDIR_BUFFER_BYTES);
    }
}
