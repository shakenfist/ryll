//! Bug report infrastructure — bug-report ZIP assembly.
//!
//! The per-channel traffic ring buffer and the pcap budget it
//! feeds are in `crate::traffic`.  Channel-state snapshot types
//! live in
//! `shakenfist_spice_renderer::snapshots`; this module re-exports
//! them so callers in `ryll/` can keep importing them from
//! `crate::bugreport::*`.

use shakenfist_spice_renderer::metrics::RuntimeMetrics;

mod assemble;
mod disconnect;
mod metadata;
mod pedantic;
mod zip;

pub use disconnect::DisconnectCause;
// `ChannelEnd` is `collect_per_channel`'s input type, and only `app/` ever
// builds one.  `app/` is gui-gated, so on a slim build this is an unused
// re-export rather than dead code, which `disconnect`'s module-level
// `allow(dead_code)` does not cover.
#[cfg_attr(not(feature = "gui"), allow(unused_imports))]
pub use disconnect::ChannelEnd;
pub use metadata::{
    BugReportType, NotificationSnapshotState, ReportMetadata, ReportRegion, TriggerTimestamps,
};
pub(crate) use pedantic::PedanticConfig;

// Re-export channel-state snapshot types for ryll-side callers
// (e.g. tests in this file and consumers under `ryll/src/app/`).
#[allow(unused_imports)]
pub use shakenfist_spice_renderer::snapshots::{
    ChannelSnapshots, CursorCacheEntry, CursorSnapshot, DecodeResult, DisplaySnapshot,
    InputEventRecord, InputsSnapshot, MainSnapshot, PlaybackCodec, PlaybackSessionInfo,
    PlaybackSnapshot, RedirectedDevice, StreamSnapshot, UsbredirSnapshot, WebdavSnapshot,
};

// ── Channel state snapshots ─────────────────────────────────
//
// `*Snapshot`, `CursorCacheEntry`, `InputEventRecord`, and
// `DecodeResult` moved to `shakenfist_spice_renderer::snapshots`
// because they describe channel state rather than bug-report
// packaging. They are re-exported above as a transitional
// convenience.

// `ChannelSnapshots` moved to `shakenfist_spice_renderer::snapshots`.

// ── Timestamp utilities ────────────────────────────────────

/// Return the current UTC time as an ISO-8601 string without
/// pulling in a datetime crate.  Uses UNIX_EPOCH + SystemTime.
pub(crate) fn chrono_now() -> String {
    use std::time::SystemTime;
    match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => {
            let secs = d.as_secs();
            // Rough UTC decomposition (no leap-second handling)
            let days = secs / 86400;
            let time_secs = secs % 86400;
            let h = time_secs / 3600;
            let m = (time_secs % 3600) / 60;
            let s = time_secs % 60;

            // Days since 1970-01-01 → (year, month, day)
            // Algorithm from Howard Hinnant's date library (public domain)
            let z = days as i64 + 719468;
            let era = if z >= 0 { z } else { z - 146096 } / 146097;
            let doe = (z - era * 146097) as u64;
            let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
            let y = yoe as i64 + era * 400;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let d = doy - (153 * mp + 2) / 5 + 1;
            let mon = if mp < 10 { mp + 3 } else { mp - 9 };
            let year = if mon <= 2 { y + 1 } else { y };
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                year, mon, d, h, m, s
            )
        }
        Err(_) => String::from("unknown"),
    }
}

/// Filename-safe timestamp: colons replaced with hyphens.
pub(crate) fn filename_timestamp() -> String {
    chrono_now().replace(':', "-")
}

// ── PNG encoding ───────────────────────────────────────────

/// Encode RGBA pixels to PNG bytes in memory.
pub(crate) fn encode_png(pixels: &[u8], width: u32, height: u32) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let cursor = std::io::Cursor::new(&mut buf);
        let mut encoder = png::Encoder::new(cursor, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(pixels)?;
    }
    Ok(buf)
}

/// Extract the RGBA sub-rectangle `region` from a
/// `width × height` RGBA buffer and PNG-encode it.
///
/// `region` is clamped to the surface bounds. Returns
/// `Ok(None)` when the clamped rectangle is empty (e.g. a
/// zero-width click, or a region entirely outside the
/// surface after clamping). Returns `Err` only on PNG
/// encoder failure.
pub(crate) fn encode_region_png(
    pixels: &[u8],
    width: u32,
    height: u32,
    region: &ReportRegion,
) -> anyhow::Result<Option<Vec<u8>>> {
    // Reject obviously-unsafe dimensions before any arithmetic.
    // `DisplaySurface` already clamps at construction, so every
    // live caller passes values within bounds — this guard is
    // insurance against a future caller that skips the surface
    // layer and defends `(width as usize) * 4` from overflow on
    // 32-bit targets.
    if width > shakenfist_spice_renderer::display::MAX_SURFACE_DIMENSION
        || height > shakenfist_spice_renderer::display::MAX_SURFACE_DIMENSION
    {
        return Ok(None);
    }
    let left = region.left.min(width);
    let top = region.top.min(height);
    let right = region.right.min(width);
    let bottom = region.bottom.min(height);
    if right <= left || bottom <= top {
        return Ok(None);
    }
    let crop_w = (right - left) as usize;
    let crop_h = (bottom - top) as usize;

    let src_stride = (width as usize) * 4;
    let dst_stride = crop_w * 4;
    // Defensive: caller should always pass a correctly-sized
    // buffer, but skip silently rather than indexing out of
    // range if they don't.
    if pixels.len() < src_stride * (height as usize) {
        return Ok(None);
    }

    let mut out = vec![0u8; dst_stride * crop_h];
    for row in 0..crop_h {
        let src_y = (top as usize) + row;
        let src_start = src_y * src_stride + (left as usize) * 4;
        let dst_start = row * dst_stride;
        out[dst_start..dst_start + dst_stride]
            .copy_from_slice(&pixels[src_start..src_start + dst_stride]);
    }

    Ok(Some(encode_png(&out, crop_w as u32, crop_h as u32)?))
}

/// Format a byte size for human-readable display.
// Only the GUI's traffic panel and bug-report dialog call this, and both
// are gated behind the `gui` feature, so a slim build warns dead code on
// it.  Narrow to this one item rather than the module: nothing else left
// in `bugreport/mod.rs` is gui-only, and `pedantic` needs no suppression
// at all, which a module-level attribute here would give it anyway.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub(crate) fn format_size(bytes: u32) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1}M", bytes as f64 / 1_000_000.0)
    } else if bytes >= 10_000 {
        format!("{:.1}K", bytes as f64 / 1_000.0)
    } else {
        format!("{}", bytes)
    }
}

// ── Bug report assembly ────────────────────────────────────

/// A fully assembled bug report ready to write to disk.
pub struct BugReport {
    /// Serialised metadata.json content.
    pub(crate) metadata_json: String,
    /// Serialised session.json (AppSnapshot).
    pub(super) session_json: String,
    /// Serialised channel-state.json.
    pub(super) channel_state_json: String,
    /// Pcap bytes (None when capture feature disabled).
    pub(super) pcap_bytes: Option<Vec<u8>>,
    /// PNG screenshot bytes (display reports only).
    pub(super) screenshot_png: Option<Vec<u8>>,
    /// PNG bytes for `screenshot-region.png`: a crop of the
    /// submit-time surface at `ReportMetadata::region`. `None`
    /// when the report isn't Display, no region was selected,
    /// or the clamped region is degenerate. Deliberately
    /// cropped from the submit-time surface rather than the
    /// trigger-time PNG — the two images represent different
    /// moments and the trigger surface may have been a
    /// different size.
    pub(super) screenshot_region_png: Option<Vec<u8>>,
    /// PNG of ryll's whole window, panels and menus included, as the
    /// frame the report was started in drew it. Set by the GUI for
    /// `BugReportType::Ui` reports with `set_window_screenshot`.
    pub(super) window_screenshot_png: Option<Vec<u8>>,
    /// Runtime process and per-thread CPU metrics.
    pub(super) runtime_metrics: RuntimeMetrics,
    /// Pretty-printed notifications.json content (Vec<NotificationEntry>).
    pub(super) notifications_json: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chrono_now_format() {
        let ts = chrono_now();
        // Should match YYYY-MM-DDTHH:MM:SSZ pattern
        assert_eq!(ts.len(), 20);
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], "T");
        assert_eq!(&ts[13..14], ":");
        assert_eq!(&ts[16..17], ":");
    }

    #[test]
    fn test_filename_timestamp() {
        let ts = filename_timestamp();
        assert!(!ts.contains(':'));
        assert!(ts.ends_with('Z'));
    }

    #[test]
    fn test_encode_png() {
        // 2x2 red RGBA image
        let pixels = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let png_bytes = encode_png(&pixels, 2, 2).unwrap();
        // PNG magic bytes
        assert_eq!(&png_bytes[..4], b"\x89PNG");
        assert!(png_bytes.len() > 20);
    }

    // The background encoder thread's contract: given a
    // shared Arc<Mutex<Option<Result<Vec<u8>>>>> slot, a clone of
    // the surface pixels, and width/height, it eventually writes
    // a valid PNG into the slot. No egui or RyllApp involved.
    #[test]
    fn test_trigger_snapshot_worker_encodes_png() {
        use std::sync::Mutex as StdMutex;

        let raw = vec![
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let slot: std::sync::Arc<StdMutex<Option<anyhow::Result<Vec<u8>>>>> =
            std::sync::Arc::new(StdMutex::new(None));
        let slot_for_thread = std::sync::Arc::clone(&slot);

        let handle = std::thread::Builder::new()
            .name("ryll-bugreport-png-test".to_string())
            .spawn(move || {
                let result = encode_png(&raw, 2, 2);
                if let Ok(mut guard) = slot_for_thread.lock() {
                    *guard = Some(result);
                }
            })
            .expect("failed to spawn encoder thread");
        handle.join().expect("encoder thread panicked");

        let guard = slot.lock().expect("slot lock poisoned");
        let bytes = guard
            .as_ref()
            .expect("encoder did not write into slot")
            .as_ref()
            .expect("encoder returned Err");
        assert_eq!(&bytes[..4], b"\x89PNG");
    }

    // `encode_region_png` clamps out-of-bounds rectangles to the
    // surface, and returns `Ok(None)` for degenerate or
    // fully-outside rectangles.
    #[test]
    fn test_encode_region_png_clamps_and_skips_degenerate() {
        // 2x2 RGBA.
        let pixels = vec![
            10u8, 0, 0, 255, 0, 20, 0, 255, 0, 0, 30, 255, 40, 40, 40, 255,
        ];

        // Region extends past the surface → clamps to 2x2 and
        // produces a valid PNG.
        let oversize = ReportRegion {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        let png = encode_region_png(&pixels, 2, 2, &oversize)
            .unwrap()
            .expect("expected Some(PNG) for a clamped region");
        assert_eq!(&png[..4], b"\x89PNG");

        // Zero-width region → None.
        let zero_width = ReportRegion {
            left: 1,
            top: 0,
            right: 1,
            bottom: 2,
        };
        assert!(encode_region_png(&pixels, 2, 2, &zero_width)
            .unwrap()
            .is_none());

        // Zero-height region → None.
        let zero_height = ReportRegion {
            left: 0,
            top: 1,
            right: 2,
            bottom: 1,
        };
        assert!(encode_region_png(&pixels, 2, 2, &zero_height)
            .unwrap()
            .is_none());

        // Entirely outside → clamps to 0×0 → None.
        let outside = ReportRegion {
            left: 10,
            top: 10,
            right: 20,
            bottom: 20,
        };
        assert!(encode_region_png(&pixels, 2, 2, &outside)
            .unwrap()
            .is_none());
    }

    // Stride math: the cropped PNG must contain exactly the
    // source pixels at the cropped sub-rect, round-tripped
    // through the PNG encoder/decoder.
    #[test]
    fn test_encode_region_png_pixels_match_source() {
        // 4x4 RGBA laid out so every pixel is distinct.
        let mut src = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                src.extend_from_slice(&[x * 16, y * 16, (x + y) * 8, 255]);
            }
        }

        // Crop to the 2x2 sub-rect (1,1)-(3,3).
        let region = ReportRegion {
            left: 1,
            top: 1,
            right: 3,
            bottom: 3,
        };
        let png_bytes = encode_region_png(&src, 4, 4, &region)
            .unwrap()
            .expect("expected Some(PNG)");

        let decoder = png::Decoder::new(std::io::Cursor::new(&png_bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut decoded = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut decoded).unwrap();
        assert_eq!(info.width, 2);
        assert_eq!(info.height, 2);

        // Expected 2x2 = pixels at (x=1,y=1), (2,1), (1,2), (2,2).
        let mut expected = Vec::with_capacity(2 * 2 * 4);
        for y in 1..3u8 {
            for x in 1..3u8 {
                expected.extend_from_slice(&[x * 16, y * 16, (x + y) * 8, 255]);
            }
        }
        assert_eq!(&decoded[..info.buffer_size()], expected.as_slice());
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(0), "0");
        assert_eq!(format_size(500), "500");
        assert_eq!(format_size(9999), "9999");
        assert_eq!(format_size(15000), "15.0K");
        assert_eq!(format_size(2_500_000), "2.5M");
    }

    #[test]
    fn test_encode_png_1x1() {
        let pixels = vec![128u8, 64, 32, 255];
        let png_bytes = encode_png(&pixels, 1, 1).unwrap();
        assert_eq!(&png_bytes[..4], b"\x89PNG");
    }
}
