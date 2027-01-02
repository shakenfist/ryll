//! Per-stream state, and retiring a stream.

use tracing::{info, warn};

use super::DisplayChannel;
use crate::snapshots::StreamSnapshot;
use shakenfist_spice_compression::{
    VideoDecoder, SPICE_VIDEO_CODEC_TYPE_H264, SPICE_VIDEO_CODEC_TYPE_MJPEG,
};
use shakenfist_spice_protocol::messages::Clip;

pub(super) struct StreamState {
    pub(super) surface_id: u32,
    pub(super) codec_type: u8,
    pub(super) stream_width: u32,
    pub(super) stream_height: u32,
    pub(super) dest_top: u32,
    pub(super) dest_left: u32,
    pub(super) dest_bottom: u32,
    pub(super) dest_right: u32,
    /// Per-stream video decoder, selected at `STREAM_CREATE` by
    /// [`shakenfist_spice_compression::video::for_stream`]. Holds any
    /// codec-specific state (e.g. the MJPEG DHT cache, or H.264 reference
    /// frames). The boxed trait object is moved when the stream is retired.
    pub(super) video_decoder: Box<dyn VideoDecoder>,
    /// Session-relative seconds at `STREAM_CREATE`.
    pub(super) created_at_secs: f64,
    /// Counters mirrored into `StreamSnapshot` by `update_snapshot`.
    /// See snapshot field docs for semantics.
    pub(super) frames_received: u64,
    pub(super) frames_decoded_ok: u64,
    pub(super) frames_decode_failed: u64,
    pub(super) frames_dropped_empty_dest: u64,
    pub(super) last_frame_ts_secs: Option<f64>,
    pub(super) last_decode_ok_ts_secs: Option<f64>,
    pub(super) last_decode_duration_us: u32,
    /// Set once this stream has been warned about as an H.264 stream
    /// that decodes nothing; see [`warn_if_h264_never_decodes`].
    pub(super) warned_never_decodes: bool,
    /// The stream's `TOP_DOWN` flag. Without it the frames arrive
    /// bottom-up and their rows are flipped before painting.
    pub(super) top_down: bool,
    /// Where this stream is allowed to paint, from `STREAM_CREATE` and
    /// replaced by each `STREAM_CLIP`. A clip of type `NONE` allows
    /// the whole dest rect.
    pub(super) clip: Clip,
    /// The
    /// [`Unpainted::bit`](crate::channels::stream_compose::Unpainted::bit)s
    /// of the reasons this stream has been warned about for a frame
    /// it decoded but did not paint.
    pub(super) warned_unpainted: u8,
    // Report state — populated by STREAM_ACTIVATE_REPORT; reset
    // to defaults at STREAM_CREATE. See spice.proto's
    // SpiceMsgDisplayStreamActivateReport and
    // SpiceMsgcDisplayStreamReport.
    pub(super) report_is_active: bool,
    pub(super) report_unique_id: u32,
    pub(super) report_max_window_size: u32,
    pub(super) report_timeout_ms: u32,
    // Rolling window counters, updated per frame and reset on each
    // STREAM_REPORT send.
    pub(super) report_num_frames: u32,
    pub(super) report_num_drops: u32,
    pub(super) report_drops_seq_len: u32,
    pub(super) report_start_frame_mm_time: u32,
    pub(super) report_end_frame_mm_time: u32,
    pub(super) report_start_now_mm_time: u32,
    // Cumulative — don't reset.
    pub(super) report_send_count: u32,
    pub(super) last_report_sent_ts_secs: Option<f64>,
    // Mirrors of the last sent report's values (for snapshots).
    pub(super) last_report_num_frames: u32,
    pub(super) last_report_num_drops: u32,
    pub(super) last_report_last_frame_delay: i32,
}

/// Maximum number of concurrently-open server video streams.
///
/// `stream_id` is a server-chosen `u32`, so without a cap a server can
/// mint streams until the client runs out of memory. Each open stream
/// now owns a `Box<dyn VideoDecoder>`, and an H.264 decoder is an
/// openh264 instance costing megabytes, so the cost per surplus stream
/// is no longer the cached DHT it used to be.
///
/// spice-gtk's practical ceiling is single digits — one stream per
/// promoted video region, and a server that promotes more than a
/// handful at once is misbehaving. 16 leaves generous headroom over
/// anything legitimate while bounding worst-case decoder memory at
/// tens of megabytes rather than gigabytes.
pub(super) const MAX_CONCURRENT_STREAMS: usize = 16;

/// Maximum number of recently-destroyed streams retained for
/// post-mortem diagnostics. Streams flap fast enough on a misbehaving
/// spice-server (observed: stream every ~15 s with ~2 s lifetime)
/// that 16 entries comfortably covers a few minutes of session
/// time without bloating channel-state.json.
const MAX_RECENT_DESTROYED_STREAMS: usize = 16;

/// Frames an H.264 stream may receive without a decoded picture
/// before [`warn_if_h264_never_decodes`] says so.
pub(super) const H264_NO_PICTURE_WARN_FRAMES: u64 = 10;

/// Warn, once per stream, when an H.264 stream's first
/// [`H264_NO_PICTURE_WARN_FRAMES`] frames have produced no picture.
///
/// ryll offers H.264 by default, after MJPEG, and spice-server's
/// display channel honours that order. A guest's spice-streaming-agent
/// does not: it may choose H.264, and spice-server's GStreamer H.264
/// does not decode in ryll (ryll#398, ryll#547), which leaves the
/// streamed region black or stale with nothing to say why. A frame
/// that fails and a packet that completes no picture count alike,
/// because which of the two openh264 reports for such a stream varies.
pub(super) fn warn_if_h264_never_decodes(stream_id: u32, stream: &mut StreamState) {
    if stream.codec_type != SPICE_VIDEO_CODEC_TYPE_H264
        || stream.warned_never_decodes
        || stream.frames_decoded_ok > 0
        // A frame dropped for an empty dest rect decoded perfectly
        // well; it just had nowhere to go. Telling the user to restart
        // with --no-h264 over that would blame the decoder for the
        // server's rectangle.
        || stream.frames_dropped_empty_dest > 0
        || stream.frames_received < H264_NO_PICTURE_WARN_FRAMES
    {
        return;
    }
    stream.warned_never_decodes = true;
    warn!(
        "display: H.264 stream {} has decoded no picture from its first {} frames \
         ({} failed); this server's H.264 may not decode in ryll (ryll#398, ryll#547). \
         Restart ryll with --no-h264 to ask for MJPEG instead",
        stream_id, stream.frames_received, stream.frames_decode_failed
    );
}

impl DisplayChannel {
    /// Build a `StreamSnapshot` from a live `StreamState`.
    /// `destroyed_at` is `None` for active streams (entries in
    /// `streams_active`) and `Some(now)` for entries being
    /// moved into `recently_destroyed_streams`.
    pub(super) fn stream_state_to_snapshot(
        id: u32,
        s: &StreamState,
        destroyed_at: Option<f64>,
    ) -> StreamSnapshot {
        StreamSnapshot {
            stream_id: id,
            surface_id: s.surface_id,
            codec_type: s.codec_type,
            stream_width: s.stream_width,
            stream_height: s.stream_height,
            dest_top: s.dest_top,
            dest_left: s.dest_left,
            dest_bottom: s.dest_bottom,
            dest_right: s.dest_right,
            created_at_secs: s.created_at_secs,
            frames_received: s.frames_received,
            frames_decoded_ok: s.frames_decoded_ok,
            frames_decode_failed: s.frames_decode_failed,
            frames_dropped_empty_dest: s.frames_dropped_empty_dest,
            last_frame_ts_secs: s.last_frame_ts_secs,
            last_decode_ok_ts_secs: s.last_decode_ok_ts_secs,
            last_decode_duration_us: s.last_decode_duration_us,
            destroyed_at_secs: destroyed_at,
            report_is_active: s.report_is_active,
            report_unique_id: s.report_unique_id,
            report_max_window_size: s.report_max_window_size,
            report_timeout_ms: s.report_timeout_ms,
            report_send_count: s.report_send_count,
            last_report_sent_ts_secs: s.last_report_sent_ts_secs,
            last_report_num_frames: s.last_report_num_frames,
            last_report_num_drops: s.last_report_num_drops,
            last_report_last_frame_delay: s.last_report_last_frame_delay,
            // video_decoder_backend is the general field: always the
            // active decoder's name regardless of codec (e.g.
            // "libjpeg-turbo", "ImageIO", "H264 (openh264)").
            video_decoder_backend: s.video_decoder.name().to_string(),
            // mjpeg_decoder_backend is the backwards-compat field for
            // existing bug-report consumers. Populated only for MJPEG
            // streams; empty string for H.264 and any other codec so
            // consumers can distinguish "MJPEG with a named backend"
            // from "this field doesn't apply to this stream's codec".
            mjpeg_decoder_backend: if s.codec_type == SPICE_VIDEO_CODEC_TYPE_MJPEG {
                s.video_decoder.name().to_string()
            } else {
                String::new()
            },
        }
    }

    /// Snapshot a dying stream into the recently-destroyed ring,
    /// evicting the oldest entry when the cap is exceeded, and
    /// log the final per-stream counters at INFO so the console
    /// is useful even without a bug report.
    pub(super) fn retire_stream(&mut self, stream_id: u32, state: &StreamState, destroyed_at: f64) {
        let lifetime = destroyed_at - state.created_at_secs;
        // `decoded_ok` counts painted frames, so a stream whose dest
        // rect enclosed no pixels reads as nothing decoded while
        // frames arrived. Say where they went, as the GUI's stream
        // panel does.
        info!(
            "display: stream_destroy id={} (lifetime={:.2}s, received={}, \
             decoded_ok={}, decode_failed={}, dropped_empty_dest={}, \
             last_frame_age={})",
            stream_id,
            lifetime,
            state.frames_received,
            state.frames_decoded_ok,
            state.frames_decode_failed,
            state.frames_dropped_empty_dest,
            state
                .last_frame_ts_secs
                .map(|t| format!("{:.2}s", destroyed_at - t))
                .unwrap_or_else(|| "never".to_string()),
        );
        self.recently_destroyed_streams
            .push_back(Self::stream_state_to_snapshot(
                stream_id,
                state,
                Some(destroyed_at),
            ));
        if self.recently_destroyed_streams.len() > MAX_RECENT_DESTROYED_STREAMS {
            self.recently_destroyed_streams.pop_front();
        }
    }
}
