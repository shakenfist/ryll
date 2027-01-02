//! Tests of the display channel telemetry.

use super::*;

// -------------------------------------------------------------------------
// "Video not keeping up" instrumentation
// -------------------------------------------------------------------------

fn decode(success: bool, from_cache: bool, decode_duration_us: u32) -> DecodeResult {
    DecodeResult {
        image_type: "GlzRgb".to_string(),
        image_id: 0,
        width: 0,
        height: 0,
        from_cache,
        success,
        timestamp_secs: 0.0,
        decode_duration_us,
    }
}

#[test]
fn recent_decode_duration_stats_empty_ring_returns_zeros() {
    let ring = VecDeque::new();
    assert_eq!(recent_decode_duration_stats(&ring), (0, 0, 0));
}

#[test]
fn recent_decode_duration_stats_ignores_cache_hits_and_failures() {
    let mut ring = VecDeque::new();
    // Success, non-cache: counted.
    ring.push_back(decode(true, false, 100));
    ring.push_back(decode(true, false, 300));
    ring.push_back(decode(true, false, 200));
    // Cache hit: ignored.
    ring.push_back(decode(true, true, 9999));
    // Failure: ignored.
    ring.push_back(decode(false, false, 9999));
    let (min, max, mean) = recent_decode_duration_stats(&ring);
    assert_eq!(min, 100);
    assert_eq!(max, 300);
    assert_eq!(mean, 200);
}

#[test]
fn recent_decode_duration_stats_all_excluded_returns_zeros() {
    let mut ring = VecDeque::new();
    ring.push_back(decode(true, true, 500));
    ring.push_back(decode(false, false, 1000));
    assert_eq!(recent_decode_duration_stats(&ring), (0, 0, 0));
}

#[test]
fn push_ack_interval_caps_ring_keeping_most_recent() {
    let mut ring: VecDeque<f64> = VecDeque::new();
    // Push 40 distinct intervals.
    for i in 0..40 {
        push_ack_interval(&mut ring, i as f64);
    }
    // Cap is 32; we should have intervals 8..40 in order.
    assert_eq!(ring.len(), RECENT_ACK_INTERVALS_CAP);
    assert_eq!(ring.front().copied(), Some(8.0));
    assert_eq!(ring.back().copied(), Some(39.0));
    let observed: Vec<f64> = ring.iter().copied().collect();
    let expected: Vec<f64> = (8..40).map(|i| i as f64).collect();
    assert_eq!(observed, expected);
}

#[test]
fn push_ack_interval_under_cap_retains_all() {
    let mut ring: VecDeque<f64> = VecDeque::new();
    for i in 0..5 {
        push_ack_interval(&mut ring, i as f64);
    }
    assert_eq!(ring.len(), 5);
    assert_eq!(ring.front().copied(), Some(0.0));
    assert_eq!(ring.back().copied(), Some(4.0));
}
