//! `STREAM_REPORT`: when one is due, and sending it.

use anyhow::Result;

use super::DisplayChannel;
use shakenfist_spice_protocol::display_client;
use shakenfist_spice_protocol::messages::{make_message, StreamReport, WireType};

/// Floor for a `STREAM_ACTIVATE_REPORT` `max_window_size`.
///
/// The window is how many frames may pass before a STREAM_REPORT is
/// due, and any window of zero *or one* makes the
/// `num_frames >= max_window_size` trigger unconditionally true,
/// because `report_num_frames` is already >= 1 when the predicate
/// runs. A server could then force a STREAM_REPORT marshal, a socket
/// flush and a snapshot publish for every inbound `STREAM_DATA`. A
/// window of two to four is wasteful rather than pathological, but 5
/// is spice-server's own default and no server needs feedback finer
/// grained than it asks for, so one floor covers both cases.
pub(super) const STREAM_REPORT_MIN_WINDOW_SIZE: u32 = 5;

/// Clamp range for a `STREAM_ACTIVATE_REPORT` `timeout_ms`.
///
/// The floor keeps a server from requesting a report per frame; at
/// 60 fps a 100 ms window is ~6 frames, comparable to the window
/// floor of 5. The ceiling keeps the value inside `i32`, which
/// the trigger predicate compares against: unclamped, any value from
/// `0x8000_0000` up casts to a negative `i32` and makes the elapsed
/// check unconditionally true. A server wanting reports less often
/// than once a minute is served just as well by the window-size
/// trigger.
pub(super) const STREAM_REPORT_MIN_TIMEOUT_MS: u32 = 100;
pub(super) const STREAM_REPORT_MAX_TIMEOUT_MS: u32 = 60_000;

/// Sliding-window threshold for triggering a STREAM_REPORT
/// early due to consecutive frame drops. Matches spice-gtk's
/// `STREAM_REPORT_DROP_SEQ_LEN_LIMIT` at
/// channel-display.c:1532.
pub(super) const STREAM_REPORT_DROP_SEQ_LEN_LIMIT: u32 = 3;

/// Trigger predicate for STREAM_REPORT, extracted to a
/// free function so each OR branch is unit-testable in
/// isolation. Mirrors spice-gtk's check at
/// channel-display.c:1559-1561.
///
/// `max_window_size` and `timeout_ms` are server-supplied and are
/// clamped where `STREAM_ACTIVATE_REPORT` is parsed, not here: callers
/// must pass a `max_window_size` of at least
/// `STREAM_REPORT_MIN_WINDOW_SIZE` — anything below the floor makes
/// the first branch unconditionally true, since `num_frames` is
/// already >= 1 when the predicate runs — and a `timeout_ms` of at
/// most `i32::MAX` (larger values cast negative and make the second
/// branch unconditionally true). See `STREAM_REPORT_MIN_WINDOW_SIZE`
/// and `STREAM_REPORT_MAX_TIMEOUT_MS`.
pub(super) fn stream_report_should_send(
    num_frames: u32,
    max_window_size: u32,
    elapsed_since_window_start: i32,
    timeout_ms: u32,
    drops_seq_len: u32,
) -> bool {
    num_frames >= max_window_size
        || elapsed_since_window_start >= timeout_ms as i32
        || drops_seq_len >= STREAM_REPORT_DROP_SEQ_LEN_LIMIT
}

/// Clamp a server-supplied `STREAM_ACTIVATE_REPORT` trigger pair into
/// the range `stream_report_should_send` can safely use. Returns
/// `(max_window_size, timeout_ms)`.
///
/// Both values arrive raw from a 16-byte server payload and both feed
/// the send predicate, where an out-of-range value makes a branch
/// unconditionally true and lets the server force a STREAM_REPORT
/// marshal, a socket flush and a snapshot publish for every inbound
/// 18-byte STREAM_DATA. See the constants above for each bound.
pub(super) fn clamp_stream_report_params(max_window_size: u32, timeout_ms: u32) -> (u32, u32) {
    (
        max_window_size.max(STREAM_REPORT_MIN_WINDOW_SIZE),
        timeout_ms.clamp(STREAM_REPORT_MIN_TIMEOUT_MS, STREAM_REPORT_MAX_TIMEOUT_MS),
    )
}

impl DisplayChannel {
    /// Send a STREAM_REPORT for `stream_id`. Marshals the 32-byte
    /// LE payload per `SpiceMsgcDisplayStreamReport`
    /// (spice.proto:1004-1026), updates the per-stream mirrors,
    /// resets the rolling-window counters, and bumps the
    /// cumulative `stream_reports_sent_total` counter.
    ///
    /// `last_frame_delay` is recomputed here at send time as
    /// `report_end_frame_mm_time - mm_clock.now()` to match
    /// spice-gtk's "margin from the most recent frame, relative
    /// to now" semantic (channel-display.c:1572).
    pub(super) async fn send_stream_report(&mut self, stream_id: u32) -> Result<()> {
        // Snapshot the values we need into locals so the mutable
        // borrow on `self.streams` ends before we call
        // `send_with_log` (which takes `&mut self`).
        let now_mm_time = self.mm_clock.now();
        let now_secs = self.traffic.elapsed().as_secs_f64();

        let payload = if let Some(stream) = self.streams.get_mut(&stream_id) {
            let last_frame_delay: i32 =
                (stream.report_end_frame_mm_time as i64).wrapping_sub(now_mm_time as i64) as i32;

            let mut buf = Vec::with_capacity(StreamReport::SIZE);
            StreamReport {
                stream_id,
                unique_id: stream.report_unique_id,
                start_frame_mm_time: stream.report_start_frame_mm_time,
                end_frame_mm_time: stream.report_end_frame_mm_time,
                num_frames: stream.report_num_frames,
                num_drops: stream.report_num_drops,
                last_frame_delay,
                // audio_delay = UINT32_MAX: no audio latency is
                // surfaced yet, and measuring it was left out of
                // scope for the stream-caps work.
                audio_delay: u32::MAX,
            }
            .write(&mut buf);

            // Mirror counters into last_report_* and reset rolling.
            stream.last_report_num_frames = stream.report_num_frames;
            stream.last_report_num_drops = stream.report_num_drops;
            stream.last_report_last_frame_delay = last_frame_delay;
            stream.report_send_count = stream.report_send_count.saturating_add(1);
            stream.last_report_sent_ts_secs = Some(now_secs);
            stream.report_num_frames = 0;
            stream.report_num_drops = 0;
            stream.report_drops_seq_len = 0;
            stream.report_start_frame_mm_time = 0;
            stream.report_end_frame_mm_time = 0;
            stream.report_start_now_mm_time = 0;

            Some(buf)
        } else {
            None
        };

        if let Some(payload) = payload {
            let msg = make_message(display_client::STREAM_REPORT, &payload);
            self.send_with_log(display_client::STREAM_REPORT, &msg)
                .await?;
            self.stream_reports_sent_total = self.stream_reports_sent_total.saturating_add(1);
        }

        Ok(())
    }
}
