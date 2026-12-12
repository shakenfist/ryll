//! The per-channel ring buffer of recent protocol traffic.
//!
//! Always active regardless of `--capture`.  Retains the most
//! recent protocol traffic for bug-report export and the live
//! traffic viewer.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

/// Direction of a protocol message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrafficDirection {
    Sent,
    Received,
}

/// A single protocol message recorded in the ring buffer.
#[derive(Debug, Clone)]
pub struct TrafficEntry {
    /// Time elapsed since session start.
    pub timestamp: Duration,
    /// Which channel this message belongs to.
    pub channel: &'static str,
    /// Sent by the client or received from the server.
    pub direction: TrafficDirection,
    /// SPICE message type ID (from the 6-byte mini-header).
    pub message_type: u16,
    /// Human-readable message name (e.g. "draw_copy").
    pub message_name: &'static str,
    /// Total wire size including the 6-byte header.
    pub wire_size: u32,
    /// Payload size (wire_size minus 6-byte header).
    pub payload_size: u32,
    /// First pcap frame bytes (Ethernet + IP + TCP + SPICE
    /// payload). For SPICE messages that fit in a single
    /// IPv4 frame (< 65495 payload bytes), this is the
    /// whole message; for larger messages it's the first
    /// segment and the rest live in `additional_segments`.
    /// Used by `drain_to_pcap()` for bug-report export.
    ///
    /// `Arc<[u8]>` so the snapshot-on-notification path
    /// ("file this notification as a bug report") can clone
    /// the ring buffer's entries in O(N atomic refcount
    /// bumps) rather than O(total bytes). See
    /// `traffic_entry_clone_shares_pcap_frame_via_arc` in
    /// this file's tests for the cheap-clone invariant.
    pub pcap_frame: Arc<[u8]>,
    /// Additional TCP segments produced when a SPICE message exceeds
    /// the IPv4 frame limit. Empty in the common case where the
    /// message fits in a single segment; a few entries for larger
    /// display-channel messages. Each segment is an independent
    /// `Arc<[u8]>` so clones (the notification-snapshot path) remain
    /// O(N atomic refcount bumps). An empty `Vec` does not allocate,
    /// so the common case has zero per-entry overhead.
    pub additional_segments: Vec<Arc<[u8]>>,
}

/// Lightweight traffic entry for the viewer (no pcap frame).
#[derive(Clone)]
#[allow(dead_code)] // some fields reserved for future use (hex dump, expanded row)
pub struct TrafficViewEntry {
    /// Time elapsed since session start.
    pub timestamp: Duration,
    /// Which channel this message belongs to.
    pub channel: &'static str,
    /// Sent by the client or received from the server.
    pub direction: TrafficDirection,
    /// SPICE message type ID.
    pub message_type: u16,
    /// Human-readable message name.
    pub message_name: &'static str,
    /// Total wire size including the 6-byte header.
    pub wire_size: u32,
    /// Payload size (wire_size minus 6-byte header).
    pub payload_size: u32,
}

/// Total byte cost of a `TrafficEntry` in the ring buffer:
/// the first segment plus any additional segments. Used by
/// the byte-cap accounting in `TrafficRingBuffer::push`.
fn entry_bytes(entry: &TrafficEntry) -> usize {
    entry.pcap_frame.len()
        + entry
            .additional_segments
            .iter()
            .map(|s| s.len())
            .sum::<usize>()
}

/// Per-channel ring buffer of recent protocol traffic.
///
/// `Clone` is derived and is cheap: each `TrafficEntry`
/// clones in O(N atomic refcount bumps) for its `pcap_frame`
/// and `additional_segments` `Arc<[u8]>` payloads. Used by
/// the notification-snapshot store.
#[derive(Clone)]
pub struct TrafficRingBuffer {
    /// Ring of entries, newest at the back.
    entries: VecDeque<TrafficEntry>,
    /// Current total byte count of all pcap_frame data.
    total_bytes: usize,
    /// Maximum byte count before eviction.
    max_bytes: usize,
    /// TCP sequence number for client→server direction.
    pub(super) client_seq: u32,
    /// TCP sequence number for server→client direction.
    pub(super) server_seq: u32,
}

impl TrafficRingBuffer {
    /// Create a new ring buffer with the given byte cap.
    pub fn new(max_bytes: usize) -> Self {
        TrafficRingBuffer {
            entries: VecDeque::new(),
            total_bytes: 0,
            max_bytes,
            client_seq: 1000,
            server_seq: 2000,
        }
    }

    /// Push a new entry, evicting oldest entries if the byte cap
    /// would be exceeded. Accounts for the full segmented payload: an
    /// entry's byte cost is its `pcap_frame` plus any
    /// `additional_segments`.
    pub fn push(&mut self, entry: TrafficEntry) {
        self.total_bytes += entry_bytes(&entry);
        self.entries.push_back(entry);
        while self.total_bytes > self.max_bytes {
            if let Some(old) = self.entries.pop_front() {
                self.total_bytes -= entry_bytes(&old);
            } else {
                break;
            }
        }
    }

    /// Return a reference to all buffered entries (oldest first).
    pub fn entries(&self) -> &VecDeque<TrafficEntry> {
        &self.entries
    }

    /// Write all buffered pcap frames to a pcap file at the
    /// given path.  Returns the number of frames written.
    #[cfg(feature = "capture")]
    #[allow(dead_code)]
    pub fn drain_to_pcap(&self, path: &std::path::Path) -> anyhow::Result<usize> {
        use std::fs::File;
        let file = File::create(path)?;
        self.write_pcap_to(file)
    }

    /// Write all buffered pcap frames to a writer.
    #[cfg(feature = "capture")]
    pub fn write_pcap_to<W: std::io::Write>(&self, writer: W) -> anyhow::Result<usize> {
        use pcap_file::pcap::{PcapPacket, PcapWriter};

        let mut pcap = PcapWriter::with_header(writer, crate::capture::pcap_header())?;

        let mut count = 0;
        for entry in &self.entries {
            // First segment (always present).
            let packet = PcapPacket::new(
                entry.timestamp,
                entry.pcap_frame.len() as u32,
                // Explicit slice borrow: &entry.pcap_frame is &Arc<[u8]> and
                // PcapPacket wants something that converts to Cow<[u8]>.
                &entry.pcap_frame[..],
            )?;
            pcap.write_packet(&packet)?;
            // Additional segments for SPICE messages that exceeded the IPv4
            // frame limit. Written at the same timestamp — matches what the
            // live capture writer produces for the same payload.
            for seg in &entry.additional_segments {
                let seg_packet = PcapPacket::new(entry.timestamp, seg.len() as u32, &seg[..])?;
                pcap.write_packet(&seg_packet)?;
            }
            // `count` reflects the number of SPICE messages, not segments.
            count += 1;
        }

        Ok(count)
    }

    /// Current number of entries.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Current byte usage.
    #[allow(dead_code)]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Configured byte cap. The buffer evicts entries from the
    /// front whenever a push would push `total_bytes` past
    /// this value. Exposed so unit tests can assert the
    /// rebalanced per-channel caps land in the right buckets.
    #[allow(dead_code)]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "capture")]
    use crate::traffic::TrafficBuffers;

    #[test]
    fn test_ring_buffer_push_and_evict() {
        let mut rb = TrafficRingBuffer::new(100);

        // Push entries totalling 60 bytes of pcap frames
        for i in 0..3 {
            rb.push(TrafficEntry {
                timestamp: Duration::from_millis(i * 100),
                channel: "test",
                direction: TrafficDirection::Received,
                message_type: i as u16,
                message_name: "test",
                wire_size: 20,
                payload_size: 14,
                pcap_frame: Arc::from(vec![0u8; 20]),
                additional_segments: Vec::new(),
            });
        }
        assert_eq!(rb.len(), 3);
        assert_eq!(rb.total_bytes(), 60);

        // Push more to exceed the 100-byte cap
        for i in 3..8 {
            rb.push(TrafficEntry {
                timestamp: Duration::from_millis(i * 100),
                channel: "test",
                direction: TrafficDirection::Sent,
                message_type: i as u16,
                message_name: "test",
                wire_size: 20,
                payload_size: 14,
                pcap_frame: Arc::from(vec![0u8; 20]),
                additional_segments: Vec::new(),
            });
        }

        // Should have evicted oldest entries to stay under 100 bytes
        assert!(rb.total_bytes() <= 100);
        assert!(rb.len() <= 5);

        // Oldest remaining entry should have a later timestamp
        let first = rb.entries().front().unwrap();
        assert!(first.timestamp >= Duration::from_millis(300));
    }

    // ── Cheap-clone invariant ──────────────────────────────

    #[test]
    fn traffic_entry_clone_shares_pcap_frame_via_arc() {
        // The cheap-clone property is what keeps ring snapshots affordable
        // — without this test a future change that turns pcap_frame back
        // into Vec<u8> would compile and silently regress the snapshot
        // path's cost model from O(N atomic increments) to O(total bytes).
        let entry = TrafficEntry {
            timestamp: Duration::from_millis(0),
            channel: "main",
            direction: TrafficDirection::Received,
            message_type: 1,
            message_name: "test",
            wire_size: 20,
            payload_size: 14,
            pcap_frame: Arc::from(vec![0u8; 20]),
            additional_segments: vec![Arc::from(vec![0u8; 10]), Arc::from(vec![0u8; 5])],
        };
        let cloned = entry.clone();
        assert!(
            Arc::ptr_eq(&entry.pcap_frame, &cloned.pcap_frame),
            "Clone must share the payload allocation; if this \
             fires, pcap_frame's type was changed back to \
             Vec<u8> (or another deep-copy type) and the \
             snapshot cost model is broken."
        );
        // The same invariant for additional_segments. Cloning a
        // Vec<Arc<[u8]>> deep-copies the Vec spine but each Arc<[u8]>
        // stays shared — that's the property the segmented ring needs for
        // cheap snapshots.
        for (orig, clone) in entry
            .additional_segments
            .iter()
            .zip(cloned.additional_segments.iter())
        {
            assert!(
                Arc::ptr_eq(orig, clone),
                "Cloned additional_segments must share each \
                 segment's Arc payload allocation."
            );
        }
    }

    // ── Segmentation ───────────────────────────────────────

    #[cfg(feature = "capture")]
    #[test]
    fn traffic_entry_segments_large_message() {
        // Push a >65 KB synthetic message through record_received
        // and verify it lands in the ring as one entry with
        // pcap_frame holding the first MAX_PAYLOAD bytes and
        // additional_segments carrying the tail.
        let bufs = TrafficBuffers::new();
        // 100 000 byte payload → two segments (65495 + 34505).
        let big = vec![0xABu8; 100_000];
        bufs.record_received("display", 1, "test", &big);
        let guard = bufs.display.lock().unwrap();
        assert_eq!(guard.entries().len(), 1, "one entry per SPICE message");
        let entry = guard.entries().front().unwrap();
        // pcap_frame is the first segment: TCP wrapping is added,
        // so the frame is bigger than just MAX_PAYLOAD payload —
        // assert against the payload-bearing portion via the
        // segment count and tail size instead of exact byte
        // counts on the framed output.
        assert_eq!(
            entry.additional_segments.len(),
            1,
            "100 KB payload should produce exactly one trailing segment"
        );
        // The total bytes the ring holds must match the framed
        // size, not the raw payload size — and crucially must be
        // > 65 KB, proving the drop-on-overflow path did not
        // fire.
        let total = entry.pcap_frame.len()
            + entry
                .additional_segments
                .iter()
                .map(|s| s.len())
                .sum::<usize>();
        assert!(
            total > 100_000,
            "framed total should exceed raw payload size (TCP/IP headers): got {}",
            total
        );
    }

    #[cfg(feature = "capture")]
    #[test]
    fn traffic_ring_byte_cap_evicts_segmented_entries() {
        // A segmented entry's byte cost includes
        // additional_segments. Push enough oversized entries to
        // exceed a small ring cap and verify total_bytes accounts
        // them correctly during eviction.
        let mut rb = TrafficRingBuffer::new(200);
        for i in 0..5 {
            rb.push(TrafficEntry {
                timestamp: Duration::from_millis(i * 100),
                channel: "test",
                direction: TrafficDirection::Received,
                message_type: i as u16,
                message_name: "test",
                wire_size: 100,
                payload_size: 94,
                pcap_frame: Arc::from(vec![0u8; 50]),
                additional_segments: vec![Arc::from(vec![0u8; 50])],
            });
        }
        // Each entry is 100 bytes; the 200-byte cap holds at
        // most 2 entries.
        assert!(rb.total_bytes() <= 200);
        assert!(rb.len() <= 2);
    }
}
