//! Renderer → browser cursor relay.
//!
//! Subscribes to the broadcast bus of [`ChannelEvent`]s emitted
//! by `run_connection` and forwards [`ChannelEvent::CursorShape`]
//! and [`ChannelEvent::CursorPosition`] to the browser over the
//! active bridge's control datachannel. The browser renders the
//! cursor as an `<img>` overlay above the `<video>`; the host
//! browser cursor is hidden over the video so the SPICE cursor
//! wins.
//!
//! Wire format (control DC, JSON envelopes):
//!
//! ```json
//! { "type": "cursor-shape", "png_b64": "...", "hot_x": 0, "hot_y": 0 }
//! { "type": "cursor-pos",   "x_norm": 0.5, "y_norm": 0.5 }
//! { "type": "cursor-hide" }
//! { "type": "cursor-show" }
//! ```
//!
//! Cursor shapes are encoded as PNG (using the existing `png`
//! crate already in ryll's dependency graph) and base64'd into
//! a JSON string. The shape payload is small in absolute terms
//! (a typical 32x32 RGBA cursor is ~4 KiB raw, well under 1 KiB
//! after PNG-encoding the typical sparse alpha channel). Cursor
//! position events are normalised against the primary surface
//! size so the browser can map them onto whatever
//! letterbox-corrected video area it currently has.
//!
//! `CursorPosition::visible == false` is dispatched as a
//! `cursor-hide`; `true` as a `cursor-show`. The renderer's
//! `ChannelEvent` enum doesn't carry separate hide/show
//! variants, just the per-position flag.

use std::borrow::Cow;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::Serialize;
use shakenfist_spice_protocol::warn_once;
use shakenfist_spice_renderer::{ChannelEvent, CursorImage, SurfaceMirror};

use super::control::{send_to_bridge, ControlSink};
use tokio::sync::{broadcast, Mutex};
use tracing::{debug, warn};

/// The largest cursor side, in pixels, PNG-encoded for the browser.
///
/// The question this answers is how many bytes one cursor shape can
/// put on the control data channel. A shape goes out as a PNG,
/// base64'd into a JSON envelope, and the guest chooses its geometry:
/// the RGBA source grows with the shape's area, and base64 adds a
/// third again to whatever the PNG comes to. 96x96 is past any cursor
/// a guest realistically sets — the usual one is 32x32 — and keeps a
/// single envelope to a few KiB even for a shape that compresses
/// badly. A larger shape is scaled down to fit rather than refused,
/// because a cursor is presentation: scaling keeps the pointer
/// working, where refusing leaves a stale one on screen with nothing
/// to explain it.
///
/// This is deliberately **not** shared with `MAX_POINTER_SIDE` in
/// `shakenfist-spice-rdp/src/cursor.rs`, which holds the same number
/// today but answers a different question: there the limit is what
/// the RDP pointer wire format can encode, past which the pointer
/// fails to encode and the client is dropped. Nothing ties a data
/// channel's byte volume to another protocol's encode limit, so the
/// two numbers are free to move apart, and unifying them would
/// assert a coupling that does not exist.
const MAX_CURSOR_SIDE: u16 = 96;

/// Wire-format server → browser cursor messages. The `type`
/// discriminator matches the JSON envelopes parsed by `app.js`.
#[derive(Serialize)]
#[serde(tag = "type")]
enum CursorMsg<'a> {
    #[serde(rename = "cursor-shape")]
    Shape {
        png_b64: &'a str,
        hot_x: u16,
        hot_y: u16,
    },
    #[serde(rename = "cursor-pos")]
    Pos { x_norm: f32, y_norm: f32 },
    #[serde(rename = "cursor-hide")]
    Hide,
    #[serde(rename = "cursor-show")]
    Show,
}

/// Spawn-friendly relay. Loops until the broadcast channel
/// closes (i.e. the renderer's session orchestrator has exited).
/// `Lagged` from the broadcast receiver is logged and skipped —
/// the cursor stream is stateless deltas, so a missed shape
/// will be re-sent on the next pointer move and a missed
/// position is corrected by the next `CursorPosition`.
pub async fn run_cursor_relay(
    mut event_rx: broadcast::Receiver<ChannelEvent>,
    control_tx: ControlSink,
    surface_mirror: Arc<Mutex<SurfaceMirror>>,
) {
    loop {
        match event_rx.recv().await {
            Ok(ChannelEvent::CursorShape(image)) => match encode_shape(&image) {
                Ok(payload) => send_to_bridge(&control_tx, payload),
                Err(e) => warn!("web cursor: failed to encode shape: {}", e),
            },
            Ok(ChannelEvent::CursorPosition { x, y, visible }) => {
                if !visible {
                    if let Ok(payload) = serde_json::to_vec(&CursorMsg::Hide) {
                        send_to_bridge(&control_tx, payload);
                    }
                    continue;
                }
                let dims = {
                    let guard = surface_mirror.lock().await;
                    guard.primary_surface().map(|s| s.size())
                };
                let Some((w, h)) = dims else {
                    // No primary surface yet — drop silently.
                    continue;
                };
                let payload = match encode_position(x, y, w, h) {
                    Ok(p) => p,
                    Err(e) => {
                        warn!("web cursor: failed to encode position: {}", e);
                        continue;
                    }
                };
                send_to_bridge(&control_tx, payload);
                // After re-showing the cursor (visible=true) make
                // sure the overlay isn't hidden from a previous
                // hide.  The browser only reveals the overlay
                // again when it sees a new shape OR an explicit
                // show; sending a `cursor-show` after a real
                // position keeps the overlay visible without
                // flicker.
                if let Ok(p) = serde_json::to_vec(&CursorMsg::Show) {
                    send_to_bridge(&control_tx, p);
                }
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(n)) => {
                warn!(
                    "web cursor: lagged by {} events; the next \
                     cursor delta will resync",
                    n
                );
            }
            Err(broadcast::error::RecvError::Closed) => {
                debug!("web cursor: event channel closed; relay exiting");
                return;
            }
        }
    }
}

/// A cursor shape as it goes to the browser: no larger than
/// [`MAX_CURSOR_SIDE`] on its longest side, with the hot spot in
/// the coordinates of whatever geometry survived.
struct FittedShape<'a> {
    width: u16,
    height: u16,
    hot_spot_x: u16,
    hot_spot_y: u16,
    /// Borrowed from the source shape when nothing was scaled, which
    /// is every cursor a sane guest sets.
    pixels: Cow<'a, [u8]>,
}

/// Scale a [`CursorImage`] down until its longest side is at most
/// [`MAX_CURSOR_SIDE`], keeping its aspect ratio, by nearest
/// neighbour. A shape already inside the bound is passed through
/// untouched.
///
/// The hot spot is scaled in the same proportion, and clamped inside
/// the scaled shape: left alone it would point at a pixel that no
/// longer exists, so the guest's click point would drift away from
/// where the pointer appears to aim.
///
/// Errors on a shape with a zero side, or one carrying fewer pixels
/// than its geometry claims, rather than scaling from memory it does
/// not have.
fn fit_shape(image: &CursorImage) -> anyhow::Result<FittedShape<'_>> {
    let (src_width, src_height) = (image.width, image.height);
    anyhow::ensure!(
        src_width != 0 && src_height != 0,
        "cursor shape has a zero side ({}x{})",
        src_width,
        src_height
    );
    let src_len = usize::from(src_width) * usize::from(src_height) * 4;
    let src = image
        .pixels
        .get(..src_len)
        .ok_or_else(|| anyhow::anyhow!("cursor shape carries fewer pixels than its geometry"))?;

    let longest = src_width.max(src_height);
    if longest <= MAX_CURSOR_SIDE {
        return Ok(FittedShape {
            width: src_width,
            height: src_height,
            hot_spot_x: image.hot_spot_x,
            hot_spot_y: image.hot_spot_y,
            pixels: Cow::Borrowed(src),
        });
    }
    warn_once!(
        "web:cursor:shape_scaled",
        "web cursor: scaling a {}x{} shape down to fit {} pixels a side \
         before PNG-encoding it for the browser",
        src_width,
        src_height,
        MAX_CURSOR_SIDE
    );

    let scale = |side: u16| {
        let scaled = u32::from(side) * u32::from(MAX_CURSOR_SIDE) / u32::from(longest);
        // At most MAX_CURSOR_SIDE, so always fits; never zero, so a
        // very long thin shape keeps a side rather than vanishing.
        u16::try_from(scaled).unwrap_or(MAX_CURSOR_SIDE).max(1)
    };
    let (width, height) = (scale(src_width), scale(src_height));
    // The source coordinate a destination coordinate samples, and the
    // destination of a source hot-spot coordinate: the same
    // proportion in each direction, so an unscaled side maps to
    // itself.
    let sample = |dst: u16, dst_side: u16, src_side: u16| {
        usize::try_from(u32::from(dst) * u32::from(src_side) / u32::from(dst_side)).unwrap_or(0)
    };
    let place = |hot: u16, src_side: u16, dst_side: u16| {
        let placed = u32::from(hot) * u32::from(dst_side) / u32::from(src_side);
        u16::try_from(placed).unwrap_or(u16::MAX).min(dst_side - 1)
    };

    let src_stride = usize::from(src_width) * 4;
    let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height) * 4);
    for row in 0..height {
        let src_row = sample(row, height, src_height) * src_stride;
        for column in 0..width {
            let at = src_row + sample(column, width, src_width) * 4;
            pixels.extend_from_slice(&src[at..at + 4]);
        }
    }
    Ok(FittedShape {
        width,
        height,
        hot_spot_x: place(image.hot_spot_x, src_width, width),
        hot_spot_y: place(image.hot_spot_y, src_height, height),
        pixels: Cow::Owned(pixels),
    })
}

/// PNG-encode a [`CursorImage`] and wrap it in a `cursor-shape`
/// JSON envelope ready for the control DC. The shape is first
/// scaled to fit [`MAX_CURSOR_SIDE`], so the guest's geometry does
/// not decide how many bytes the channel carries.
fn encode_shape(image: &CursorImage) -> anyhow::Result<Vec<u8>> {
    let fitted = fit_shape(image)?;
    let png_bytes = encode_png(&fitted)?;
    let png_b64 = STANDARD.encode(&png_bytes);
    let msg = CursorMsg::Shape {
        png_b64: &png_b64,
        hot_x: fitted.hot_spot_x,
        hot_y: fitted.hot_spot_y,
    };
    Ok(serde_json::to_vec(&msg)?)
}

/// Encode an RGBA8 [`FittedShape`] as a PNG byte stream using
/// the `png` crate already in ryll's dep tree (also used by the
/// bug-report screenshotter).
fn encode_png(shape: &FittedShape<'_>) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder =
            png::Encoder::new(&mut out, u32::from(shape.width), u32::from(shape.height));
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&shape.pixels)?;
    }
    Ok(out)
}

/// Encode a `(x, y)` cursor position normalised against the
/// primary surface size into a `cursor-pos` JSON envelope.
fn encode_position(x: u16, y: u16, width: u32, height: u32) -> anyhow::Result<Vec<u8>> {
    let w = width.max(1) as f32;
    let h = height.max(1) as f32;
    let msg = CursorMsg::Pos {
        x_norm: (x as f32) / w,
        y_norm: (y as f32) / h,
    };
    Ok(serde_json::to_vec(&msg)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn dummy_cursor(width: u16, height: u16) -> CursorImage {
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..(width as usize * height as usize) {
            pixels.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]);
        }
        CursorImage {
            width,
            height,
            hot_spot_x: 3,
            hot_spot_y: 4,
            pixels,
        }
    }

    #[test]
    fn encode_shape_produces_png_envelope() {
        let img = dummy_cursor(16, 16);
        let payload = encode_shape(&img).expect("encode_shape");
        let v: Value = serde_json::from_slice(&payload).expect("json");
        assert_eq!(v["type"], "cursor-shape");
        assert_eq!(v["hot_x"], 3);
        assert_eq!(v["hot_y"], 4);
        let b64 = v["png_b64"].as_str().expect("png_b64 string");
        assert!(!b64.is_empty(), "png_b64 should be non-empty");
        let png_bytes = STANDARD.decode(b64).expect("base64 decode");
        // PNG signature: 89 50 4E 47 0D 0A 1A 0A.
        assert_eq!(
            &png_bytes[0..8],
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
            "decoded base64 should start with the PNG signature"
        );
    }

    #[test]
    fn encode_shape_handles_32x32_synthetic() {
        // The plan suggests testing with a 32x32 cursor.
        let img = dummy_cursor(32, 32);
        let payload = encode_shape(&img).expect("encode_shape");
        let v: Value = serde_json::from_slice(&payload).expect("json");
        assert_eq!(v["type"], "cursor-shape");
        let b64 = v["png_b64"].as_str().expect("png_b64");
        let png_bytes = STANDARD.decode(b64).expect("base64");
        assert!(png_bytes.len() > 8);
    }

    /// PNG IHDR geometry: the width and height big-endian u32s that
    /// follow the 8-byte signature, the length and the `IHDR` tag.
    fn png_dimensions(png_bytes: &[u8]) -> (u32, u32) {
        let at = |offset: usize| {
            u32::from_be_bytes(
                png_bytes[offset..offset + 4]
                    .try_into()
                    .expect("four bytes"),
            )
        };
        (at(16), at(20))
    }

    #[test]
    fn oversized_shape_is_scaled_to_fit_with_its_hot_spot() {
        // 200 is the longest side, so both sides shrink by 96/200:
        // 200 -> 96 and 120 -> 57, and the hot spot moves with them.
        let img = dummy_cursor(200, 120);
        let fitted = fit_shape(&img).expect("fit_shape");
        assert_eq!((fitted.width, fitted.height), (96, 57));
        assert_eq!(
            fitted.pixels.len(),
            96 * 57 * 4,
            "scaled pixels should match the scaled geometry"
        );
        // (3, 4) in 200x120 is (1, 1) in 96x57.
        assert_eq!((fitted.hot_spot_x, fitted.hot_spot_y), (1, 1));
        assert!(
            shakenfist_spice_protocol::logging::warn_once_keys()
                .contains(&"web:cursor:shape_scaled"),
            "scaling a shape should register the warn_once key"
        );
    }

    #[test]
    fn shape_inside_the_bound_is_untouched() {
        let img = dummy_cursor(64, 64);
        let fitted = fit_shape(&img).expect("fit_shape");
        assert_eq!((fitted.width, fitted.height), (64, 64));
        assert_eq!((fitted.hot_spot_x, fitted.hot_spot_y), (3, 4));
        assert_eq!(
            fitted.pixels.as_ref(),
            img.pixels.as_slice(),
            "a shape inside the bound should pass its pixels through"
        );
    }

    #[test]
    fn shape_at_the_bound_is_borrowed_not_scaled() {
        // Exactly MAX_CURSOR_SIDE a side is inside the bound, so the
        // pixels are passed through rather than resampled. Scaling
        // here would produce the same pixels, so what the borrow
        // proves is that the shape took the untouched path at all:
        // resampling it would also log a shape as scaled that never
        // was. (The warn_once registry is process-wide and never
        // cleared, so a sibling test firing the key makes its absence
        // untestable here; the borrow is the observable that is not
        // order-dependent.)
        let img = dummy_cursor(MAX_CURSOR_SIDE, MAX_CURSOR_SIDE);
        let fitted = fit_shape(&img).expect("fit_shape");
        assert_eq!((fitted.width, fitted.height), (96, 96));
        assert_eq!((fitted.hot_spot_x, fitted.hot_spot_y), (3, 4));
        assert!(
            matches!(fitted.pixels, Cow::Borrowed(_)),
            "a shape at the bound should borrow its pixels, not resample them"
        );
    }

    #[test]
    fn zero_sized_shape_is_refused() {
        assert!(
            fit_shape(&dummy_cursor(0, 0)).is_err(),
            "a shape with no pixels should be refused"
        );
    }

    #[test]
    fn zero_width_shape_over_the_bound_is_refused() {
        // This is what the zero-side refusal is really protecting. A
        // zero width makes the pixel buffer empty, but the oversized
        // height still puts the shape on the scaling path, where the
        // width floors to 1 and the resampling loop indexes four
        // bytes out of an empty slice — a panic in the relay rather
        // than a dropped shape.
        assert!(
            fit_shape(&dummy_cursor(0, MAX_CURSOR_SIDE + 1)).is_err(),
            "a zero-width shape past the bound should be refused"
        );
    }

    #[test]
    fn long_thin_shape_keeps_a_side_of_at_least_one() {
        // 1 * 96 / 4000 rounds to zero, which would make a cursor
        // with no pixels at all and a PNG that will not encode.
        let img = dummy_cursor(1, 4000);
        let fitted = fit_shape(&img).expect("fit_shape");
        assert_eq!((fitted.width, fitted.height), (1, 96));
        assert_eq!(fitted.pixels.len(), 96 * 4);
        assert_eq!((fitted.hot_spot_x, fitted.hot_spot_y), (0, 0));
    }

    #[test]
    fn encode_shape_sends_the_scaled_geometry_and_hot_spot() {
        let payload = encode_shape(&dummy_cursor(200, 120)).expect("encode_shape");
        let v: Value = serde_json::from_slice(&payload).expect("json");
        // The envelope carries the scaled hot spot, not the guest's.
        assert_eq!(v["hot_x"], 1);
        assert_eq!(v["hot_y"], 1);
        let png_bytes = STANDARD
            .decode(v["png_b64"].as_str().expect("png_b64"))
            .expect("base64");
        assert_eq!(
            png_dimensions(&png_bytes),
            (96, 57),
            "the PNG on the wire should carry the scaled geometry"
        );
    }

    #[test]
    fn shape_shorter_than_its_geometry_is_refused() {
        let mut img = dummy_cursor(200, 120);
        img.pixels.truncate(16);
        assert!(
            fit_shape(&img).is_err(),
            "a shape with too few pixels to scale should be refused"
        );
    }

    #[test]
    fn encode_position_normalises_against_surface() {
        // 1920x1080 surface, cursor at (960, 540) should land
        // at (0.5, 0.5).
        let payload = encode_position(960, 540, 1920, 1080).expect("encode_position");
        let v: Value = serde_json::from_slice(&payload).expect("json");
        assert_eq!(v["type"], "cursor-pos");
        let x = v["x_norm"].as_f64().expect("x_norm number");
        let y = v["y_norm"].as_f64().expect("y_norm number");
        assert!((x - 0.5).abs() < 1e-3, "x_norm={}", x);
        assert!((y - 0.5).abs() < 1e-3, "y_norm={}", y);
    }

    #[test]
    fn encode_position_top_left_is_zero() {
        let payload = encode_position(0, 0, 1920, 1080).expect("encode_position");
        let v: Value = serde_json::from_slice(&payload).expect("json");
        assert_eq!(v["x_norm"], 0.0);
        assert_eq!(v["y_norm"], 0.0);
    }

    #[test]
    fn cursor_hide_envelope_round_trips() {
        let payload = serde_json::to_vec(&CursorMsg::Hide).expect("serialize");
        let v: Value = serde_json::from_slice(&payload).expect("json");
        assert_eq!(v["type"], "cursor-hide");
    }

    #[test]
    fn cursor_show_envelope_round_trips() {
        let payload = serde_json::to_vec(&CursorMsg::Show).expect("serialize");
        let v: Value = serde_json::from_slice(&payload).expect("json");
        assert_eq!(v["type"], "cursor-show");
    }
}
