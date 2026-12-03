/// Display surface: pixel substrate for SPICE draw operations.
///
/// Holds an RGBA pixel buffer plus a dirty flag and a damage region.
/// Consumers (the GUI texture cache, the H.264 encoder and WebRTC
/// pipeline) wrap this and bind their own representation; the dirty
/// flag says whether anything changed, the damage region says where.
/// No rendering-framework imports live here — the wrapper that turns
/// these pixels into a GUI texture lives in `display_gui.rs`
/// alongside the rest of the GUI plumbing.
use tracing::warn;

use super::damage::{DamageRect, DamageRegion};

/// Maximum surface side length. Server-supplied or auto-computed
/// dimensions larger than this are clamped.
///
/// This is the shared per-side decode limit, so a surface is never
/// smaller than the largest image that can be drawn onto it. Surfaces
/// clamp to it rather than refusing, which is why it keeps its own name.
/// The per-side limit alone still admits 16384 x 16384, which is 1 GiB
/// of RGBA, so [`DisplaySurface::clamped_size`] also applies the shared
/// pixel cap, `limits::MAX_IMAGE_PIXELS`.
pub const MAX_SURFACE_DIMENSION: u32 = shakenfist_spice_compression::limits::MAX_IMAGE_DIMENSION;

/// The shared cap on any one image's pixel count, which also bounds
/// each surface. See `shakenfist_spice_compression::limits`.
pub const MAX_SURFACE_PIXELS: usize = shakenfist_spice_compression::limits::MAX_IMAGE_PIXELS;

/// A display surface that holds RGBA pixel data and tracks
/// whether, and where, it has been mutated since the last consumer
/// read.
///
/// The dirty flag and the damage region are independent: reading
/// one with [`consume_dirty`](Self::consume_dirty) or
/// [`take_damage`](Self::take_damage) leaves the other alone, so a
/// whole-frame consumer and a damage consumer can share a surface.
pub struct DisplaySurface {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pixels: Vec<u8>, // RGBA format
    dirty: bool,
    damage: DamageRegion,
}

impl DisplaySurface {
    /// The size at which a surface requested as `width` x `height` is
    /// created: each side clamped to [`MAX_SURFACE_DIMENSION`], then the
    /// height clamped so the pixel count stays within
    /// [`MAX_SURFACE_PIXELS`]. A server, or the auto-create path
    /// computing `left + width`, can ask for any `u32` on each side;
    /// without both clamps a 16384 x 16384 surface would commit 1 GiB.
    pub fn clamped_size(width: u32, height: u32) -> (u32, u32) {
        let width = width.min(MAX_SURFACE_DIMENSION);
        let height = height.min(MAX_SURFACE_DIMENSION);
        if width == 0 {
            return (width, height);
        }
        // width >= 1 and MAX_SURFACE_PIXELS / MAX_SURFACE_DIMENSION is
        // 4096, so the height bound is never zero and always fits u32.
        let max_height = (MAX_SURFACE_PIXELS / width as usize) as u32;
        (width, height.min(max_height))
    }

    /// Create a new surface with the given dimensions, clamped as
    /// [`clamped_size`](Self::clamped_size) describes so that a
    /// malicious `SurfaceCreate` cannot make the buffer overflow
    /// `usize` or exceed the shared pixel cap.
    pub fn new(id: u32, width: u32, height: u32) -> Self {
        let (clamped_width, clamped_height) = Self::clamped_size(width, height);
        if (clamped_width, clamped_height) != (width, height) {
            warn!(
                "surface {}: requested {}x{} exceeds the {} pixel per side or {} pixel cap; \
                 clamping to {}x{}",
                id,
                width,
                height,
                MAX_SURFACE_DIMENSION,
                MAX_SURFACE_PIXELS,
                clamped_width,
                clamped_height
            );
        }
        let (width, height) = (clamped_width, clamped_height);
        // Within the pixel cap, width * height * 4 is at most 256 MiB,
        // well inside usize on 32-bit or 64-bit.
        let num_pixels = (width as usize) * (height as usize);
        // RGBA: R=0, G=0, B=0, A=255 (opaque black) for each pixel
        let pixels: Vec<u8> = (0..num_pixels)
            .flat_map(|_| [0u8, 0u8, 0u8, 255u8])
            .collect();

        DisplaySurface {
            id,
            width,
            height,
            pixels,
            dirty: true,
            damage: DamageRegion::full(width, height),
        }
    }

    /// Blit pixel data onto the surface at the given position.
    ///
    /// `pixels` is tightly packed to `width`: row `y` starts at
    /// `y * width * 4` and there is no padding between rows. The
    /// source stride is derived from `width`, never passed, so a
    /// caller that narrows `width` must repack or crop the buffer to
    /// match; narrowing `width` while keeping a wider buffer's rows
    /// shears the image by the difference on every row. Rows and
    /// columns past the surface are clipped, and a buffer shorter
    /// than `width * height * 4` leaves the remaining rows unwritten
    /// rather than panicking.
    pub fn blit(&mut self, left: u32, top: u32, width: u32, height: u32, pixels: &[u8]) {
        // The origin comes from the server's draw. Off the surface there
        // is nothing to copy, and left * 4 past dst_stride would
        // underflow the copy width below.
        if left >= self.width || top >= self.height {
            return;
        }

        let src_stride = (width as usize) * 4;
        let dst_stride = (self.width as usize) * 4;
        let dst_left = (left as usize) * 4;
        let copy_width = src_stride.min(dst_stride.saturating_sub(dst_left));

        for y in 0..height as usize {
            let dst_y = (top as usize) + y;

            if dst_y >= self.height as usize {
                break;
            }

            let src_start = y * src_stride;
            let dst_start = dst_y * dst_stride + dst_left;

            if src_start + copy_width <= pixels.len() && dst_start + copy_width <= self.pixels.len()
            {
                self.pixels[dst_start..dst_start + copy_width]
                    .copy_from_slice(&pixels[src_start..src_start + copy_width]);
            }
        }

        // The rows and columns the loop above can reach. A pixel buffer
        // shorter than width x height leaves some of them unwritten, but
        // reporting those too only costs a consumer a resend.
        let right = left + (copy_width / 4) as u32;
        let bottom = top.saturating_add(height).min(self.height);
        self.damage.add(DamageRect::new(left, top, right, bottom));
        self.dirty = true;
    }

    /// Paint `colour` (RGBA) into `rect` on this surface, clipped to the
    /// surface bounds and to the union of `clip` rects (empty = no extra
    /// clipping).
    pub fn fill_rect(
        &mut self,
        left: u32,
        top: u32,
        right: u32,
        bottom: u32,
        colour: [u8; 4],
        clip: &[(u32, u32, u32, u32)],
    ) {
        let Some((l, t, r, b)) =
            Self::clip_to_bounds(self.width, self.height, left, top, right, bottom)
        else {
            return;
        };

        let mut wrote = false;
        if clip.is_empty() {
            self.fill_subrect(l, t, r, b, colour);
            self.damage.add(DamageRect::new(l, t, r, b));
            wrote = true;
        } else {
            for &(cl, ct, cr, cb) in clip {
                let il = l.max(cl);
                let it = t.max(ct);
                let ir = r.min(cr);
                let ib = b.min(cb);
                if il >= ir || it >= ib {
                    continue;
                }
                self.fill_subrect(il, it, ir, ib, colour);
                self.damage.add(DamageRect::new(il, it, ir, ib));
                wrote = true;
            }
        }

        if wrote {
            self.dirty = true;
        }
    }

    /// Copy a `(dest_right - dest_left, dest_bottom - dest_top)` rect from
    /// (src_x, src_y) on this surface to (dest_left, dest_top), correctly
    /// handling overlapping source and destination rects (memmove semantics).
    #[allow(clippy::too_many_arguments)]
    pub fn copy_bits(
        &mut self,
        src_x: u32,
        src_y: u32,
        dest_left: u32,
        dest_top: u32,
        dest_right: u32,
        dest_bottom: u32,
        clip: &[(u32, u32, u32, u32)],
    ) {
        // Reject degenerate dest rects up front.
        if dest_left >= dest_right || dest_top >= dest_bottom {
            return;
        }

        // Step 1: clip dest to surface bounds; shrink src by matching edges.
        let dl = dest_left;
        let dt = dest_top;
        let mut dr = dest_right;
        let mut db = dest_bottom;
        let sx = src_x;
        let sy = src_y;

        let w = self.width;
        let h = self.height;

        // Clip dest right/bottom.
        if dr > w {
            dr = w;
        }
        if db > h {
            db = h;
        }
        if dl >= dr || dt >= db {
            return;
        }

        // Step 2: clip src to surface bounds; shrink dest by matching edges.
        // src_left/top cannot be negative (u32); if src starts past the
        // right/bottom edge, shrink dest accordingly.
        if sx >= w || sy >= h {
            return;
        }
        let src_r = sx.saturating_add(dr - dl);
        let src_b = sy.saturating_add(db - dt);
        if src_r > w {
            let overflow = src_r - w;
            if overflow >= dr - dl {
                return;
            }
            dr -= overflow;
        }
        if src_b > h {
            let overflow = src_b - h;
            if overflow >= db - dt {
                return;
            }
            db -= overflow;
        }
        if dl >= dr || dt >= db {
            return;
        }

        // Step 3: apply clip rects (or just surface bounds if empty).
        // Only the destination is damage; the source is read, not
        // written.
        let mut wrote = false;
        if clip.is_empty() {
            self.copy_subrect(sx, sy, dl, dt, dr, db);
            self.damage.add(DamageRect::new(dl, dt, dr, db));
            wrote = true;
        } else {
            for &(cl, ct, cr, cb) in clip {
                let il = dl.max(cl);
                let it = dt.max(ct);
                let ir = dr.min(cr);
                let ib = db.min(cb);
                if il >= ir || it >= ib {
                    continue;
                }
                // Shift src by the corresponding amount.
                let ssx = sx + (il - dl);
                let ssy = sy + (it - dt);
                self.copy_subrect(ssx, ssy, il, it, ir, ib);
                self.damage.add(DamageRect::new(il, it, ir, ib));
                wrote = true;
            }
        }

        if wrote {
            self.dirty = true;
        }
    }

    /// Invert the RGB channels of every pixel in `rect`; leave alpha
    /// unchanged. Clipping semantics match fill_rect.
    pub fn invert_rect(
        &mut self,
        left: u32,
        top: u32,
        right: u32,
        bottom: u32,
        clip: &[(u32, u32, u32, u32)],
    ) {
        let Some((l, t, r, b)) =
            Self::clip_to_bounds(self.width, self.height, left, top, right, bottom)
        else {
            return;
        };

        let mut wrote = false;
        if clip.is_empty() {
            self.invert_subrect(l, t, r, b);
            self.damage.add(DamageRect::new(l, t, r, b));
            wrote = true;
        } else {
            for &(cl, ct, cr, cb) in clip {
                let il = l.max(cl);
                let it = t.max(ct);
                let ir = r.min(cr);
                let ib = b.min(cb);
                if il >= ir || it >= ib {
                    continue;
                }
                self.invert_subrect(il, it, ir, ib);
                self.damage.add(DamageRect::new(il, it, ir, ib));
                wrote = true;
            }
        }

        if wrote {
            self.dirty = true;
        }
    }

    /// Paint `pixels` (RGBA) into (left, top) but skip any source
    /// pixel whose RGB equals the lower 24 bits of `chroma_rgba`.
    /// The alpha byte of `chroma_rgba` is ignored (we compare R/G/B
    /// only, matching pixman_utils.c:827-829).
    ///
    /// `pixels` is tightly packed to `width`, as in [`Self::blit`].
    pub fn blit_chroma(
        &mut self,
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        pixels: &[u8],
        chroma_rgba: [u8; 4],
    ) {
        if left >= self.width || top >= self.height {
            return;
        }
        if width == 0 || height == 0 {
            return;
        }

        let clip_w = width.min(self.width - left);
        let clip_h = height.min(self.height - top);
        if clip_w == 0 || clip_h == 0 {
            return;
        }

        let src_stride = (width as usize) * 4;
        let dst_stride = (self.width as usize) * 4;
        let cr = chroma_rgba[0];
        let cg = chroma_rgba[1];
        let cb = chroma_rgba[2];

        let mut wrote = false;
        for y in 0..clip_h as usize {
            let src_row = y * src_stride;
            let dst_row = ((top as usize) + y) * dst_stride + (left as usize) * 4;
            for x in 0..clip_w as usize {
                let sp = src_row + x * 4;
                if sp + 4 > pixels.len() {
                    break;
                }
                let sr = pixels[sp];
                let sg = pixels[sp + 1];
                let sb = pixels[sp + 2];
                let sa = pixels[sp + 3];
                if sr == cr && sg == cg && sb == cb {
                    continue;
                }
                let dp = dst_row + x * 4;
                self.pixels[dp] = sr;
                self.pixels[dp + 1] = sg;
                self.pixels[dp + 2] = sb;
                self.pixels[dp + 3] = sa;
                wrote = true;
            }
        }

        if wrote {
            self.damage
                .add(DamageRect::new(left, top, left + clip_w, top + clip_h));
            self.dirty = true;
        }
    }

    /// Paint `pixels` (RGBA, straight/non-premultiplied) into
    /// (left, top) via source-over alpha blending with a constant
    /// `alpha` multiplier (0-255). Per-pixel source alpha multiplies
    /// through: effective_a = src_a * alpha / 255, rounded.
    ///
    /// `pixels` is tightly packed to `width`, as in [`Self::blit`].
    pub fn blit_alpha(
        &mut self,
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        pixels: &[u8],
        alpha: u8,
    ) {
        if left >= self.width || top >= self.height {
            return;
        }
        if width == 0 || height == 0 || alpha == 0 {
            return;
        }

        let clip_w = width.min(self.width - left);
        let clip_h = height.min(self.height - top);
        if clip_w == 0 || clip_h == 0 {
            return;
        }

        let src_stride = (width as usize) * 4;
        let dst_stride = (self.width as usize) * 4;
        let alpha_u16 = alpha as u16;

        for y in 0..clip_h as usize {
            let src_row = y * src_stride;
            let dst_row = ((top as usize) + y) * dst_stride + (left as usize) * 4;
            for x in 0..clip_w as usize {
                let sp = src_row + x * 4;
                if sp + 4 > pixels.len() {
                    break;
                }
                let sr = pixels[sp] as u16;
                let sg = pixels[sp + 1] as u16;
                let sb = pixels[sp + 2] as u16;
                let sa = pixels[sp + 3] as u16;

                let effective_a = (sa * alpha_u16 + 127) / 255;
                let inv_a = 255 - effective_a;

                let dp = dst_row + x * 4;
                let dr = self.pixels[dp] as u16;
                let dg = self.pixels[dp + 1] as u16;
                let db = self.pixels[dp + 2] as u16;

                let out_r = (sr * effective_a + dr * inv_a + 127) / 255;
                let out_g = (sg * effective_a + dg * inv_a + 127) / 255;
                let out_b = (sb * effective_a + db * inv_a + 127) / 255;

                self.pixels[dp] = out_r as u8;
                self.pixels[dp + 1] = out_g as u8;
                self.pixels[dp + 2] = out_b as u8;
                self.pixels[dp + 3] = 255;
            }
        }

        self.damage
            .add(DamageRect::new(left, top, left + clip_w, top + clip_h));
        self.dirty = true;
    }

    /// Intersect `(left,top,right,bottom)` with surface bounds. Returns None
    /// if the result is empty.
    fn clip_to_bounds(
        width: u32,
        height: u32,
        left: u32,
        top: u32,
        right: u32,
        bottom: u32,
    ) -> Option<(u32, u32, u32, u32)> {
        let l = left.min(width);
        let t = top.min(height);
        let r = right.min(width);
        let b = bottom.min(height);
        if l >= r || t >= b {
            None
        } else {
            Some((l, t, r, b))
        }
    }

    /// Fill a pre-clipped sub-rect with `colour`. Assumes bounds are valid.
    fn fill_subrect(&mut self, left: u32, top: u32, right: u32, bottom: u32, colour: [u8; 4]) {
        let stride = (self.width * 4) as usize;
        for y in top..bottom {
            let row_start = (y as usize) * stride;
            for x in left..right {
                let p = row_start + (x as usize) * 4;
                self.pixels[p] = colour[0];
                self.pixels[p + 1] = colour[1];
                self.pixels[p + 2] = colour[2];
                self.pixels[p + 3] = colour[3];
            }
        }
    }

    /// Invert the RGB channels of every pixel in a pre-clipped sub-rect.
    fn invert_subrect(&mut self, left: u32, top: u32, right: u32, bottom: u32) {
        let stride = (self.width * 4) as usize;
        for y in top..bottom {
            let row_start = (y as usize) * stride;
            for x in left..right {
                let p = row_start + (x as usize) * 4;
                self.pixels[p] = 255 - self.pixels[p];
                self.pixels[p + 1] = 255 - self.pixels[p + 1];
                self.pixels[p + 2] = 255 - self.pixels[p + 2];
                // alpha untouched
            }
        }
    }

    /// Copy a pre-clipped sub-rect from (sx, sy) to (dl, dt)-(dr, db).
    /// Aliasing-safe: snapshots the source first, then writes to dest.
    #[allow(clippy::too_many_arguments)]
    fn copy_subrect(&mut self, sx: u32, sy: u32, dl: u32, dt: u32, dr: u32, db: u32) {
        let stride = (self.width * 4) as usize;
        let w = (dr - dl) as usize;
        let h = (db - dt) as usize;
        let row_bytes = w * 4;

        let mut scratch: Vec<u8> = vec![0; row_bytes * h];
        for row in 0..h {
            let src_row_start = ((sy as usize) + row) * stride + (sx as usize) * 4;
            let scratch_start = row * row_bytes;
            scratch[scratch_start..scratch_start + row_bytes]
                .copy_from_slice(&self.pixels[src_row_start..src_row_start + row_bytes]);
        }
        for row in 0..h {
            let dst_row_start = ((dt as usize) + row) * stride + (dl as usize) * 4;
            let scratch_start = row * row_bytes;
            self.pixels[dst_row_start..dst_row_start + row_bytes]
                .copy_from_slice(&scratch[scratch_start..scratch_start + row_bytes]);
        }
    }

    /// Get the surface dimensions
    #[allow(dead_code)]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Check if the surface needs to be redrawn. Non-mutating peek;
    /// use `consume_dirty()` to read-and-clear the flag.
    #[allow(dead_code)]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Read the dirty flag and clear it. Returns `true` if the
    /// pixel buffer was mutated since the last call. Consumers
    /// (e.g. the GUI texture cache, future video encoder) call
    /// this to decide whether to refresh their representation.
    pub fn consume_dirty(&mut self) -> bool {
        let was_dirty = self.dirty;
        self.dirty = false;
        was_dirty
    }

    /// The damage recorded since the last
    /// [`take_damage`](Self::take_damage). Non-mutating peek.
    pub fn damage(&self) -> &DamageRegion {
        &self.damage
    }

    /// Return the damage recorded since the last call and clear it. A
    /// new surface starts fully damaged, so the first call covers the
    /// whole surface. Independent of [`consume_dirty`](Self::consume_dirty).
    pub fn take_damage(&mut self) -> DamageRegion {
        std::mem::take(&mut self.damage)
    }

    /// Mark the whole surface damaged and dirty, for when a caller knows
    /// the recorded damage can no longer be trusted (it missed draws).
    pub(crate) fn mark_all_damaged(&mut self) {
        self.damage = DamageRegion::full(self.width, self.height);
        self.dirty = true;
    }

    /// Get raw pixel data.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_init_is_black() {
        let surface = DisplaySurface::new(0, 2, 2);
        let pixels = surface.pixels();
        for chunk in pixels.chunks(4) {
            assert_eq!(chunk, &[0, 0, 0, 255], "pixel should be opaque black");
        }
    }

    /// Helper: fetch the RGBA pixel at (x, y).
    fn pixel_at(s: &DisplaySurface, x: u32, y: u32) -> [u8; 4] {
        let stride = (s.width * 4) as usize;
        let p = (y as usize) * stride + (x as usize) * 4;
        let px = &s.pixels()[p..p + 4];
        [px[0], px[1], px[2], px[3]]
    }

    /// A surface whose pixels are 0, 1, 2, ... (mod 256), not dirty.
    fn numbered_surface(width: u32, height: u32) -> DisplaySurface {
        let mut s = DisplaySurface::new(0, width, height);
        for (i, byte) in s.pixels.iter_mut().enumerate() {
            *byte = i as u8;
        }
        s.consume_dirty();
        s
    }

    #[test]
    fn blit_clipped_to_surface() {
        let mut s = numbered_surface(2, 2);
        let before = s.pixels().to_vec();
        // A 2x2 red source at (1, 1): only (1, 1) is on the surface.
        let src = [255u8, 0, 0, 255].repeat(4);
        s.blit(1, 1, 2, 2, &src);
        assert_eq!(pixel_at(&s, 1, 1), [255, 0, 0, 255]);
        assert_eq!(s.pixels()[..12], before[..12]);
        assert!(s.is_dirty());
    }

    #[test]
    fn blit_with_origin_off_the_surface_changes_nothing() {
        // #182: left past the width underflowed dst_stride - left * 4,
        // and a huge left overflowed left * 4, both of which panic in a
        // debug build; at exactly the width or height nothing was
        // copied but the surface was still marked dirty. An origin off
        // the right or bottom edge must neither write nor mark dirty.
        let src = [255u8, 0, 0, 255].repeat(4);
        let origins = [(4, 0), (0, 4), (4, 4), (5, 0), (u32::MAX, 0), (0, u32::MAX)];
        for (left, top) in origins {
            let mut s = numbered_surface(4, 4);
            let before = s.pixels().to_vec();
            s.blit(left, top, 2, 2, &src);
            assert_eq!(s.pixels(), &before[..], "blit at ({left}, {top})");
            assert!(!s.is_dirty(), "blit at ({left}, {top})");
        }
    }

    #[test]
    fn fill_rect_within_bounds() {
        let mut s = DisplaySurface::new(0, 4, 4);
        s.fill_rect(1, 1, 3, 3, [255, 0, 0, 255], &[]);
        // Interior (1..3, 1..3) is red.
        assert_eq!(pixel_at(&s, 1, 1), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 2, 1), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 1, 2), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 2, 2), [255, 0, 0, 255]);
        // Corners untouched.
        assert_eq!(pixel_at(&s, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 3, 3), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 0, 3), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 3, 0), [0, 0, 0, 255]);
        // Edges untouched.
        assert_eq!(pixel_at(&s, 1, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 0, 1), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 3, 1), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 1, 3), [0, 0, 0, 255]);
        assert!(s.is_dirty());
    }

    #[test]
    fn fill_rect_clipped_to_surface() {
        let mut s = DisplaySurface::new(0, 4, 4);
        s.fill_rect(2, 2, 10, 10, [255, 0, 0, 255], &[]);
        // Only (2,2), (3,2), (2,3), (3,3) change.
        assert_eq!(pixel_at(&s, 2, 2), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 3, 2), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 2, 3), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 3, 3), [255, 0, 0, 255]);
        // Pixels outside the clipped rect untouched.
        assert_eq!(pixel_at(&s, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 1, 1), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 1, 2), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 2, 1), [0, 0, 0, 255]);
    }

    #[test]
    fn fill_rect_with_clip_union() {
        let mut s = DisplaySurface::new(0, 8, 8);
        s.fill_rect(0, 0, 8, 8, [255, 0, 0, 255], &[(0, 0, 2, 2), (6, 6, 8, 8)]);
        // Top-left 2x2 painted.
        for y in 0..2 {
            for x in 0..2 {
                assert_eq!(pixel_at(&s, x, y), [255, 0, 0, 255], "tl ({x},{y})");
            }
        }
        // Bottom-right 2x2 painted.
        for y in 6..8 {
            for x in 6..8 {
                assert_eq!(pixel_at(&s, x, y), [255, 0, 0, 255], "br ({x},{y})");
            }
        }
        // A few middle pixels untouched.
        assert_eq!(pixel_at(&s, 3, 3), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 5, 5), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 2, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 0, 2), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 7, 5), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 5, 7), [0, 0, 0, 255]);
    }

    #[test]
    fn fill_rect_noop() {
        let mut s = DisplaySurface::new(0, 4, 4);
        let before: Vec<u8> = s.pixels().to_vec();
        let dirty_before = s.is_dirty();
        s.fill_rect(3, 3, 3, 3, [255, 0, 0, 255], &[]);
        assert_eq!(s.pixels(), before.as_slice());
        assert_eq!(s.is_dirty(), dirty_before);
    }

    #[test]
    fn copy_bits_non_overlapping() {
        let mut s = DisplaySurface::new(0, 4, 4);
        s.fill_rect(0, 0, 2, 2, [255, 0, 0, 255], &[]);
        // Copy the 2x2 red square from (0,0) to (2,0).
        s.copy_bits(0, 0, 2, 0, 4, 2, &[]);
        // Dest is red.
        assert_eq!(pixel_at(&s, 2, 0), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 3, 0), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 2, 1), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 3, 1), [255, 0, 0, 255]);
        // Source still red.
        assert_eq!(pixel_at(&s, 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 1, 0), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 0, 1), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 1, 1), [255, 0, 0, 255]);
    }

    #[test]
    fn copy_bits_overlapping_down() {
        let mut s = DisplaySurface::new(0, 4, 4);
        // Unique pattern in row 0: four distinct colours.
        let r0_colours = [
            [10, 0, 0, 255],
            [20, 0, 0, 255],
            [30, 0, 0, 255],
            [40, 0, 0, 255],
        ];
        for (x, c) in r0_colours.iter().enumerate() {
            s.fill_rect(x as u32, 0, x as u32 + 1, 1, *c, &[]);
        }
        // Copy row 0 down into row 1.
        s.copy_bits(0, 0, 0, 1, 4, 2, &[]);
        for (x, c) in r0_colours.iter().enumerate() {
            assert_eq!(pixel_at(&s, x as u32, 1), *c, "col {x}");
        }
        // Row 0 still has its original pattern.
        for (x, c) in r0_colours.iter().enumerate() {
            assert_eq!(pixel_at(&s, x as u32, 0), *c, "row0 col {x}");
        }
    }

    #[test]
    fn copy_bits_overlapping_right() {
        let mut s = DisplaySurface::new(0, 4, 4);
        // Unique pattern in column 0.
        let c0_colours = [
            [0, 10, 0, 255],
            [0, 20, 0, 255],
            [0, 30, 0, 255],
            [0, 40, 0, 255],
        ];
        for (y, c) in c0_colours.iter().enumerate() {
            s.fill_rect(0, y as u32, 1, y as u32 + 1, *c, &[]);
        }
        // Copy column 0 (0,0)-(1,4) to dest (1,0)-(2,4).
        s.copy_bits(0, 0, 1, 0, 2, 4, &[]);
        for (y, c) in c0_colours.iter().enumerate() {
            assert_eq!(pixel_at(&s, 1, y as u32), *c, "row {y}");
        }
        // Column 0 still has its original pattern.
        for (y, c) in c0_colours.iter().enumerate() {
            assert_eq!(pixel_at(&s, 0, y as u32), *c, "col0 row {y}");
        }
    }

    #[test]
    fn copy_bits_source_off_surface() {
        let mut s = DisplaySurface::new(0, 4, 4);
        // Fill something identifiable at source position (3,0).
        s.fill_rect(3, 0, 4, 1, [77, 77, 77, 255], &[]);
        // src=(3,0) dest=(0,0)-(4,1) — would need 4 px wide, but only 1 in
        // bounds. After clipping: dest shrinks to (0,0)-(1,1), src=(3,0).
        s.copy_bits(3, 0, 0, 0, 4, 1, &[]);
        assert_eq!(pixel_at(&s, 0, 0), [77, 77, 77, 255]);
        // Pixels (1,0), (2,0) untouched (still black).
        assert_eq!(pixel_at(&s, 1, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 2, 0), [0, 0, 0, 255]);
        // (3,0) still as written.
        assert_eq!(pixel_at(&s, 3, 0), [77, 77, 77, 255]);
    }

    #[test]
    fn invert_rect_basic() {
        let mut s = DisplaySurface::new(0, 2, 2);
        s.fill_rect(0, 0, 2, 2, [100, 150, 200, 255], &[]);
        s.invert_rect(0, 0, 2, 2, &[]);
        for y in 0..2 {
            for x in 0..2 {
                assert_eq!(pixel_at(&s, x, y), [155, 105, 55, 255], "({x},{y})");
            }
        }
    }

    #[test]
    fn blit_chroma_skips_matching_pixels() {
        let mut s = DisplaySurface::new(0, 2, 2);
        s.fill_rect(0, 0, 2, 2, [0, 0, 64, 255], &[]);
        let src: Vec<u8> = vec![
            255, 0, 255, 255, // (0,0) chroma
            100, 200, 50, 255, // (1,0)
            100, 200, 50, 255, // (0,1)
            100, 200, 50, 255, // (1,1)
        ];
        s.blit_chroma(0, 0, 2, 2, &src, [255, 0, 255, 255]);
        assert_eq!(pixel_at(&s, 0, 0), [0, 0, 64, 255]);
        assert_eq!(pixel_at(&s, 1, 0), [100, 200, 50, 255]);
        assert_eq!(pixel_at(&s, 0, 1), [100, 200, 50, 255]);
        assert_eq!(pixel_at(&s, 1, 1), [100, 200, 50, 255]);
    }

    #[test]
    fn blit_chroma_ignores_chroma_alpha_byte() {
        let mut s = DisplaySurface::new(0, 2, 2);
        s.fill_rect(0, 0, 2, 2, [0, 0, 64, 255], &[]);
        let src: Vec<u8> = vec![
            255, 0, 255, 255, // (0,0) chroma
            100, 200, 50, 255, // (1,0)
            100, 200, 50, 255, // (0,1)
            100, 200, 50, 255, // (1,1)
        ];
        // alpha byte 0 rather than 255 — should still match.
        s.blit_chroma(0, 0, 2, 2, &src, [255, 0, 255, 0]);
        assert_eq!(pixel_at(&s, 0, 0), [0, 0, 64, 255]);
        assert_eq!(pixel_at(&s, 1, 0), [100, 200, 50, 255]);
        assert_eq!(pixel_at(&s, 0, 1), [100, 200, 50, 255]);
        assert_eq!(pixel_at(&s, 1, 1), [100, 200, 50, 255]);
    }

    #[test]
    fn blit_chroma_clipped_to_surface() {
        let mut s = DisplaySurface::new(0, 2, 2);
        // Pre-filled opaque black via constructor.
        // 3x3 all-red source; chroma is magenta so nothing matches.
        let mut src: Vec<u8> = Vec::with_capacity(3 * 3 * 4);
        for _ in 0..9 {
            src.extend_from_slice(&[255, 0, 0, 255]);
        }
        s.blit_chroma(1, 0, 3, 3, &src, [255, 0, 255, 255]);
        // In-bounds pixels: (1,0) and (1,1).
        assert_eq!(pixel_at(&s, 1, 0), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 1, 1), [255, 0, 0, 255]);
        // (0,0) and (0,1) untouched.
        assert_eq!(pixel_at(&s, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 0, 1), [0, 0, 0, 255]);
    }

    #[test]
    fn blit_alpha_full_opaque() {
        let mut s = DisplaySurface::new(0, 2, 2);
        let mut src: Vec<u8> = Vec::with_capacity(2 * 2 * 4);
        for _ in 0..4 {
            src.extend_from_slice(&[255, 0, 0, 255]);
        }
        s.blit_alpha(0, 0, 2, 2, &src, 255);
        for y in 0..2 {
            for x in 0..2 {
                assert_eq!(pixel_at(&s, x, y), [255, 0, 0, 255], "({x},{y})");
            }
        }
    }

    #[test]
    fn blit_alpha_half() {
        let mut s = DisplaySurface::new(0, 2, 2);
        let mut src: Vec<u8> = Vec::with_capacity(2 * 2 * 4);
        for _ in 0..4 {
            src.extend_from_slice(&[255, 0, 0, 255]);
        }
        s.blit_alpha(0, 0, 2, 2, &src, 128);
        for y in 0..2 {
            for x in 0..2 {
                let px = pixel_at(&s, x, y);
                assert!(
                    (px[0] as i32 - 128).abs() <= 1,
                    "r out of range at ({x},{y}): {px:?}"
                );
                assert_eq!(px[1], 0);
                assert_eq!(px[2], 0);
                assert_eq!(px[3], 255);
            }
        }
    }

    #[test]
    fn blit_alpha_zero_is_noop() {
        let mut s = DisplaySurface::new(0, 2, 2);
        s.fill_rect(0, 0, 2, 2, [0, 255, 255, 255], &[]);
        let before: Vec<u8> = s.pixels().to_vec();
        let mut src: Vec<u8> = Vec::with_capacity(2 * 2 * 4);
        for _ in 0..4 {
            src.extend_from_slice(&[255, 0, 0, 255]);
        }
        s.blit_alpha(0, 0, 2, 2, &src, 0);
        assert_eq!(s.pixels(), before.as_slice());
    }

    #[test]
    fn blit_alpha_per_pixel_alpha_multiplies() {
        let mut s = DisplaySurface::new(0, 2, 2);
        let mut src: Vec<u8> = Vec::with_capacity(2 * 2 * 4);
        for _ in 0..4 {
            src.extend_from_slice(&[200, 0, 0, 128]);
        }
        s.blit_alpha(0, 0, 2, 2, &src, 128);
        for y in 0..2 {
            for x in 0..2 {
                let px = pixel_at(&s, x, y);
                assert!(
                    (px[0] as i32 - 50).abs() <= 2,
                    "r out of range at ({x},{y}): {px:?}"
                );
                assert_eq!(px[1], 0);
                assert_eq!(px[2], 0);
                assert_eq!(px[3], 255);
            }
        }
    }

    #[test]
    fn blit_alpha_clipped_to_surface() {
        let mut s = DisplaySurface::new(0, 2, 2);
        let mut src: Vec<u8> = Vec::with_capacity(3 * 3 * 4);
        for _ in 0..9 {
            src.extend_from_slice(&[255, 0, 0, 255]);
        }
        // Ensure dirty starts false by consuming it through a fresh run:
        // the constructor sets dirty=true, so just observe it stays/sets
        // true. The key assertion is no panic and in-bounds pixel written.
        s.blit_alpha(1, 0, 3, 3, &src, 255);
        assert_eq!(pixel_at(&s, 1, 0), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 1, 1), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&s, 0, 1), [0, 0, 0, 255]);
        assert!(s.is_dirty());
    }

    /// A blank surface with its initial damage and dirty flag cleared.
    fn undamaged_surface(width: u32, height: u32) -> DisplaySurface {
        let mut s = DisplaySurface::new(0, width, height);
        s.take_damage();
        s.consume_dirty();
        s
    }

    fn rect(l: u32, t: u32, r: u32, b: u32) -> DamageRect {
        DamageRect::new(l, t, r, b)
    }

    #[test]
    fn new_surface_is_fully_damaged() {
        let s = DisplaySurface::new(0, 8, 6);
        assert_eq!(s.damage().rects(), &[rect(0, 0, 8, 6)]);
    }

    #[test]
    fn new_clamped_surface_is_damaged_to_its_clamped_size() {
        let s = DisplaySurface::new(0, u32::MAX, 1);
        assert_eq!(s.damage().rects(), &[rect(0, 0, MAX_SURFACE_DIMENSION, 1)]);
    }

    #[test]
    fn take_damage_returns_and_clears() {
        let mut s = DisplaySurface::new(0, 8, 6);
        let taken = s.take_damage();
        assert_eq!(taken.rects(), &[rect(0, 0, 8, 6)]);
        assert!(s.damage().is_empty());
        assert!(s.take_damage().is_empty());
    }

    #[test]
    fn dirty_and_damage_are_independent() {
        let mut s = DisplaySurface::new(0, 4, 4);
        assert!(s.consume_dirty());
        assert_eq!(s.damage().rects(), &[rect(0, 0, 4, 4)]);

        s.fill_rect(0, 0, 1, 1, [1, 2, 3, 255], &[]);
        let taken = s.take_damage();
        assert!(!taken.is_empty());
        assert!(s.is_dirty());
        assert!(s.consume_dirty());
        assert!(s.damage().is_empty());
    }

    #[test]
    fn blit_damages_the_clamped_rect() {
        let mut s = undamaged_surface(4, 4);
        let src = [255u8, 0, 0, 255].repeat(9);
        s.blit(2, 3, 3, 3, &src);
        assert_eq!(s.damage().rects(), &[rect(2, 3, 4, 4)]);
    }

    #[test]
    fn blit_off_the_surface_adds_no_damage() {
        let mut s = undamaged_surface(4, 4);
        let src = [255u8, 0, 0, 255].repeat(4);
        s.blit(4, 0, 2, 2, &src);
        s.blit(0, u32::MAX, 2, 2, &src);
        assert!(s.damage().is_empty());
    }

    #[test]
    fn blit_with_a_huge_height_does_not_overflow() {
        let mut s = undamaged_surface(4, 4);
        s.blit(0, 1, 1, u32::MAX, &[9u8; 4]);
        assert_eq!(s.damage().rects(), &[rect(0, 1, 1, 4)]);
    }

    #[test]
    fn fill_rect_damages_the_clamped_rect() {
        let mut s = undamaged_surface(4, 4);
        s.fill_rect(2, 2, 10, 10, [255, 0, 0, 255], &[]);
        assert_eq!(s.damage().rects(), &[rect(2, 2, 4, 4)]);
    }

    #[test]
    fn fill_rect_damages_each_clip_rect() {
        let mut s = undamaged_surface(8, 8);
        s.fill_rect(
            1,
            1,
            8,
            8,
            [255, 0, 0, 255],
            &[(0, 0, 2, 2), (6, 6, 9, 9), (3, 0, 4, 1)],
        );
        // The third clip rect misses the fill entirely.
        assert_eq!(s.damage().rects(), &[rect(1, 1, 2, 2), rect(6, 6, 8, 8)]);
    }

    #[test]
    fn fill_rect_off_the_surface_adds_no_damage() {
        let mut s = undamaged_surface(4, 4);
        s.fill_rect(4, 4, 8, 8, [255, 0, 0, 255], &[]);
        s.fill_rect(3, 3, 3, 3, [255, 0, 0, 255], &[]);
        s.fill_rect(0, 0, 4, 4, [255, 0, 0, 255], &[(5, 5, 6, 6)]);
        assert!(s.damage().is_empty());
        assert!(!s.is_dirty());
    }

    #[test]
    fn invert_rect_damages_each_clip_rect() {
        let mut s = undamaged_surface(8, 8);
        s.invert_rect(0, 0, 8, 8, &[(0, 0, 2, 2), (6, 6, 8, 8)]);
        assert_eq!(s.damage().rects(), &[rect(0, 0, 2, 2), rect(6, 6, 8, 8)]);

        let mut s = undamaged_surface(8, 8);
        s.invert_rect(5, 5, 20, 20, &[]);
        assert_eq!(s.damage().rects(), &[rect(5, 5, 8, 8)]);
    }

    #[test]
    fn copy_bits_damages_only_the_destination() {
        let mut s = undamaged_surface(8, 8);
        s.copy_bits(0, 0, 6, 6, 8, 8, &[]);
        assert_eq!(s.damage().rects(), &[rect(6, 6, 8, 8)]);
    }

    #[test]
    fn copy_bits_damages_the_destination_after_source_clipping() {
        // As in copy_bits_source_off_surface: only one column of the
        // source is on the surface, so only one destination pixel moves.
        let mut s = undamaged_surface(4, 4);
        s.copy_bits(3, 0, 0, 0, 4, 1, &[]);
        assert_eq!(s.damage().rects(), &[rect(0, 0, 1, 1)]);
    }

    #[test]
    fn copy_bits_damages_each_clipped_destination_rect() {
        let mut s = undamaged_surface(8, 8);
        s.copy_bits(
            0,
            0,
            4,
            0,
            8,
            8,
            &[(4, 0, 5, 1), (7, 7, 8, 8), (0, 0, 2, 2)],
        );
        // The third clip rect covers only the source, which is not damage.
        assert_eq!(s.damage().rects(), &[rect(4, 0, 5, 1), rect(7, 7, 8, 8)]);
    }

    #[test]
    fn copy_bits_off_the_surface_adds_no_damage() {
        let mut s = undamaged_surface(4, 4);
        s.copy_bits(0, 0, 4, 4, 6, 6, &[]);
        s.copy_bits(4, 0, 0, 0, 1, 1, &[]);
        assert!(s.damage().is_empty());
    }

    #[test]
    fn blit_chroma_damages_the_clamped_rect() {
        let mut s = undamaged_surface(2, 2);
        let src = [255u8, 0, 0, 255].repeat(9);
        s.blit_chroma(1, 0, 3, 3, &src, [255, 0, 255, 255]);
        assert_eq!(s.damage().rects(), &[rect(1, 0, 2, 2)]);
    }

    #[test]
    fn blit_chroma_of_only_chroma_pixels_adds_no_damage() {
        let mut s = undamaged_surface(2, 2);
        let src = [255u8, 0, 255, 255].repeat(4);
        s.blit_chroma(0, 0, 2, 2, &src, [255, 0, 255, 255]);
        s.blit_chroma(2, 0, 2, 2, &src, [0, 0, 0, 255]);
        assert!(s.damage().is_empty());
        assert!(!s.is_dirty());
    }

    #[test]
    fn blit_alpha_damages_the_clamped_rect() {
        let mut s = undamaged_surface(2, 2);
        let src = [255u8, 0, 0, 255].repeat(9);
        s.blit_alpha(0, 1, 3, 3, &src, 255);
        assert_eq!(s.damage().rects(), &[rect(0, 1, 2, 2)]);
    }

    #[test]
    fn blit_alpha_that_writes_nothing_adds_no_damage() {
        let mut s = undamaged_surface(2, 2);
        let src = [255u8, 0, 0, 255].repeat(4);
        s.blit_alpha(0, 0, 2, 2, &src, 0);
        s.blit_alpha(0, 2, 2, 2, &src, 255);
        assert!(s.damage().is_empty());
        assert!(!s.is_dirty());
    }

    #[test]
    fn mark_all_damaged_sets_full_damage_and_dirty() {
        let mut s = undamaged_surface(5, 3);
        s.fill_rect(0, 0, 1, 1, [1, 2, 3, 255], &[]);
        s.mark_all_damaged();
        assert_eq!(s.damage().rects(), &[rect(0, 0, 5, 3)]);
        assert!(s.is_dirty());
    }

    #[test]
    fn surface_new_clamps_oversized_dimensions() {
        // width * height would overflow usize; constructor must clamp
        // to MAX_SURFACE_DIMENSION rather than panic. u32::MAX on both
        // axes is the pathological case.
        let s = DisplaySurface::new(0, u32::MAX, u32::MAX);
        assert_eq!(s.width, MAX_SURFACE_DIMENSION);
        // The per-side clamp alone would leave 16384 x 16384, 1 GiB of
        // RGBA; the pixel cap then takes the height down to 4096.
        assert_eq!(s.height, 4096);
        assert_eq!(s.pixels.len(), MAX_SURFACE_PIXELS * 4);
    }

    #[test]
    fn surface_size_respects_the_pixel_cap() {
        // Each side is within MAX_SURFACE_DIMENSION, but the product is
        // four times the pixel cap.
        assert_eq!(
            DisplaySurface::clamped_size(MAX_SURFACE_DIMENSION, MAX_SURFACE_DIMENSION),
            (MAX_SURFACE_DIMENSION, 4096)
        );
        // An 8K display is well inside both caps and is left alone.
        assert_eq!(DisplaySurface::clamped_size(7680, 4320), (7680, 4320));
        // A zero side is left alone rather than dividing by it.
        assert_eq!(DisplaySurface::clamped_size(0, 100), (0, 100));
        let s = DisplaySurface::new(0, MAX_SURFACE_DIMENSION, MAX_SURFACE_DIMENSION);
        assert!(s.pixels.len() <= MAX_SURFACE_PIXELS * 4);
    }
}
