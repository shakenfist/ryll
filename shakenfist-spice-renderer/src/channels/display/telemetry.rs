//! Decode history and the published `DisplaySnapshot`.

use std::collections::VecDeque;
use std::time::Instant;

use super::DisplayChannel;
use crate::snapshots::DecodeResult;

/// Maximum number of recent decode results to keep in the snapshot.
pub(super) const MAX_RECENT_DECODES: usize = 20;

/// Number of image-cache keys published into `DisplaySnapshot`.
///
/// The cache can hold millions of entries and the snapshot is
/// republished on every send, so materialising and sorting every key
/// was per-send work proportional to cache size, under the snapshot
/// mutex. The 64 most recently used keys answer the question
/// the field exists for ("what is this cache holding, and is it
/// churning?"); `image_cache_entries` carries the true total.
const MAX_SNAPSHOT_IMAGE_CACHE_IDS: usize = 64;

/// Minimum interval between snapshot publishes on the *send* path.
///
/// `update_snapshot` rebuilds several bounded rings and clones the
/// per-stream state, and a server can drive one send per inbound
/// 18-byte `STREAM_DATA` via the `STREAM_REPORT` trigger. Reads still
/// publish unthrottled, so a bug report is never more than one read
/// batch stale; this only collapses bursts of send-side republishes.
const SNAPSHOT_SEND_PUBLISH_MIN_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(50);

/// Maximum number of consecutive ACK-send intervals retained in
/// the snapshot for "video not keeping up" diagnostics. With a
/// typical ACK window of a few hundred messages on a busy
/// display session, 32 intervals covers tens of seconds of
/// recent activity — enough to see whether ACK cadence paused
/// without bloating channel-state.json.
pub(super) const RECENT_ACK_INTERVALS_CAP: usize = 32;

/// Push an ACK-send interval into the bounded ring, evicting
/// the oldest entry when the cap is exceeded. Factored out of
/// `send_ack` so the cap behaviour is unit-testable without
/// standing up a live channel.
pub(super) fn push_ack_interval(ring: &mut VecDeque<f64>, interval_secs: f64) {
    ring.push_back(interval_secs);
    if ring.len() > RECENT_ACK_INTERVALS_CAP {
        ring.pop_front();
    }
}

/// Min / max / mean of `decode_duration_us` over the recent
/// decode ring, excluding cache hits and failures so the result
/// characterises actual decoder cost. Returns `(0, 0, 0)` when
/// no qualifying entries are present.
pub(super) fn recent_decode_duration_stats(decodes: &VecDeque<DecodeResult>) -> (u32, u32, u32) {
    let mut count: u64 = 0;
    let mut sum: u64 = 0;
    let mut min: u32 = u32::MAX;
    let mut max: u32 = 0;
    for d in decodes.iter() {
        if d.from_cache || !d.success {
            continue;
        }
        count += 1;
        sum += u64::from(d.decode_duration_us);
        if d.decode_duration_us < min {
            min = d.decode_duration_us;
        }
        if d.decode_duration_us > max {
            max = d.decode_duration_us;
        }
    }
    match sum.checked_div(count) {
        None => (0, 0, 0),
        Some(mean_u64) => {
            let mean = u32::try_from(mean_u64).unwrap_or(u32::MAX);
            (min, max, mean)
        }
    }
}

/// Min / max / mean of a ring of raw microsecond durations.
/// Returns `(0, 0, 0)` when the ring is empty.
fn mjpeg_duration_stats(ring: &VecDeque<u32>) -> (u32, u32, u32) {
    if ring.is_empty() {
        return (0, 0, 0);
    }
    let mut min = u32::MAX;
    let mut max = 0u32;
    let mut sum = 0u64;
    for &us in ring {
        if us < min {
            min = us;
        }
        if us > max {
            max = us;
        }
        sum += u64::from(us);
    }
    let mean = u32::try_from(sum / ring.len() as u64).unwrap_or(u32::MAX);
    (min, max, mean)
}

impl DisplayChannel {
    /// Record a decode result and update the snapshot.
    pub(super) fn record_decode(&mut self, decode: DecodeResult) {
        self.decode_total_count = self.decode_total_count.saturating_add(1);
        if !decode.success {
            self.decode_failed_count = self.decode_failed_count.saturating_add(1);
        }
        if decode.from_cache {
            self.decode_from_cache_count = self.decode_from_cache_count.saturating_add(1);
        }
        self.recent_decodes.push_back(decode);
        if self.recent_decodes.len() > MAX_RECENT_DECODES {
            self.recent_decodes.pop_front();
        }
    }

    /// Sync local state to the shared snapshot.
    pub(super) fn update_snapshot(&self) {
        let mut snap = self.snapshot.lock().expect("lock poisoned");
        snap.channel_id = self.channel_id;
        snap.ack_generation = self.ack_generation;
        snap.ack_window = self.ack_window;
        snap.message_count = self.message_count;
        snap.last_ack = self.last_ack;
        snap.bytes_in = self.bytes_in;
        snap.bytes_out = self.bytes_out;
        snap.last_recv_ts_secs = self.last_recv_ts_secs;
        snap.last_send_ts_secs = self.last_send_ts_secs;
        snap.ping_recv_count = self.ping_recv_count;
        snap.pong_send_count = self.pong_send_count;
        snap.last_ping_recv_ts_secs = self.last_ping_recv_ts_secs;
        // The image_cache_* snapshot fields are scoped to the renderer's
        // BoundedImageCache only. Summing the GLZ dictionary into them
        // made a 5 GiB image_cache_bytes reading ambiguous between the
        // two caches and so untriageable from a bug report alone. The
        // GLZ dictionary has its own parallel snapshot fields.
        snap.image_cache_entries = self.image_cache.len();
        snap.image_cache_bytes = self.image_cache.bytes();
        // MRU-first and truncated: `keys()` already yields MRU→LRU,
        // so this is O(MAX_SNAPSHOT_IMAGE_CACHE_IDS) rather than
        // O(entries) plus a sort on every publish. See
        // `MAX_SNAPSHOT_IMAGE_CACHE_IDS`.
        snap.image_cache_ids = self
            .image_cache
            .keys()
            .take(MAX_SNAPSHOT_IMAGE_CACHE_IDS)
            .copied()
            .collect();
        snap.image_cache_evictions_total = self.image_cache.evictions_total();
        snap.image_cache_evicted_bytes_total = self.image_cache.evicted_bytes_total();
        snap.image_cache_cap_bytes = self.image_cache.cap_bytes() as u64;
        snap.glz_dictionary_entries = self.glz_dictionary.len();
        snap.glz_dictionary_bytes = self.glz_dictionary.total_bytes();
        snap.glz_dictionary_cap_bytes = self.glz_dictionary.cap_bytes() as u64;
        snap.glz_dictionary_evictions_total = self.glz_dictionary.evictions_total();
        snap.glz_dictionary_evicted_bytes_total = self.glz_dictionary.evicted_bytes_total();
        snap.glz_dictionary_cross_refs_abandoned = self.glz_dictionary.cross_refs_abandoned();
        snap.recent_decodes = self.recent_decodes.clone();

        // Cumulative decode counters and recent-window decode duration
        // stats. The recent-window aggregate excludes cache hits and
        // failures so it characterises actual decoder cost.
        snap.decode_total_count = self.decode_total_count;
        snap.decode_failed_count = self.decode_failed_count;
        snap.decode_from_cache_count = self.decode_from_cache_count;
        let (min_us, max_us, mean_us) = recent_decode_duration_stats(&self.recent_decodes);
        snap.decode_recent_min_us = min_us;
        snap.decode_recent_max_us = max_us;
        snap.decode_recent_mean_us = mean_us;

        // Socket-read fill stats and ACK-send stats.
        snap.socket_read_count = self.socket_read_count;
        snap.socket_reads_at_chunk_cap = self.socket_reads_at_chunk_cap;
        snap.socket_max_chunk_bytes = self.socket_max_chunk_bytes;
        snap.ack_send_count = self.ack_send_count;
        snap.last_ack_send_ts_secs = self.last_ack_send_ts_secs;
        snap.recent_ack_intervals_secs = self.recent_ack_intervals_secs.clone();

        // Pcap writer-queue drop counter.
        snap.writer_dropped_count = self.capture_dropped_count;

        // Stream diagnostics: copy per-stream counters and the
        // aggregate totals so a bug report can answer "did MJPEG
        // frames arrive / decode / paint?" directly. Active
        // streams are listed in stream_id order for stable JSON
        // output; recently-destroyed entries retain insertion
        // (chronological) order from the ring.
        let mut stream_ids: Vec<u32> = self.streams.keys().copied().collect();
        stream_ids.sort_unstable();
        snap.streams_active = stream_ids
            .into_iter()
            .map(|id| Self::stream_state_to_snapshot(id, &self.streams[&id], None))
            .collect();
        snap.streams_created_total = self.streams_created_total;
        snap.streams_destroyed_total = self.streams_destroyed_total;
        snap.streams_rejected_total = self.streams_rejected_total;
        snap.activate_reports_clamped = self.activate_reports_clamped;
        snap.stream_data_orphan_count = self.stream_data_orphan_count;
        snap.streams_recently_destroyed = self.recently_destroyed_streams.clone();
        snap.stream_reports_sent_total = self.stream_reports_sent_total;
        snap.stream_reports_unsupported_signals_sent = 0; // never written yet

        // Aggregate MJPEG decode duration stats. Mirrors the non-stream
        // decode_recent_* pattern but draws from the MJPEG-only duration ring
        // rather than the per-image decode ring.
        let (mjpeg_min, mjpeg_max, mjpeg_mean) = mjpeg_duration_stats(&self.mjpeg_recent_durations);
        snap.mjpeg_decode_recent_min_us = mjpeg_min;
        snap.mjpeg_decode_recent_max_us = mjpeg_max;
        snap.mjpeg_decode_recent_mean_us = mjpeg_mean;
        snap.mjpeg_decode_total_count = self.mjpeg_decode_total_count;
        snap.mjpeg_decode_failed_count = self.mjpeg_decode_failed_count;

        // Aggregate H.264 decode duration stats. Parallel to the MJPEG
        // block above. Reuses the same `mjpeg_duration_stats` helper
        // (renaming would just add churn; the function is codec-agnostic).
        let (h264_min, h264_max, h264_mean) = mjpeg_duration_stats(&self.h264_recent_durations);
        snap.h264_decode_recent_min_us = h264_min;
        snap.h264_decode_recent_max_us = h264_max;
        snap.h264_decode_recent_mean_us = h264_mean;
        snap.h264_decode_total_count = self.h264_decode_total_count;
        snap.h264_decode_failed_count = self.h264_decode_failed_count;

        // Link-up preference-message send markers. Both flip from false to
        // true once and never reset for the life of the channel — they let a
        // bug report confirm the preferences actually went out without
        // having to read the pcap.
        snap.pref_compression_sent = self.pref_compression_sent;
        snap.pref_video_codec_type_sent = self.pref_video_codec_type_sent;
        snap.h264_offer = self.h264;

        self.opcodes.publish_into(&mut *snap);
    }

    /// Publish the snapshot from the send path, at most once per
    /// `SNAPSHOT_SEND_PUBLISH_MIN_INTERVAL`.
    ///
    /// The read loop calls `update_snapshot` directly and is not
    /// throttled, so this only collapses server-driven bursts of
    /// sends (`STREAM_REPORT` in particular) into one publish.
    pub(super) fn update_snapshot_throttled(&mut self) {
        let now = Instant::now();
        let due = self
            .last_send_snapshot_publish
            .is_none_or(|last| now.duration_since(last) >= SNAPSHOT_SEND_PUBLISH_MIN_INTERVAL);
        if due {
            self.last_send_snapshot_publish = Some(now);
            self.update_snapshot();
        }
    }
}
