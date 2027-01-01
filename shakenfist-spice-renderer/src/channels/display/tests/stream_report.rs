//! Tests of stream activate reports.

use super::*;

// -------------------------------------------------------------------------
// stream_report_should_send tests
// -------------------------------------------------------------------------

#[test]
fn stream_report_predicate_fires_on_frame_window() {
    assert!(stream_report_should_send(5, 5, 100, 1000, 0));
    assert!(!stream_report_should_send(4, 5, 100, 1000, 0));
}

#[test]
fn stream_report_predicate_fires_on_timeout() {
    assert!(stream_report_should_send(1, 5, 1000, 1000, 0));
    assert!(!stream_report_should_send(1, 5, 999, 1000, 0));
}

#[test]
fn stream_report_predicate_fires_on_drop_sequence() {
    assert!(stream_report_should_send(
        1,
        5,
        100,
        1000,
        STREAM_REPORT_DROP_SEQ_LEN_LIMIT
    ));
    assert!(!stream_report_should_send(
        1,
        5,
        100,
        1000,
        STREAM_REPORT_DROP_SEQ_LEN_LIMIT - 1
    ));
}

#[test]
fn stream_report_predicate_does_not_fire_idle() {
    assert!(!stream_report_should_send(0, 5, 0, 1000, 0));
}

// -------------------------------------------------------------------------
// clamp_stream_report_params tests
// -------------------------------------------------------------------------

#[test]
fn clamp_leaves_sane_activate_report_values_alone() {
    assert_eq!(clamp_stream_report_params(5, 1000), (5, 1000));
}

#[test]
fn clamp_raises_a_window_of_one_to_the_floor() {
    // A window of one used to pass through unclamped, which is the
    // same defect as a window of zero: `num_frames >= 1` is true on
    // the very first frame, since report_num_frames is already >= 1
    // when the predicate runs.
    let (window, _) = clamp_stream_report_params(1, 1000);
    assert_eq!(window, STREAM_REPORT_MIN_WINDOW_SIZE);
}

#[test]
fn clamp_raises_every_window_below_the_floor() {
    for raw in [0u32, 1, 4] {
        let (window, _) = clamp_stream_report_params(raw, 1000);
        assert_eq!(
            window, STREAM_REPORT_MIN_WINDOW_SIZE,
            "window {raw} must be raised to the floor"
        );
    }
    for raw in [
        STREAM_REPORT_MIN_WINDOW_SIZE,
        STREAM_REPORT_MIN_WINDOW_SIZE + 1,
    ] {
        let (window, _) = clamp_stream_report_params(raw, 1000);
        assert_eq!(window, raw, "window {raw} is at or above the floor");
    }
}

#[test]
fn a_clamped_window_of_one_does_not_report_on_every_frame() {
    // The bug this floor closes: unclamped, a window of one made
    // the frame-count branch fire on the first frame of every
    // window, which is one STREAM_REPORT marshal, socket flush and
    // snapshot publish per inbound STREAM_DATA.
    let (window, timeout_ms) = clamp_stream_report_params(1, 1000);
    assert!(
        !stream_report_should_send(1, window, 0, timeout_ms, 0),
        "a clamped window must not trigger on the first frame"
    );
    assert!(
        stream_report_should_send(window, window, 0, timeout_ms, 0),
        "the frame-count branch must still fire at the window's end"
    );
}

#[test]
fn clamp_keeps_timeout_inside_i32() {
    // Unclamped, anything from 0x8000_0000 up casts to a negative
    // i32 in the predicate and makes the elapsed check always true.
    for raw in [0x8000_0000u32, 0xFFFF_FFFF, u32::MAX / 2 + 1] {
        let (_, timeout_ms) = clamp_stream_report_params(5, raw);
        assert_eq!(timeout_ms, STREAM_REPORT_MAX_TIMEOUT_MS);
        assert!(timeout_ms as i32 > 0, "clamped timeout must stay positive");
        assert!(!stream_report_should_send(1, 5, 0, timeout_ms, 0));
    }
}

#[test]
fn clamp_raises_a_too_small_timeout_to_the_floor() {
    assert_eq!(
        clamp_stream_report_params(5, 0),
        (5, STREAM_REPORT_MIN_TIMEOUT_MS)
    );
    assert_eq!(
        clamp_stream_report_params(5, 1),
        (5, STREAM_REPORT_MIN_TIMEOUT_MS)
    );
}

// -------------------------------------------------------------------------
// STREAM_REPORT wire-format round-trip
// -------------------------------------------------------------------------

#[test]
fn stream_report_payload_round_trip() {
    // Hand-built payload using known values; assert each
    // offset decodes back to the input. Layout per
    // spice.proto's SpiceMsgcDisplayStreamReport
    // (spice-common spice.proto:1004-1026).
    let stream_id: u32 = 0x1111_2222;
    let unique_id: u32 = 0xDEAD_BEEF;
    let start_mm: u32 = 100;
    let end_mm: u32 = 200;
    let num_frames: u32 = 5;
    let num_drops: u32 = 1;
    let last_frame_delay: i32 = -42;
    let audio_delay: u32 = u32::MAX;

    let mut buf = Vec::with_capacity(32);
    buf.extend_from_slice(&stream_id.to_le_bytes());
    buf.extend_from_slice(&unique_id.to_le_bytes());
    buf.extend_from_slice(&start_mm.to_le_bytes());
    buf.extend_from_slice(&end_mm.to_le_bytes());
    buf.extend_from_slice(&num_frames.to_le_bytes());
    buf.extend_from_slice(&num_drops.to_le_bytes());
    buf.extend_from_slice(&last_frame_delay.to_le_bytes());
    buf.extend_from_slice(&audio_delay.to_le_bytes());

    assert_eq!(buf.len(), 32);
    assert_eq!(read_u32_le(&buf, 0), stream_id);
    assert_eq!(read_u32_le(&buf, 4), unique_id);
    assert_eq!(read_u32_le(&buf, 8), start_mm);
    assert_eq!(read_u32_le(&buf, 12), end_mm);
    assert_eq!(read_u32_le(&buf, 16), num_frames);
    assert_eq!(read_u32_le(&buf, 20), num_drops);
    // i32 round-trip via u32 reinterpretation — the same 4
    // bytes; signedness is purely interpretation.
    assert_eq!(read_u32_le(&buf, 24) as i32, last_frame_delay);
    assert_eq!(read_u32_le(&buf, 28), audio_delay);
}

/// A `STREAM_ACTIVATE_REPORT` payload asking for `window` frames
/// and `timeout_ms` milliseconds between reports.
fn stream_activate_report_payload(window: u32, timeout_ms: u32) -> Vec<u8> {
    let mut v = Vec::new();
    StreamActivateReport {
        stream_id: 0,
        unique_id: 7,
        max_window_size: window,
        timeout_ms,
    }
    .write(&mut v);
    v
}

#[tokio::test]
async fn an_activate_report_below_the_window_floor_is_clamped_and_counted() {
    let (mut channel, _peer) = test_display_channel().await;
    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(0, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("stream_create must not error");

    channel
        .handle_message(
            display_server::STREAM_ACTIVATE_REPORT,
            &stream_activate_report_payload(1, 1000),
        )
        .await
        .expect("a clamped stream_activate_report is not an error");

    assert_eq!(channel.activate_reports_clamped, 1);
    let stream = channel.streams.get(&0).expect("stream 0 is live");
    assert!(stream.report_is_active, "the report is still activated");
    assert_eq!(
        stream.report_max_window_size, STREAM_REPORT_MIN_WINDOW_SIZE,
        "the stream must hold the clamped window, not the asked-for one"
    );

    channel.update_snapshot();
    assert_eq!(
        channel
            .snapshot
            .lock()
            .expect("lock poisoned")
            .activate_reports_clamped,
        1
    );
    // A server can send this message as often as it likes, so the
    // log line is bounded and the counter carries the repeats.
    assert!(
        logging::warn_once_keys().contains(&"display:stream_activate_report:clamped"),
        "the clamp has to log once per session, not once per message"
    );
}

#[tokio::test]
async fn an_activate_report_inside_the_bounds_is_not_counted() {
    // One count per clamped message, and none at all for a message
    // that needed nothing clamped — a counter that ticks for every
    // activate report says nothing about the server.
    let (mut channel, _peer) = test_display_channel().await;
    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(0, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("stream_create must not error");

    channel
        .handle_message(
            display_server::STREAM_ACTIVATE_REPORT,
            &stream_activate_report_payload(STREAM_REPORT_MIN_WINDOW_SIZE, 1000),
        )
        .await
        .expect("stream_activate_report must not error");

    assert_eq!(channel.activate_reports_clamped, 0);
    assert_eq!(
        channel
            .streams
            .get(&0)
            .expect("stream 0 is live")
            .report_max_window_size,
        STREAM_REPORT_MIN_WINDOW_SIZE
    );
}

#[tokio::test]
async fn an_activate_report_with_both_values_clamped_counts_once() {
    let (mut channel, _peer) = test_display_channel().await;

    channel
        .handle_message(
            display_server::STREAM_ACTIVATE_REPORT,
            &stream_activate_report_payload(1, u32::MAX),
        )
        .await
        .expect("a clamped stream_activate_report is not an error");

    assert_eq!(
        channel.activate_reports_clamped, 1,
        "the count is per message, not per clamped field"
    );
}
