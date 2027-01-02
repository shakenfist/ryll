//! Parsing and classifying the draw messages, before anything is painted.

use shakenfist_spice_protocol::constants::ropd;
use shakenfist_spice_protocol::messages::{
    DrawBase, ImageDescriptor, SpiceAlphaBlend, SpiceBlackness, SpiceBrush, SpiceCopy, SpiceFill,
    SpiceOpaque, SpicePoint, SpiceTransparent, WireType,
};
use shakenfist_spice_protocol::reader::BoundedReader;
use shakenfist_spice_protocol::{ImageType, IMAGE_FLAGS_CACHE_ME, IMAGE_FLAGS_CACHE_REPLACE_ME};

/// What we decided to do with a DRAW_FILL after classifying its
/// rop/brush/mask. Extracted from `handle_draw_fill` so the
/// parse-and-classify logic is independently testable without
/// standing up a full `DisplayChannel`.
#[derive(Debug, Clone)]
pub(super) enum FillOutcome {
    /// Happy path: paint `colour` (RGBA) into `base.rect` with
    /// `base.clip`.
    Paint {
        base: DrawBase,
        colour: [u8; 4],
        /// True when a non-null mask was present; we still paint,
        /// but unmasked, and the caller has already warn_once'd.
        masked_fallback: bool,
    },
    /// ROP descriptor wasn't SPICE_ROPD_OP_PUT — skip.
    SkipNonOpPut { rop: u16 },
    /// Brush type was NONE — skip.
    SkipNoneBrush,
    /// Brush type was PATTERN — skip (not yet supported).
    SkipPatternBrush,
}

/// Read the `DrawBase` that opens a draw payload, returning it and the
/// draw-specific body after it.
fn read_draw_base(payload: &[u8]) -> std::io::Result<(DrawBase, &[u8])> {
    let mut r = BoundedReader::new(payload);
    let base = DrawBase::read(&mut r)?;
    let body = r.read_bytes(r.remaining())?;
    Ok((base, body))
}

pub(super) fn decode_draw_fill(payload: &[u8]) -> std::io::Result<FillOutcome> {
    let (base, body) = read_draw_base(payload)?;
    let (fill, _consumed) = SpiceFill::read(body)?;

    if fill.rop_descriptor != ropd::OP_PUT {
        return Ok(FillOutcome::SkipNonOpPut {
            rop: fill.rop_descriptor,
        });
    }

    let color = match fill.brush {
        SpiceBrush::Solid { color } => color,
        SpiceBrush::None => return Ok(FillOutcome::SkipNoneBrush),
        SpiceBrush::Pattern { .. } => return Ok(FillOutcome::SkipPatternBrush),
    };

    let masked_fallback = fill.mask.flags != 0 || fill.mask.bitmap_offset != 0;

    let rgba = [
        ((color >> 16) & 0xff) as u8,
        ((color >> 8) & 0xff) as u8,
        (color & 0xff) as u8,
        0xff,
    ];

    Ok(FillOutcome::Paint {
        base,
        colour: rgba,
        masked_fallback,
    })
}

/// Outcome of decoding a DRAW_BLACKNESS or DRAW_WHITENESS payload.
///
/// Both opcodes share the same 13-byte body (SpiceQMask) and both
/// reduce to painting a solid RGBA rect, so the decoder returns the
/// geometry and whether a non-null mask was present; the caller
/// supplies the colour.
#[derive(Debug, Clone)]
pub(super) enum SolidFillOutcome {
    Paint {
        base: DrawBase,
        masked_fallback: bool,
    },
}

pub(super) fn decode_draw_solid_fill(payload: &[u8]) -> std::io::Result<SolidFillOutcome> {
    let (base, body) = read_draw_base(payload)?;
    let body = SpiceBlackness::read(body)?;
    let masked_fallback = body.mask.flags != 0 || body.mask.bitmap_offset != 0;
    Ok(SolidFillOutcome::Paint {
        base,
        masked_fallback,
    })
}

/// Outcome of decoding a COPY_BITS payload.
///
/// COPY_BITS has no mask, brush, or rop — every payload is an
/// intra-surface pixel copy — so the decoder just classifies the
/// geometry and leaves the actual copy to `DisplaySurface::copy_bits`.
#[derive(Debug, Clone)]
pub(super) enum CopyBitsOutcome {
    Copy {
        base: DrawBase,
        src_x: u32,
        src_y: u32,
    },
}

pub(super) fn decode_copy_bits(payload: &[u8]) -> std::io::Result<CopyBitsOutcome> {
    let (base, body) = read_draw_base(payload)?;
    let src_pos = SpicePoint::decode(body)?;
    // Wire type is int32; source coords are logically unsigned
    // indices into the surface buffer. Clamp negatives to 0.
    let src_x = src_pos.x.max(0) as u32;
    let src_y = src_pos.y.max(0) as u32;
    Ok(CopyBitsOutcome::Copy { base, src_x, src_y })
}

/// Outcome of decoding a DRAW_BLEND payload.
///
/// DRAW_BLEND's body is DRAW_COPY's (spice.proto's `Blend` is
/// `@ctype(SpiceCopy)`), read here as a [`SpiceCopy`]. On OP_PUT the
/// blend is identical to a DRAW_COPY; any other ROP would require
/// compositing that we don't implement, so we warn_once and skip.
#[derive(Debug, Clone)]
pub(super) enum BlendOutcome {
    Paint {
        base: DrawBase,
        copy: SpiceCopy,
        /// The length of the base and the copy, after which its images
        /// start.
        fixed_len: usize,
    },
    SkipNonOpPut {
        rop: u16,
    },
}

pub(super) fn decode_draw_blend(payload: &[u8]) -> std::io::Result<BlendOutcome> {
    let mut r = BoundedReader::new(payload);
    let base = DrawBase::read(&mut r)?;
    // scale_mode and mask are parsed-through silently, matching
    // how handle_draw_copy treats them.
    let copy = SpiceCopy::read(&mut r)?;

    if copy.rop_descriptor != ropd::OP_PUT {
        return Ok(BlendOutcome::SkipNonOpPut {
            rop: copy.rop_descriptor,
        });
    }
    Ok(BlendOutcome::Paint {
        base,
        copy,
        fixed_len: r.position(),
    })
}

/// Outcome of decoding a DRAW_OPAQUE payload.
///
/// DRAW_OPAQUE carries a brush between src_area and rop_descriptor,
/// parsed via the SpiceOpaque struct. On OP_PUT the brush
/// is irrelevant (per draw.h semantics: the brush only participates
/// in ROPs that reference the pattern source), so we ignore it
/// silently. On any other ROP we warn_once and skip — the rop/brush
/// combination would require compositing we don't implement.
#[derive(Debug, Clone)]
pub(super) enum OpaqueOutcome {
    Paint {
        base: DrawBase,
        src_bitmap_offset: usize,
        src_top: u32,
        src_left: u32,
        src_bottom: u32,
        src_right: u32,
    },
    SkipNonOpPut {
        rop: u16,
    },
}

pub(super) fn decode_draw_opaque(payload: &[u8]) -> std::io::Result<OpaqueOutcome> {
    let (base, body) = read_draw_base(payload)?;
    let (opaque, _consumed) = SpiceOpaque::read(body)?;

    if opaque.rop_descriptor != ropd::OP_PUT {
        return Ok(OpaqueOutcome::SkipNonOpPut {
            rop: opaque.rop_descriptor,
        });
    }
    Ok(OpaqueOutcome::Paint {
        base,
        src_bitmap_offset: opaque.src_bitmap as usize,
        src_top: opaque.src_top,
        src_left: opaque.src_left,
        src_bottom: opaque.src_bottom,
        src_right: opaque.src_right,
    })
}

/// Outcome of decoding a DRAW_TRANSPARENT payload.
///
/// Chroma-key blit with no skip case: every payload is paintable
/// (the compositor at the surface side is what inspects the chroma
/// colour against each pixel).
#[derive(Debug, Clone)]
pub(super) enum TransparentOutcome {
    Paint {
        base: DrawBase,
        chroma_rgba: [u8; 4],
        src_bitmap_offset: usize,
        src_top: u32,
        src_left: u32,
        src_bottom: u32,
        src_right: u32,
    },
}

pub(super) fn decode_draw_transparent(payload: &[u8]) -> std::io::Result<TransparentOutcome> {
    let (base, body) = read_draw_base(payload)?;
    let transparent = SpiceTransparent::read(body)?;
    // src_color is BGRX little-endian, same convention as brush colour.
    let chroma_rgba = [
        ((transparent.src_color >> 16) & 0xff) as u8,
        ((transparent.src_color >> 8) & 0xff) as u8,
        (transparent.src_color & 0xff) as u8,
        0xff,
    ];
    Ok(TransparentOutcome::Paint {
        base,
        chroma_rgba,
        src_bitmap_offset: transparent.src_bitmap as usize,
        src_top: transparent.src_top,
        src_left: transparent.src_left,
        src_bottom: transparent.src_bottom,
        src_right: transparent.src_right,
    })
}

/// A decoded DRAW_ALPHA_BLEND payload.
///
/// An `alpha` of 0 paints nothing, but is carried through like any
/// other, since its image may have to be decoded all the same: see
/// [`is_kept_for_later`]. `alpha_flags` is carried through so the
/// handler can warn_once on non-zero values even though we paint anyway.
#[derive(Debug, Clone)]
pub(super) struct AlphaBlend {
    pub(super) base: DrawBase,
    pub(super) alpha: u8,
    pub(super) alpha_flags: u8,
    pub(super) src_bitmap_offset: usize,
    pub(super) src_top: u32,
    pub(super) src_left: u32,
    pub(super) src_bottom: u32,
    pub(super) src_right: u32,
}

pub(super) fn decode_draw_alpha_blend(payload: &[u8]) -> std::io::Result<AlphaBlend> {
    let (base, body) = read_draw_base(payload)?;
    let ab = SpiceAlphaBlend::read(body)?;
    Ok(AlphaBlend {
        base,
        alpha: ab.alpha,
        alpha_flags: ab.alpha_flags,
        src_bitmap_offset: ab.src_bitmap as usize,
        src_top: ab.src_top,
        src_left: ab.src_left,
        src_bottom: ab.src_bottom,
        src_right: ab.src_right,
    })
}

/// Whether the server may name this image again, from the image cache or
/// in a GLZ reference. Then it has to be decoded even for a draw that
/// paints nothing, as spice-common's `canvas_touch_image` does.
///
/// spice-common has one more reason: an image whose palette is to be
/// cached. There are none here, as ryll has no palette cache and decodes
/// no image format that has a palette.
pub(super) fn is_kept_for_later(img_desc: &ImageDescriptor) -> bool {
    (img_desc.flags & (IMAGE_FLAGS_CACHE_ME | IMAGE_FLAGS_CACHE_REPLACE_ME)) != 0
        || matches!(
            ImageType::from_u8(img_desc.image_type),
            Some(ImageType::GlzRgb | ImageType::ZlibGlzRgb)
        )
}
