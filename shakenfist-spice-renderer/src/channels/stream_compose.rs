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
    /// The stream's surface was never created, or has been destroyed,
    /// so there is nowhere to paint and no extent to bound the work by.
    NoSurface,
    /// The dest lies wholly outside its surface.
    OffSurface,
    /// The part of the dest on its surface is larger than any surface
    /// could hold, because the surface itself is.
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
            Self::NoSurface => 16,
            Self::OffSurface => 32,
        }
    }
}

impl fmt::Display for Unpainted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyDest => f.write_str("encloses no pixels"),
            Self::NoSurface => f.write_str("is on a surface the server never created"),
            Self::OffSurface => f.write_str("lies wholly outside its surface"),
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

/// Where a frame for `dest` may be painted on a surface of size
/// `surface` under `clip`: the visible rectangles, which [`compose`]
/// builds and nothing else, or why nothing may be painted at all.
/// `surface` is `None` for a surface the channel has not seen created.
///
/// A frame with no surface is refused, where a draw would have the
/// surface mirror auto-create one sized by its own extent: that extent
/// is the server-chosen dest, the one thing this function exists not
/// to trust. No supported server streams before the surface exists.
/// spice-server puts every stream on surface 0 (`marshall_stream_start`
/// in `dcc-send.cpp`), and `dcc_start`, GL scanout and the
/// streaming-agent channel each send `SURFACE_CREATE` before any
/// `STREAM_CREATE`; andris does the same.
///
/// The surface bounds the work, not only the picture. The server picks
/// the dest, and the wire's edges allow one four billion pixels wide;
/// scaling a 2x2 frame to fill even a 16384x4096 dest would build
/// 256 MiB of RGBA per frame for pixels no surface shows. Only the part
/// of the dest on its surface is ever composed, and that part must also
/// pass the cap every decoder sizes its output with.
pub(crate) fn visible_area(
    clip: &Clip,
    dest: Ltrb,
    surface: Option<(u32, u32)>,
) -> Result<Vec<Ltrb>, Unpainted> {
    size_of(dest).ok_or(Unpainted::EmptyDest)?;
    let (surface_w, surface_h) = surface.ok_or(Unpainted::NoSurface)?;
    let on_surface = (dest.0, dest.1, dest.2.min(surface_w), dest.3.min(surface_h));
    let (width, height) = size_of(on_surface).ok_or(Unpainted::OffSurface)?;
    limits::rgba_len(width as usize, height as usize).ok_or(Unpainted::DestTooLarge)?;
    match clip_area(clip, on_surface) {
        ClipArea::Whole => Ok(vec![on_surface]),
        ClipArea::Rects(rects) => Ok(rects),
        ClipArea::Nothing => Err(Unpainted::Hidden),
        ClipArea::TooComplex { sent } => Err(Unpainted::ClipTooComplex { sent }),
    }
}

/// One piece of a stream frame, with where it goes.
///
/// A frame wholly visible composes to a single tile. A clip that
/// covers part of the dest produces one tile per rectangle of its
/// union, which is how the draw path paints a clipped image too.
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

/// Whether `window` lies inside `dest`. Each window helper refuses one
/// that does not, so no caller can make it read past the frame or paint
/// outside the dest.
fn inside(window: Ltrb, dest: Ltrb) -> bool {
    window.0 >= dest.0 && window.1 >= dest.1 && window.2 <= dest.2 && window.3 <= dest.3
}

/// The part of a `from`-sized frame, scaled to fill `dest`, that
/// `window` covers, sampled straight from the frame.
///
/// Only the window is built: the dest may be far larger than anything
/// visible, so the frame scaled to the whole of it never exists.
///
/// Nearest neighbour, not interpolation: a scaled stream is already a
/// lossy picture of a desktop, the common case is no scaling at all
/// (handled by the caller without sampling), and with the column map
/// built once per window the inner loop is a copy per pixel, which
/// cannot become the reason a frame misses its deadline.
/// `image_scale_mode::NEAREST` is also what SPICE itself names for
/// images it expects a client to scale cheaply. `from` must enclose
/// pixels; [`compose`] has refused a frame that does not.
fn scale_window(rgba: &[u8], from: (u32, u32), dest: Ltrb, window: Ltrb) -> Option<Tile> {
    if !inside(window, dest) {
        return None;
    }
    let (src_w, src_h) = from;
    let (dest_w, dest_h) = size_of(dest)?;
    let (win_w, win_h) = size_of(window)?;
    let len = limits::rgba_len(win_w as usize, win_h as usize)?;
    // Sample the centre of the destination pixel, not its corner:
    // sampling corners shifts the picture half a pixel up and left,
    // which on a 2x upscale is a visible seam at the edges.
    let sample = |offset: u32, src: u32, dst: u32| -> usize {
        let at = (u64::from(offset) * 2 + 1) * u64::from(src) / (2 * u64::from(dst));
        (at as usize).min(src as usize - 1)
    };
    let columns: Vec<usize> = (window.0 - dest.0..window.2 - dest.0)
        .map(|x| sample(x, src_w, dest_w) * 4)
        .collect();
    let stride = (src_w as usize) * 4;
    let mut out = Vec::with_capacity(len);
    for y in window.1 - dest.1..window.3 - dest.1 {
        let start = sample(y, src_h, dest_h) * stride;
        let row = rgba.get(start..start + stride)?;
        for &column in &columns {
            out.extend_from_slice(&row[column..column + 4]);
        }
    }
    Some(Tile {
        left: window.0,
        top: window.1,
        width: win_w,
        height: win_h,
        rgba: out,
    })
}

/// Copy the part of a frame painted 1:1 into `dest` that `window`
/// covers.
fn sub_image(rgba: &[u8], dest: Ltrb, window: Ltrb) -> Option<Tile> {
    if !inside(window, dest) {
        return None;
    }
    let (win_w, win_h) = size_of(window)?;
    let stride = (size_of(dest)?.0 as usize) * 4;
    let x_off = (window.0 - dest.0) as usize;
    let y_off = (window.1 - dest.1) as usize;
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
/// and `visible` is what [`visible_area`] made of it: the rectangles
/// inside the dest to build, or `None` when nothing is visible.
///
/// The order is crop, flip, then scale each visible rectangle out of
/// the result: the padding is not picture and must go before the rows
/// are counted, and the clip is in surface coordinates, so it applies
/// to the frame at its final size and place.
///
/// Returns a tile per visible rectangle, leaving out any that is not
/// inside the dest or is past the image cap, so no caller can make this
/// read past the frame or allocate an absurd size. Returns an error
/// only for a frame too short for the dimensions it claims, or one with
/// no pixels at all, each of which is a decode failure and is counted
/// as one, whether or not it would have been painted.
pub(crate) fn compose(
    frame: DecodedFrame,
    stream_size: (u32, u32),
    dest: Ltrb,
    visible: Option<&[Ltrb]>,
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
    // that covers it costs nothing per frame.
    let (Some(visible), Some(dest_size)) = (visible, size_of(dest)) else {
        return Ok(Vec::new());
    };
    // A buffer longer than its own picture would shear every step
    // below, each of which indexes by stride.
    rgba.truncate(needed.unwrap_or(0));
    let (src_w, src_h) = crop_to(&mut rgba, (src_w, src_h), stream_size);

    if !top_down {
        flip_rows(&mut rgba, src_w, src_h);
    }
    if (src_w, src_h) != dest_size {
        return Ok(visible
            .iter()
            .filter_map(|&window| scale_window(&rgba, (src_w, src_h), dest, window))
            .collect());
    }
    if visible == [dest] {
        // The whole dest is visible at 1:1, so hand back the frame
        // itself rather than a copy of it. This is the overwhelmingly
        // common case, and the one where composing costs nothing.
        return Ok(vec![Tile {
            left: dest.0,
            top: dest.1,
            width: src_w,
            height: src_h,
            rgba,
        }]);
    }
    Ok(visible
        .iter()
        .filter_map(|&window| sub_image(&rgba, dest, window))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Take the decoder's word for the picture's size.
    const NO_DECLARED_SIZE: (u32, u32) = (0, 0);

    /// Compose a frame whose whole dest is visible.
    fn compose_whole(
        frame: DecodedFrame,
        stream_size: (u32, u32),
        dest: Ltrb,
        top_down: bool,
    ) -> Result<Vec<Tile>, VideoDecoderError> {
        compose(frame, stream_size, dest, Some(&[dest]), top_down)
    }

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
        let tiles = compose_whole(marked_frame(4, 4), NO_DECLARED_SIZE, (10, 20, 14, 24), true)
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
        let tiles = compose_whole(marked_frame(2, 2), NO_DECLARED_SIZE, (0, 0, 4, 4), true)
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
        let tiles = compose_whole(marked_frame(4, 4), NO_DECLARED_SIZE, (0, 0, 2, 2), true)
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
        let tiles = compose_whole(marked_frame(2, 4), NO_DECLARED_SIZE, (0, 0, 2, 4), false)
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
        let tiles = compose_whole(marked_frame(2, 4), NO_DECLARED_SIZE, (0, 0, 2, 4), true)
            .expect("compose");
        assert_eq!(pixel(&tiles[0], 0, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn macroblock_padding_is_cropped_rather_than_squashed() {
        // H.264 rounds the coded picture up to whole macroblocks, so a
        // 6x4 stream decodes as 8x4 (or wider). Scaling that into a
        // 6x4 dest would squash the picture by the padding's width;
        // the padding is not picture and comes off first.
        let tiles = compose_whole(marked_frame(8, 4), (6, 4), (0, 0, 6, 4), true).expect("compose");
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
        let tiles =
            compose_whole(marked_frame(4, 4), (100, 100), (0, 0, 4, 4), true).expect("compose");
        assert_eq!((tiles[0].width, tiles[0].height), (4, 4));
        assert_eq!(pixel(&tiles[0], 3, 3), [3, 3, 0, 255]);
    }

    #[test]
    fn padding_is_cropped_before_the_rows_are_flipped() {
        // Crop then flip: flipping first would count the padding rows
        // as picture and leave the flipped frame offset by them.
        let tiles =
            compose_whole(marked_frame(8, 4), (6, 3), (0, 0, 6, 3), false).expect("compose");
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

        // One that starts left of the dest is refused before its
        // offset into the frame is worked out.
        let tiles = compose(
            marked_frame(4, 4),
            NO_DECLARED_SIZE,
            (10, 20, 14, 24),
            Some(&[(8, 20, 12, 24), (10, 20, 11, 21)]),
            true,
        )
        .expect("compose");
        assert_eq!(tiles.len(), 1);
        assert_eq!((tiles[0].left, tiles[0].top), (10, 20));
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
            let tiles =
                compose_whole(marked_frame(4, 4), NO_DECLARED_SIZE, dest, true).expect("compose");
            assert!(tiles.is_empty(), "{dest:?} encloses no pixels");
        }
    }

    #[test]
    fn a_window_past_the_image_cap_is_refused_not_allocated() {
        // `visible_area` never asks for one, since it bounds the
        // window by the surface; this keeps a caller that passes the
        // dest itself from allocating tens of gigabytes. Cheapest
        // violation first, so a mutant that drops the cap fails here
        // rather than trying to allocate 64 GiB.
        for dest in [
            (0, 0, 20_000, 4),
            (0, 0, 16_384, 16_384),
            (0, 0, u32::MAX, 4),
        ] {
            let tiles =
                compose_whole(marked_frame(4, 4), NO_DECLARED_SIZE, dest, true).expect("compose");
            assert!(
                tiles.is_empty(),
                "{dest:?} is past the shared image cap and must be refused, \
                 not allocated"
            );
        }
    }

    #[test]
    fn only_the_visible_part_of_a_scaled_frame_is_built() {
        // A 2x2 frame in a dest far larger than anything visible: the
        // tiles are the windows asked for, sampled as the frame scaled
        // to the whole dest would have them, and nothing else is built.
        let dest = (0, 0, 16_384, 4_096);
        let tiles = compose(
            marked_frame(2, 2),
            NO_DECLARED_SIZE,
            dest,
            Some(&[(0, 0, 4, 4), (16_380, 4_092, 16_384, 4_096)]),
            true,
        )
        .expect("compose");
        assert_eq!(tiles.len(), 2);
        assert_eq!((tiles[0].width, tiles[0].height), (4, 4));
        assert_eq!(tiles[0].rgba.len(), 4 * 4 * 4);
        assert_eq!(pixel(&tiles[0], 3, 3), [0, 0, 0, 255]);
        assert_eq!((tiles[1].left, tiles[1].top), (16_380, 4_092));
        assert_eq!(
            pixel(&tiles[1], 0, 0),
            [1, 1, 0, 255],
            "the dest's far corner samples the source's far corner"
        );
    }

    #[test]
    fn a_window_outside_a_scaled_dest_is_dropped_rather_than_sampled() {
        // Sampling clamps to the frame's edge, so without the check a
        // window past the dest would be painted with the edge pixels.
        let tiles = compose(
            marked_frame(2, 2),
            NO_DECLARED_SIZE,
            (4, 4, 8, 8),
            Some(&[(8, 4, 12, 8), (2, 4, 6, 8), (4, 4, 6, 6)]),
            true,
        )
        .expect("compose");
        assert_eq!(tiles.len(), 1);
        assert_eq!((tiles[0].left, tiles[0].top), (4, 4));
    }

    #[test]
    fn a_frame_shorter_than_its_dimensions_is_a_decode_failure() {
        let frame = DecodedFrame {
            rgba: vec![0; 4 * 4 * 4 - 1],
            width: 4,
            height: 4,
        };
        let err =
            compose_whole(frame, NO_DECLARED_SIZE, (0, 0, 4, 4), true).expect_err("short frame");
        assert!(matches!(err, VideoDecoderError::Decode(_)));
    }

    #[test]
    fn a_picture_with_no_pixels_is_a_decode_failure() {
        let frame = DecodedFrame {
            rgba: Vec::new(),
            width: 0,
            height: 0,
        };
        let err =
            compose_whole(frame, NO_DECLARED_SIZE, (0, 0, 4, 4), true).expect_err("empty picture");
        assert!(matches!(err, VideoDecoderError::Decode(_)));
    }

    #[test]
    fn a_frame_longer_than_its_dimensions_keeps_its_own_rows() {
        // H.264 rounds up to a macroblock boundary, so a decoder may
        // hand back more bytes than the picture needs. Indexing by
        // stride through the slack would shear the picture.
        let mut frame = marked_frame(4, 4);
        frame.rgba.extend_from_slice(&[9; 64]);
        let tiles = compose_whole(frame, NO_DECLARED_SIZE, (0, 0, 4, 4), true).expect("compose");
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
        let surface = Some((1024, 768));
        assert_eq!(visible_area(&Clip::none(), dest, surface), Ok(vec![dest]));
        assert_eq!(
            visible_area(&Clip::rects(vec![rect((0, 0, 8, 8))]), dest, surface),
            Ok(vec![(0, 0, 8, 8)])
        );
        assert_eq!(
            visible_area(&Clip::none(), (10, 10, 10, 20), surface),
            Err(Unpainted::EmptyDest)
        );
        assert_eq!(
            visible_area(&Clip::none(), dest, None),
            Err(Unpainted::NoSurface)
        );
        assert_eq!(
            visible_area(&Clip::none(), (1024, 0, 1100, 64), surface),
            Err(Unpainted::OffSurface)
        );
        assert_eq!(
            visible_area(&Clip::none(), (0, 768, 64, 800), surface),
            Err(Unpainted::OffSurface)
        );
        assert_eq!(
            visible_area(&Clip::none(), (0, 0, 20_000, 4), Some((20_000, 4))),
            Err(Unpainted::DestTooLarge)
        );
        assert_eq!(
            visible_area(
                &Clip::rects(vec![rect((100, 100, 120, 120))]),
                dest,
                surface
            ),
            Err(Unpainted::Hidden)
        );
        let diagonal: Vec<Rect> = (0..=MAX_CLIP_RECTS as i32)
            .map(|i| rect((i, i, i + 1, i + 1)))
            .collect();
        assert_eq!(
            visible_area(
                &Clip::rects(diagonal),
                (0, 0, 4096, 4096),
                Some((4096, 4096))
            ),
            Err(Unpainted::ClipTooComplex {
                sent: MAX_CLIP_RECTS + 1
            })
        );
    }

    #[test]
    fn visible_area_is_bounded_by_the_surface_not_the_dest() {
        use shakenfist_spice_protocol::messages::Rect;

        // The shape the bound exists for: a dest the server made far
        // larger than its surface. Only the part on the surface is
        // ever built, however small the frame being scaled into it.
        let surface = Some((1920, 1080));
        assert_eq!(
            visible_area(&Clip::none(), (0, 0, u32::MAX, u32::MAX), surface),
            Ok(vec![(0, 0, 1920, 1080)])
        );
        assert_eq!(
            visible_area(&Clip::none(), (1900, 1000, 16_384, 4_096), surface),
            Ok(vec![(1900, 1000, 1920, 1080)])
        );
        // A clip is reduced within the surface too, so a rectangle
        // reaching past its edge is cut at it.
        let past_the_edge = Clip::rects(vec![Rect {
            left: 1800,
            top: 0,
            right: 4000,
            bottom: 8,
        }]);
        assert_eq!(
            visible_area(&past_the_edge, (0, 0, 16_384, 4_096), surface),
            Ok(vec![(1800, 0, 1920, 8)])
        );
    }
}
