//! Turning a decoded stream frame into the pixels that may be
//! painted.
//!
//! A SPICE video stream carries three instructions ryll used to
//! ignore (#543), all of them in the messages that create and clip
//! the stream rather than in the frames themselves:
//!
//! * **Scaling.** `STREAM_CREATE` gives the encoded size and a dest
//!   rectangle, and they need not match: the server scales a region
//!   down to save bandwidth and expects the client to scale it back
//!   up. Painting the frame at its encoded size filled the top-left
//!   corner of the dest and left the rest stale, or — once the crop
//!   went in — threw away everything outside it.
//! * **The clip.** `STREAM_CREATE` carries a clip, and `STREAM_CLIP`
//!   replaces it as windows move. A stream under an overlapping
//!   window paints only where the clip allows; ignoring it painted
//!   the stream over the window on top of it.
//! * **`TOP_DOWN`.** Without the flag the stream's rows arrive
//!   bottom-up and must be flipped. spice-server and andris both set
//!   it, so nothing in this ecosystem exercises the other path, which
//!   is exactly why it is worth having: the first server that does
//!   will not have to be debugged through an upside-down desktop.
//!
//! [`visible_area`] says where a frame may be painted, or why it may
//! not be painted anywhere, and [`compose`] does the pixel work for all
//! three and hands back the pieces to paint. The clip itself is reduced
//! by [`crate::display::clip::clip_area`], which the draw path has used
//! since clips were honoured there: a stream's clip is the same clip
//! with the same rules.

use std::fmt;

use shakenfist_spice_compression::limits;
use shakenfist_spice_compression::video::{DecodedFrame, VideoDecoderError};
use shakenfist_spice_protocol::messages::Clip;

use crate::display::clip::{clip_area, ClipArea, Ltrb, MAX_CLIP_RECTS};

/// Why a decoded stream frame paints nothing.
///
/// Every one of these is counted in `frames_dropped_empty_dest`, the
/// "decoded but not painted" counter; this is what the log line says
/// to tell them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unpainted {
    /// The dest encloses no pixels.
    EmptyDest,
    /// The dest is larger than any surface could hold.
    DestTooLarge,
    /// The clip and the dest do not meet.
    Hidden,
    /// The clip needs more than [`MAX_CLIP_RECTS`] rectangles once
    /// merged, so what it leaves visible is unknown and nothing is
    /// painted. `sent` is how many rectangles the server listed.
    ClipTooComplex { sent: usize },
}

impl Unpainted {
    /// The reasons a new clip can change.
    pub(crate) const BY_CLIP: u8 = Self::Hidden.bit() | Self::ClipTooComplex { sent: 0 }.bit();

    /// A bit of its own per reason, so a stream can remember which it
    /// has already warned about.
    pub(crate) const fn bit(self) -> u8 {
        match self {
            Self::EmptyDest => 1,
            Self::DestTooLarge => 2,
            Self::Hidden => 4,
            Self::ClipTooComplex { .. } => 8,
        }
    }
}

impl fmt::Display for Unpainted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyDest => f.write_str("encloses no pixels"),
            Self::DestTooLarge => f.write_str("is larger than any surface can hold"),
            Self::Hidden => f.write_str("is wholly outside the stream's clip"),
            Self::ClipTooComplex { sent } => write!(
                f,
                "has a clip of {sent} rectangles that needs more than \
                 {MAX_CLIP_RECTS} once merged, so what it leaves visible is unknown"
            ),
        }
    }
}

/// The size of a dest a frame can be painted into, or why it cannot.
///
/// The cap is the one every decoder sizes its output with. Scaling to
/// a dest past it would allocate the absurd size before anyone
/// noticed: the wire's edges allow a dest four billion pixels wide,
/// which is 64 GiB of RGBA.
fn paintable_size(dest: Ltrb) -> Result<(u32, u32), Unpainted> {
    let (width, height) = size_of(dest).ok_or(Unpainted::EmptyDest)?;
    limits::rgba_len(width as usize, height as usize).ok_or(Unpainted::DestTooLarge)?;
    Ok((width, height))
}

/// Where a frame for `dest` may be painted under `clip`: the visible
/// rectangles as [`compose`] takes them, an empty list meaning the
/// whole dest, or why nothing may be painted at all.
pub(crate) fn visible_area(clip: &Clip, dest: Ltrb) -> Result<Vec<Ltrb>, Unpainted> {
    paintable_size(dest)?;
    match clip_area(clip, dest) {
        ClipArea::Whole => Ok(Vec::new()),
        ClipArea::Rects(rects) => Ok(rects),
        ClipArea::Nothing => Err(Unpainted::Hidden),
        ClipArea::TooComplex { sent } => Err(Unpainted::ClipTooComplex { sent }),
    }
}

/// One piece of a stream frame, with where it goes.
///
/// A frame with no clip, or one whose clip covers its dest entirely,
/// composes to a single tile. A clip that covers part of the dest
/// produces one tile per rectangle of its union, which is how the
/// draw path paints a clipped image too.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Tile {
    /// Where the tile's left edge sits on the surface.
    pub(crate) left: u32,
    /// Where the tile's top edge sits on the surface.
    pub(crate) top: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// `width * height * 4` bytes of RGBA.
    pub(crate) rgba: Vec<u8>,
}

/// Width and height of an `(left, top, right, bottom)` rectangle, or
/// `None` when it encloses no pixels.
fn size_of(rect: Ltrb) -> Option<(u32, u32)> {
    let (left, top, right, bottom) = rect;
    let width = right.checked_sub(left)?;
    let height = bottom.checked_sub(top)?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// Crop a frame to `to`, moving each kept row down to the narrower
/// stride.
///
/// What this is for: a decoder may hand back a picture larger than the
/// stream declared, because H.264 dimensions round up to whole
/// macroblocks. That surplus is padding, not picture. Scaling it into
/// the dest would squash the real pixels by the padding's width, so it
/// comes off first — and narrowing the reported width without moving
/// the rows would paint the frame sheared.
///
/// `to` is clamped to the frame's own size, so a declared size larger
/// than the picture (or zero, from a server that does not fill the
/// field) keeps what there is.
fn crop_to(rgba: &mut Vec<u8>, from: (u32, u32), to: (u32, u32)) -> (u32, u32) {
    let (src_w, src_h) = from;
    let keep_w = if to.0 == 0 { src_w } else { to.0.min(src_w) };
    let keep_h = if to.1 == 0 { src_h } else { to.1.min(src_h) };
    if (keep_w, keep_h) == (src_w, src_h) {
        return (src_w, src_h);
    }
    let src_stride = (src_w as usize) * 4;
    let row_bytes = (keep_w as usize) * 4;
    if keep_w < src_w {
        // Row y moves from y * src_stride down to y * row_bytes, which
        // is never later, so a forward pass never overwrites a row it
        // has yet to move.
        for y in 1..keep_h as usize {
            let src = y * src_stride;
            rgba.copy_within(src..src + row_bytes, y * row_bytes);
        }
    }
    rgba.truncate(row_bytes * keep_h as usize);
    (keep_w, keep_h)
}

/// Flip a frame's rows, for a stream that is not `TOP_DOWN`.
fn flip_rows(rgba: &mut [u8], width: u32, height: u32) {
    let stride = (width as usize) * 4;
    if stride == 0 {
        return;
    }
    for y in 0..(height as usize) / 2 {
        // `split_at_mut` at the end of row y gives the row itself in
        // the first half and every later row in the second, which is
        // what lets two rows be held mutably at once.
        let (head, tail) = rgba.split_at_mut((y + 1) * stride);
        let top_row = &mut head[y * stride..];
        let bottom = (height as usize - 1 - y) * stride - (y + 1) * stride;
        top_row.swap_with_slice(&mut tail[bottom..bottom + stride]);
    }
}

/// Resize `rgba` from `from` to `to` by nearest-neighbour sampling.
///
/// Nearest neighbour, not interpolation: a scaled stream is already a
/// lossy picture of a desktop, the common case is no scaling at all
/// (handled by the caller without touching a pixel), and a sampler
/// with no multiplies in its inner loop is one that cannot become the
/// reason a frame misses its deadline. `image_scale_mode::NEAREST` is
/// also what SPICE itself names for images it expects a client to
/// scale cheaply.
fn scale_nearest(rgba: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    let (src_w, src_h) = from;
    let (dst_w, dst_h) = to;
    let src_stride = (src_w as usize) * 4;
    let mut out = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    for y in 0..dst_h as usize {
        // Sample the centre of the destination pixel, not its corner:
        // sampling corners shifts the picture half a pixel up and
        // left, which on a 2x upscale is a visible seam at the edges.
        let src_y = (((y as u64) * 2 + 1) * u64::from(src_h) / (2 * u64::from(dst_h))) as usize;
        let src_y = src_y.min(src_h as usize - 1);
        for x in 0..dst_w as usize {
            let src_x = (((x as u64) * 2 + 1) * u64::from(src_w) / (2 * u64::from(dst_w))) as usize;
            let src_x = src_x.min(src_w as usize - 1);
            let src = src_y * src_stride + src_x * 4;
            let dst = (y * dst_w as usize + x) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    out
}

/// Copy the part of a `width`-wide RGBA buffer that `window` covers,
/// where the buffer's top-left corner sits at `origin`.
fn sub_image(rgba: &[u8], width: u32, origin: (u32, u32), window: Ltrb) -> Option<Tile> {
    let (win_w, win_h) = size_of(window)?;
    let stride = (width as usize) * 4;
    let x_off = window.0.checked_sub(origin.0)? as usize;
    let y_off = window.1.checked_sub(origin.1)? as usize;
    let row_bytes = (win_w as usize) * 4;
    let mut out = Vec::with_capacity(row_bytes * win_h as usize);
    for y in 0..win_h as usize {
        let start = (y_off + y) * stride + x_off * 4;
        out.extend_from_slice(rgba.get(start..start + row_bytes)?);
    }
    Some(Tile {
        left: window.0,
        top: window.1,
        width: win_w,
        height: win_h,
        rgba: out,
    })
}

/// Compose a decoded stream frame into the tiles that may be painted.
///
/// `frame` is the decoder's output. `stream_size` is the size the
/// message declared for the picture inside it: `STREAM_DATA_SIZED`'s
/// own, or `STREAM_CREATE`'s for a plain `STREAM_DATA` — pass `(0, 0)`
/// to take the decoder's word for it. `dest` is where the frame goes,
/// and `clip` is what [`visible_area`] made of it: that dest's visible
/// rectangles, with an empty slice meaning the whole dest exactly as a
/// draw's event carries it, or `None` when nothing is visible.
///
/// The order is crop, flip, scale, slice: the padding is not picture
/// and must go before the rows are counted, and the clip is in surface
/// coordinates, so it can only be applied once the pixels are at their
/// final size and place.
///
/// Returns an empty list when there is nothing to paint: no clip, a
/// dest that encloses no pixels, or one no surface could hold — the
/// latter two are what [`visible_area`] reports, checked again so no
/// caller can make this allocate for them. Returns an error only for a
/// frame too short for the dimensions it claims, or one with no pixels
/// at all, each of which is a decode failure and is counted as one,
/// whether or not it would have been painted.
pub(crate) fn compose(
    frame: DecodedFrame,
    stream_size: (u32, u32),
    dest: Ltrb,
    clip: Option<&[Ltrb]>,
    top_down: bool,
) -> Result<Vec<Tile>, VideoDecoderError> {
    let DecodedFrame {
        mut rgba,
        width: src_w,
        height: src_h,
    } = frame;
    let needed = (src_w as usize)
        .checked_mul(src_h as usize)
        .and_then(|pixels| pixels.checked_mul(4));
    if !matches!(needed, Some(n) if n <= rgba.len()) {
        return Err(VideoDecoderError::Decode(format!(
            "{src_w}x{src_h} frame carries only {} bytes of pixels",
            rgba.len()
        )));
    }
    if src_w == 0 || src_h == 0 {
        // Nothing downstream can use a picture with no pixels, and the
        // sampler below would index a row that does not exist. A
        // decoder that hands one back has failed, whatever it
        // returned.
        return Err(VideoDecoderError::Decode(format!(
            "decoder produced a {src_w}x{src_h} picture"
        )));
    }
    // Checked after the frame, so a short one still counts as a decode
    // failure, and before any pixel moves, so a stream under a window
    // that covers it costs no scale per frame.
    let (Some(clip), Ok((dest_w, dest_h))) = (clip, paintable_size(dest)) else {
        return Ok(Vec::new());
    };
    // A buffer longer than its own picture would shear every step
    // below, each of which indexes by stride.
    rgba.truncate(needed.unwrap_or(0));
    let (src_w, src_h) = crop_to(&mut rgba, (src_w, src_h), stream_size);

    if !top_down {
        flip_rows(&mut rgba, src_w, src_h);
    }
    let scaled = if (src_w, src_h) == (dest_w, dest_h) {
        rgba
    } else {
        scale_nearest(&rgba, (src_w, src_h), (dest_w, dest_h))
    };

    if clip.is_empty() {
        // The whole dest is visible, so hand back the scaled frame
        // itself rather than a copy of it. This is the overwhelmingly
        // common case, and the one where composing costs nothing.
        return Ok(vec![Tile {
            left: dest.0,
            top: dest.1,
            width: dest_w,
            height: dest_h,
            rgba: scaled,
        }]);
    }

    // `clip_area`'s rectangles are disjoint and inside the dest, so
    // the slices together copy at most the frame once, and each stays
    // inside it. `sub_image` still checks, because a caller that
    // passed rectangles from somewhere else must not be able to read
    // past the buffer.
    Ok(clip
        .iter()
        .filter_map(|&window| sub_image(&scaled, dest_w, (dest.0, dest.1), window))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Take the decoder's word for the picture's size.
    const NO_DECLARED_SIZE: (u32, u32) = (0, 0);
    /// No clip: the whole dest is visible.
    const UNCLIPPED: Option<&[Ltrb]> = Some(&[]);

    /// A frame whose every pixel encodes its own position, so a
    /// scale, a flip or an offset is visible in the bytes.
    fn marked_frame(width: u32, height: u32) -> DecodedFrame {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[x as u8, y as u8, 0, 255]);
            }
        }
        DecodedFrame {
            rgba,
            width,
            height,
        }
    }

    fn pixel(tile: &Tile, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * tile.width + x) * 4) as usize;
        [
            tile.rgba[i],
            tile.rgba[i + 1],
            tile.rgba[i + 2],
            tile.rgba[i + 3],
        ]
    }

    #[test]
    fn a_frame_the_size_of_its_dest_is_passed_straight_through() {
        let tiles = compose(
            marked_frame(4, 4),
            NO_DECLARED_SIZE,
            (10, 20, 14, 24),
            UNCLIPPED,
            true,
        )
        .expect("compose");
        assert_eq!(tiles.len(), 1);
        assert_eq!((tiles[0].left, tiles[0].top), (10, 20));
        assert_eq!((tiles[0].width, tiles[0].height), (4, 4));
        assert_eq!(pixel(&tiles[0], 3, 2), [3, 2, 0, 255]);
    }

    #[test]
    fn a_smaller_frame_is_scaled_up_to_fill_its_dest() {
        // The failure this fixes: a 2x2 stream in a 4x4 dest used to
        // paint the top-left 2x2 and leave the rest of the region
        // showing whatever was under it.
        let tiles = compose(
            marked_frame(2, 2),
            NO_DECLARED_SIZE,
            (0, 0, 4, 4),
            UNCLIPPED,
            true,
        )
        .expect("compose");
        assert_eq!((tiles[0].width, tiles[0].height), (4, 4));
        assert_eq!(pixel(&tiles[0], 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&tiles[0], 1, 1), [0, 0, 0, 255]);
        assert_eq!(
            pixel(&tiles[0], 3, 3),
            [1, 1, 0, 255],
            "the bottom-right quarter must come from the source's \
             bottom-right pixel"
        );
    }

    #[test]
    fn a_larger_frame_is_scaled_down_rather_than_cropped() {
        let tiles = compose(
            marked_frame(4, 4),
            NO_DECLARED_SIZE,
            (0, 0, 2, 2),
            UNCLIPPED,
            true,
        )
        .expect("compose");
        assert_eq!((tiles[0].width, tiles[0].height), (2, 2));
        assert_eq!(
            pixel(&tiles[0], 1, 1),
            [3, 3, 0, 255],
            "the second destination pixel samples the source's second \
             half, not its second pixel"
        );
    }

    #[test]
    fn a_bottom_up_stream_is_flipped() {
        let tiles = compose(
            marked_frame(2, 4),
            NO_DECLARED_SIZE,
            (0, 0, 2, 4),
            UNCLIPPED,
            false,
        )
        .expect("compose");
        assert_eq!(
            pixel(&tiles[0], 0, 0),
            [0, 3, 0, 255],
            "the top row of the picture is the last row on the wire"
        );
        assert_eq!(pixel(&tiles[0], 0, 3), [0, 0, 0, 255]);
    }

    #[test]
    fn a_top_down_stream_is_not_flipped() {
        let tiles = compose(
            marked_frame(2, 4),
            NO_DECLARED_SIZE,
            (0, 0, 2, 4),
            UNCLIPPED,
            true,
        )
        .expect("compose");
        assert_eq!(pixel(&tiles[0], 0, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn macroblock_padding_is_cropped_rather_than_squashed() {
        // H.264 rounds the coded picture up to whole macroblocks, so a
        // 6x4 stream decodes as 8x4 (or wider). Scaling that into a
        // 6x4 dest would squash the picture by the padding's width;
        // the padding is not picture and comes off first.
        let tiles =
            compose(marked_frame(8, 4), (6, 4), (0, 0, 6, 4), UNCLIPPED, true).expect("compose");
        assert_eq!((tiles[0].width, tiles[0].height), (6, 4));
        assert_eq!(
            pixel(&tiles[0], 5, 3),
            [5, 3, 0, 255],
            "the last painted pixel is the picture's, at 1:1"
        );
    }

    #[test]
    fn a_declared_size_larger_than_the_picture_keeps_what_there_is() {
        // A server that declares more than it sends must not make the
        // crop read rows that do not exist.
        let tiles = compose(
            marked_frame(4, 4),
            (100, 100),
            (0, 0, 4, 4),
            UNCLIPPED,
            true,
        )
        .expect("compose");
        assert_eq!((tiles[0].width, tiles[0].height), (4, 4));
        assert_eq!(pixel(&tiles[0], 3, 3), [3, 3, 0, 255]);
    }

    #[test]
    fn padding_is_cropped_before_the_rows_are_flipped() {
        // Crop then flip: flipping first would count the padding rows
        // as picture and leave the flipped frame offset by them.
        let tiles =
            compose(marked_frame(8, 4), (6, 3), (0, 0, 6, 3), UNCLIPPED, false).expect("compose");
        assert_eq!((tiles[0].width, tiles[0].height), (6, 3));
        assert_eq!(
            pixel(&tiles[0], 0, 0),
            [0, 2, 0, 255],
            "the top row is the last row of the cropped picture"
        );
    }

    #[test]
    fn a_clip_cuts_the_frame_down_to_what_it_allows() {
        // The failure this fixes: the stream painted its whole dest,
        // over the window the clip was describing.
        let tiles = compose(
            marked_frame(4, 4),
            NO_DECLARED_SIZE,
            (0, 0, 4, 4),
            Some(&[(2, 0, 4, 2)]),
            true,
        )
        .expect("compose");
        assert_eq!(tiles.len(), 1);
        assert_eq!((tiles[0].left, tiles[0].top), (2, 0));
        assert_eq!((tiles[0].width, tiles[0].height), (2, 2));
        assert_eq!(
            pixel(&tiles[0], 0, 0),
            [2, 0, 0, 255],
            "the tile's first pixel is the dest's third column"
        );
    }

    #[test]
    fn a_clip_of_several_rectangles_paints_each_of_them() {
        let tiles = compose(
            marked_frame(4, 4),
            NO_DECLARED_SIZE,
            (0, 0, 4, 4),
            Some(&[(0, 0, 1, 1), (3, 3, 4, 4)]),
            true,
        )
        .expect("compose");
        assert_eq!(tiles.len(), 2);
        assert_eq!(pixel(&tiles[0], 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&tiles[1], 0, 0), [3, 3, 0, 255]);
    }

    #[test]
    fn a_clip_is_sliced_out_of_the_scaled_frame_not_the_decoded_one() {
        // A 2x2 stream in a 4x4 dest, clipped to the dest's
        // bottom-right quarter: the tile has to come from the scaled
        // picture, so it is the source's bottom-right pixel enlarged,
        // not the source's own bottom-right 2x2 (which is the whole
        // picture).
        let tiles = compose(
            marked_frame(2, 2),
            NO_DECLARED_SIZE,
            (0, 0, 4, 4),
            Some(&[(2, 2, 4, 4)]),
            true,
        )
        .expect("compose");
        assert_eq!((tiles[0].width, tiles[0].height), (2, 2));
        for (x, y) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            assert_eq!(pixel(&tiles[0], x, y), [1, 1, 0, 255]);
        }
    }

    #[test]
    fn a_rectangle_outside_the_frame_is_dropped_rather_than_read() {
        // `clip_area` never produces one, which is why this is the
        // check that keeps that a property of `clip_area` rather than
        // a property of every caller.
        let tiles = compose(
            marked_frame(4, 4),
            NO_DECLARED_SIZE,
            (0, 0, 4, 4),
            Some(&[(100, 100, 104, 104), (0, 0, 1, 1)]),
            true,
        )
        .expect("compose");
        assert_eq!(tiles.len(), 1);
        assert_eq!((tiles[0].left, tiles[0].top), (0, 0));
    }

    #[test]
    fn a_clip_rectangle_enclosing_nothing_produces_no_tile() {
        // `clip_area` never produces one, so this is what keeps a
        // zero-width rectangle from becoming a zero-width image event
        // if anything ever does.
        let tiles = compose(
            marked_frame(4, 4),
            NO_DECLARED_SIZE,
            (0, 0, 4, 4),
            Some(&[(1, 1, 1, 3), (2, 2, 4, 4)]),
            true,
        )
        .expect("compose");
        assert_eq!(tiles.len(), 1);
        assert_eq!((tiles[0].left, tiles[0].top), (2, 2));
    }

    #[test]
    fn a_dest_enclosing_no_pixels_paints_nothing() {
        for dest in [(10, 10, 10, 20), (10, 10, 20, 10), (20, 20, 10, 10)] {
            let tiles = compose(marked_frame(4, 4), NO_DECLARED_SIZE, dest, UNCLIPPED, true)
                .expect("compose");
            assert!(tiles.is_empty(), "{dest:?} encloses no pixels");
        }
    }

    #[test]
    fn a_dest_no_surface_could_hold_paints_nothing() {
        // Scaling to it would allocate tens of gigabytes before
        // anything noticed the number was absurd.
        // Cheapest violation first, so a mutant that drops the cap
        // fails this test rather than trying to allocate 64 GiB.
        for dest in [
            (0, 0, 20_000, 4),
            (0, 0, 16_384, 16_384),
            (0, 0, u32::MAX, 4),
        ] {
            let tiles = compose(marked_frame(4, 4), NO_DECLARED_SIZE, dest, UNCLIPPED, true)
                .expect("compose");
            assert!(
                tiles.is_empty(),
                "{dest:?} is past the shared image cap and must be refused, \
                 not allocated"
            );
        }
    }

    #[test]
    fn a_frame_shorter_than_its_dimensions_is_a_decode_failure() {
        let frame = DecodedFrame {
            rgba: vec![0; 4 * 4 * 4 - 1],
            width: 4,
            height: 4,
        };
        let err = compose(frame, NO_DECLARED_SIZE, (0, 0, 4, 4), UNCLIPPED, true)
            .expect_err("short frame");
        assert!(matches!(err, VideoDecoderError::Decode(_)));
    }

    #[test]
    fn a_picture_with_no_pixels_is_a_decode_failure() {
        let frame = DecodedFrame {
            rgba: Vec::new(),
            width: 0,
            height: 0,
        };
        let err = compose(frame, NO_DECLARED_SIZE, (0, 0, 4, 4), UNCLIPPED, true)
            .expect_err("empty picture");
        assert!(matches!(err, VideoDecoderError::Decode(_)));
    }

    #[test]
    fn a_frame_longer_than_its_dimensions_keeps_its_own_rows() {
        // H.264 rounds up to a macroblock boundary, so a decoder may
        // hand back more bytes than the picture needs. Indexing by
        // stride through the slack would shear the picture.
        let mut frame = marked_frame(4, 4);
        frame.rgba.extend_from_slice(&[9; 64]);
        let tiles =
            compose(frame, NO_DECLARED_SIZE, (0, 0, 4, 4), UNCLIPPED, true).expect("compose");
        assert_eq!(tiles[0].rgba.len(), 4 * 4 * 4);
        assert_eq!(pixel(&tiles[0], 3, 3), [3, 3, 0, 255]);
    }

    #[test]
    fn a_frame_with_nothing_visible_is_checked_but_not_painted() {
        let tiles = compose(
            marked_frame(4, 4),
            NO_DECLARED_SIZE,
            (0, 0, 4, 4),
            None,
            true,
        )
        .expect("compose");
        assert!(tiles.is_empty());
        let short = DecodedFrame {
            rgba: vec![0; 2 * 2 * 4 - 1],
            width: 2,
            height: 2,
        };
        assert!(
            compose(short, NO_DECLARED_SIZE, (0, 0, 4, 4), None, true).is_err(),
            "a short frame is a decode failure whether or not any of it shows"
        );
    }

    #[test]
    fn visible_area_says_why_nothing_may_be_painted() {
        use shakenfist_spice_protocol::messages::Rect;

        fn rect((left, top, right, bottom): (i32, i32, i32, i32)) -> Rect {
            Rect {
                left,
                top,
                right,
                bottom,
            }
        }
        let dest = (0, 0, 64, 64);
        assert_eq!(visible_area(&Clip::none(), dest), Ok(Vec::new()));
        assert_eq!(
            visible_area(&Clip::rects(vec![rect((0, 0, 8, 8))]), dest),
            Ok(vec![(0, 0, 8, 8)])
        );
        assert_eq!(
            visible_area(&Clip::none(), (10, 10, 10, 20)),
            Err(Unpainted::EmptyDest)
        );
        assert_eq!(
            visible_area(&Clip::none(), (0, 0, 20_000, 4)),
            Err(Unpainted::DestTooLarge)
        );
        assert_eq!(
            visible_area(&Clip::rects(vec![rect((100, 100, 120, 120))]), dest),
            Err(Unpainted::Hidden)
        );
        let diagonal: Vec<Rect> = (0..=MAX_CLIP_RECTS as i32)
            .map(|i| rect((i, i, i + 1, i + 1)))
            .collect();
        assert_eq!(
            visible_area(&Clip::rects(diagonal), (0, 0, 4096, 4096)),
            Err(Unpainted::ClipTooComplex {
                sent: MAX_CLIP_RECTS + 1
            })
        );
    }
}
