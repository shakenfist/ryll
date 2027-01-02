//! Tests of decoding the DRAW_* messages that carry no image.

use super::*;

// -------------------------------------------------------------------------
// decode_draw_fill tests
// -------------------------------------------------------------------------

/// Build a DRAW_FILL payload:
///   DrawBase (21 bytes, clip_type=0, no clip rects)
///     + SpiceBrush
///     + rop_descriptor (u16 LE)
///     + SpiceQMask (flags u8 + pos i32 i32 + bitmap_offset u32 = 13 bytes)
fn build_draw_fill_payload(
    brush: &[u8],
    rop_descriptor: u16,
    mask_flags: u8,
    mask_bitmap_offset: u32,
) -> Vec<u8> {
    let mut v = Vec::new();
    // DrawBase: surface_id, top, left, bottom, right (all u32 LE), clip_type u8
    v.extend_from_slice(&0u32.to_le_bytes()); // surface_id
    v.extend_from_slice(&10u32.to_le_bytes()); // top
    v.extend_from_slice(&20u32.to_le_bytes()); // left
    v.extend_from_slice(&30u32.to_le_bytes()); // bottom
    v.extend_from_slice(&40u32.to_le_bytes()); // right
    v.push(0); // clip_type = SPICE_CLIP_TYPE_NONE

    // Brush (tag + body).
    v.extend_from_slice(brush);

    // rop_descriptor (u16 LE).
    v.extend_from_slice(&rop_descriptor.to_le_bytes());

    // SpiceQMask: flags u8 + pos (i32, i32) + bitmap_offset u32.
    v.push(mask_flags);
    v.extend_from_slice(&0i32.to_le_bytes()); // pos.x
    v.extend_from_slice(&0i32.to_le_bytes()); // pos.y
    v.extend_from_slice(&mask_bitmap_offset.to_le_bytes());

    v
}

fn solid_brush(color: u32) -> Vec<u8> {
    let mut b = Vec::new();
    b.push(1); // SPICE_BRUSH_TYPE_SOLID
    b.extend_from_slice(&color.to_le_bytes());
    b
}

fn none_brush() -> Vec<u8> {
    vec![0] // SPICE_BRUSH_TYPE_NONE
}

#[test]
fn decode_draw_fill_happy_path() {
    // colour = 0x00123456 → R=0x12, G=0x34, B=0x56
    let brush = solid_brush(0x0012_3456);
    let payload = build_draw_fill_payload(
        &brush,
        ropd::OP_PUT,
        0, // mask flags
        0, // bitmap_offset (null)
    );

    match decode_draw_fill(&payload).expect("decode failed") {
        FillOutcome::Paint {
            base,
            colour,
            masked_fallback,
        } => {
            assert_eq!(colour, [0x12, 0x34, 0x56, 0xff]);
            assert!(!masked_fallback);
            assert_eq!(base.surface_id, 0);
            assert_eq!(base.bbox.top, 10);
            assert_eq!(base.bbox.left, 20);
            assert_eq!(base.bbox.bottom, 30);
            assert_eq!(base.bbox.right, 40);
        }
        other => panic!("expected Paint, got {:?}", other),
    }
}

#[test]
fn decode_draw_fill_masked_fallback() {
    // Same as happy path, but with a non-null mask bitmap_offset.
    let brush = solid_brush(0x0012_3456);
    let payload = build_draw_fill_payload(&brush, ropd::OP_PUT, 0, 0x100);

    match decode_draw_fill(&payload).expect("decode failed") {
        FillOutcome::Paint {
            masked_fallback,
            colour,
            ..
        } => {
            assert!(masked_fallback, "expected masked_fallback = true");
            assert_eq!(colour, [0x12, 0x34, 0x56, 0xff]);
        }
        other => panic!("expected Paint, got {:?}", other),
    }
}

#[test]
fn decode_draw_fill_non_op_put() {
    let brush = solid_brush(0x0012_3456);
    // 0x10 = OP_OR.
    let payload = build_draw_fill_payload(&brush, 0x10, 0, 0);

    match decode_draw_fill(&payload).expect("decode failed") {
        FillOutcome::SkipNonOpPut { rop } => {
            assert_eq!(rop, 0x10);
        }
        other => panic!("expected SkipNonOpPut, got {:?}", other),
    }
}

#[test]
fn decode_draw_fill_none_brush() {
    let brush = none_brush();
    let payload = build_draw_fill_payload(&brush, ropd::OP_PUT, 0, 0);

    match decode_draw_fill(&payload).expect("decode failed") {
        FillOutcome::SkipNoneBrush => {}
        other => panic!("expected SkipNoneBrush, got {:?}", other),
    }
}

// -------------------------------------------------------------------------
// decode_draw_solid_fill tests (DRAW_BLACKNESS / DRAW_WHITENESS)
// -------------------------------------------------------------------------

/// Build a DRAW_BLACKNESS / DRAW_WHITENESS payload:
///   DrawBase (21 bytes, clip_type=0, no clip rects)
///     + SpiceQMask (flags u8 + pos i32 i32 + bitmap_offset u32 = 13 bytes)
fn build_draw_solid_fill_payload(mask_flags: u8, mask_bitmap_offset: u32) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&0u32.to_le_bytes()); // surface_id
    v.extend_from_slice(&10u32.to_le_bytes()); // top
    v.extend_from_slice(&20u32.to_le_bytes()); // left
    v.extend_from_slice(&30u32.to_le_bytes()); // bottom
    v.extend_from_slice(&40u32.to_le_bytes()); // right
    v.push(0); // clip_type = SPICE_CLIP_TYPE_NONE

    v.push(mask_flags);
    v.extend_from_slice(&0i32.to_le_bytes()); // pos.x
    v.extend_from_slice(&0i32.to_le_bytes()); // pos.y
    v.extend_from_slice(&mask_bitmap_offset.to_le_bytes());

    v
}

#[test]
fn decode_draw_solid_fill_happy_path() {
    let payload = build_draw_solid_fill_payload(0, 0);
    match decode_draw_solid_fill(&payload).expect("decode failed") {
        SolidFillOutcome::Paint {
            base,
            masked_fallback,
        } => {
            assert!(!masked_fallback);
            assert_eq!(base.surface_id, 0);
            assert_eq!(base.bbox.top, 10);
            assert_eq!(base.bbox.left, 20);
            assert_eq!(base.bbox.bottom, 30);
            assert_eq!(base.bbox.right, 40);
        }
    }
}

#[test]
fn decode_draw_solid_fill_masked_fallback() {
    let payload = build_draw_solid_fill_payload(0, 0x200);
    match decode_draw_solid_fill(&payload).expect("decode failed") {
        SolidFillOutcome::Paint {
            masked_fallback, ..
        } => assert!(masked_fallback),
    }
}

#[test]
fn decode_draw_solid_fill_rejects_short_payload() {
    // 21 bytes of DrawBase but no SpiceQMask body.
    let mut v = Vec::new();
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.push(0);
    // 12 bytes of mask instead of 13.
    v.extend_from_slice(&[0u8; 12]);

    let result = decode_draw_solid_fill(&v);
    assert!(result.is_err(), "expected short-payload error");
}

// -------------------------------------------------------------------------
// decode_copy_bits tests
// -------------------------------------------------------------------------

/// Build a COPY_BITS payload:
///   DrawBase (21 bytes, clip_type=0, no clip rects)
///     + SpicePoint (i32 x, i32 y = 8 bytes)
fn build_copy_bits_payload(src_x: i32, src_y: i32) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&0u32.to_le_bytes()); // surface_id
    v.extend_from_slice(&50u32.to_le_bytes()); // top
    v.extend_from_slice(&100u32.to_le_bytes()); // left
    v.extend_from_slice(&70u32.to_le_bytes()); // bottom
    v.extend_from_slice(&200u32.to_le_bytes()); // right
    v.push(0); // clip_type = SPICE_CLIP_TYPE_NONE
    v.extend_from_slice(&src_x.to_le_bytes());
    v.extend_from_slice(&src_y.to_le_bytes());
    v
}

#[test]
fn decode_copy_bits_happy_path() {
    let payload = build_copy_bits_payload(15, 7);
    match decode_copy_bits(&payload).expect("decode failed") {
        CopyBitsOutcome::Copy { base, src_x, src_y } => {
            assert_eq!(src_x, 15);
            assert_eq!(src_y, 7);
            assert_eq!(base.surface_id, 0);
            assert_eq!(base.bbox.top, 50);
            assert_eq!(base.bbox.left, 100);
            assert_eq!(base.bbox.bottom, 70);
            assert_eq!(base.bbox.right, 200);
        }
    }
}

#[test]
fn decode_copy_bits_negative_src_clamped() {
    let payload = build_copy_bits_payload(-3, -2);
    match decode_copy_bits(&payload).expect("decode failed") {
        CopyBitsOutcome::Copy { src_x, src_y, .. } => {
            assert_eq!(src_x, 0);
            assert_eq!(src_y, 0);
        }
    }
}

#[test]
fn decode_copy_bits_rejects_short_payload() {
    // 21-byte DrawBase + only 7 bytes of SpicePoint (one byte short).
    let mut v = Vec::new();
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&0u32.to_le_bytes());
    v.push(0);
    v.extend_from_slice(&[0u8; 7]);

    let result = decode_copy_bits(&v);
    assert!(result.is_err(), "expected short-payload error");
}

// -------------------------------------------------------------------------
// decode_draw_blend tests
// -------------------------------------------------------------------------

/// Build a DRAW_BLEND payload = DrawBase (21 bytes, clip_type=0) +
/// SpiceCopy (36 bytes: src_bitmap + src_area + rop + scale + mask).
fn build_draw_blend_payload(rop_descriptor: u16) -> Vec<u8> {
    let mut v = Vec::new();
    // DrawBase
    v.extend_from_slice(&0u32.to_le_bytes()); // surface_id
    v.extend_from_slice(&10u32.to_le_bytes()); // top
    v.extend_from_slice(&20u32.to_le_bytes()); // left
    v.extend_from_slice(&30u32.to_le_bytes()); // bottom
    v.extend_from_slice(&40u32.to_le_bytes()); // right
    v.push(0); // clip_type = SPICE_CLIP_TYPE_NONE

    // SpiceCopy header
    v.extend_from_slice(&0x100u32.to_le_bytes()); // src_bitmap offset
    v.extend_from_slice(&1u32.to_le_bytes()); // src_top
    v.extend_from_slice(&2u32.to_le_bytes()); // src_left
    v.extend_from_slice(&3u32.to_le_bytes()); // src_bottom
    v.extend_from_slice(&4u32.to_le_bytes()); // src_right
    v.extend_from_slice(&rop_descriptor.to_le_bytes());
    v.push(0); // scale_mode
               // SpiceQMask (13 bytes)
    v.push(0); // flags
    v.extend_from_slice(&0i32.to_le_bytes()); // pos.x
    v.extend_from_slice(&0i32.to_le_bytes()); // pos.y
    v.extend_from_slice(&0u32.to_le_bytes()); // bitmap_offset

    v
}

#[test]
fn decode_draw_blend_happy_path_op_put() {
    let payload = build_draw_blend_payload(ropd::OP_PUT);
    match decode_draw_blend(&payload).expect("decode failed") {
        BlendOutcome::Paint {
            base,
            copy,
            fixed_len,
        } => {
            assert_eq!(base.surface_id, 0);
            assert_eq!(base.bbox.top, 10);
            assert_eq!(base.bbox.left, 20);
            assert_eq!(base.bbox.bottom, 30);
            assert_eq!(base.bbox.right, 40);
            assert_eq!(copy.src_bitmap, 0x100);
            assert_eq!(copy.src_area.top, 1);
            assert_eq!(copy.src_area.left, 2);
            assert_eq!(copy.src_area.bottom, 3);
            assert_eq!(copy.src_area.right, 4);
            assert_eq!(fixed_len, payload.len());
        }
        other => panic!("expected Paint, got {:?}", other),
    }
}

#[test]
fn decode_draw_blend_non_op_put_skips() {
    // 0x10 = OP_OR.
    let payload = build_draw_blend_payload(0x10);
    match decode_draw_blend(&payload).expect("decode failed") {
        BlendOutcome::SkipNonOpPut { rop } => assert_eq!(rop, 0x10),
        other => panic!("expected SkipNonOpPut, got {:?}", other),
    }
}

// -------------------------------------------------------------------------
// decode_draw_opaque tests
// -------------------------------------------------------------------------

/// Build a DRAW_OPAQUE payload = DrawBase (21 bytes, clip_type=0) +
/// SpiceOpaque (src_bitmap + src_area + SOLID brush + rop + scale + mask).
/// SOLID brush body is 4 bytes of colour, so the variable portion is
/// 5 bytes total (1-byte tag + 4-byte body).
fn build_draw_opaque_payload(rop_descriptor: u16) -> Vec<u8> {
    let mut v = Vec::new();
    // DrawBase
    v.extend_from_slice(&0u32.to_le_bytes()); // surface_id
    v.extend_from_slice(&10u32.to_le_bytes()); // top
    v.extend_from_slice(&20u32.to_le_bytes()); // left
    v.extend_from_slice(&30u32.to_le_bytes()); // bottom
    v.extend_from_slice(&40u32.to_le_bytes()); // right
    v.push(0); // clip_type = SPICE_CLIP_TYPE_NONE

    // SpiceOpaque: src_bitmap + src_area (20 bytes)
    v.extend_from_slice(&0x100u32.to_le_bytes()); // src_bitmap offset
    v.extend_from_slice(&1u32.to_le_bytes()); // src_top
    v.extend_from_slice(&2u32.to_le_bytes()); // src_left
    v.extend_from_slice(&3u32.to_le_bytes()); // src_bottom
    v.extend_from_slice(&4u32.to_le_bytes()); // src_right

    // SOLID brush (5 bytes: type + u32 colour).
    v.push(1); // brush type = SOLID
    v.extend_from_slice(&0u32.to_le_bytes()); // colour

    // rop + scale + mask.
    v.extend_from_slice(&rop_descriptor.to_le_bytes());
    v.push(0); // scale_mode
    v.push(0); // mask.flags
    v.extend_from_slice(&0i32.to_le_bytes()); // mask.pos.x
    v.extend_from_slice(&0i32.to_le_bytes()); // mask.pos.y
    v.extend_from_slice(&0u32.to_le_bytes()); // mask.bitmap_offset

    v
}

#[test]
fn decode_draw_opaque_happy_path_op_put() {
    let payload = build_draw_opaque_payload(ropd::OP_PUT);
    match decode_draw_opaque(&payload).expect("decode failed") {
        OpaqueOutcome::Paint {
            base,
            src_bitmap_offset,
            src_top,
            src_left,
            src_bottom,
            src_right,
        } => {
            assert_eq!(base.surface_id, 0);
            assert_eq!(base.bbox.top, 10);
            assert_eq!(base.bbox.left, 20);
            assert_eq!(base.bbox.bottom, 30);
            assert_eq!(base.bbox.right, 40);
            assert_eq!(src_bitmap_offset, 0x100);
            assert_eq!(src_top, 1);
            assert_eq!(src_left, 2);
            assert_eq!(src_bottom, 3);
            assert_eq!(src_right, 4);
        }
        other => panic!("expected Paint, got {:?}", other),
    }
}

#[test]
fn decode_draw_opaque_non_op_put_skips() {
    // 0x10 = OP_OR.
    let payload = build_draw_opaque_payload(0x10);
    match decode_draw_opaque(&payload).expect("decode failed") {
        OpaqueOutcome::SkipNonOpPut { rop } => assert_eq!(rop, 0x10),
        other => panic!("expected SkipNonOpPut, got {:?}", other),
    }
}

// -------------------------------------------------------------------------
// decode_draw_transparent tests
// -------------------------------------------------------------------------

/// Build a DRAW_TRANSPARENT payload: DrawBase (21 bytes, clip_type=0) +
/// SpiceTransparent (28 bytes: src_bitmap u32 + src_area 4×u32 +
/// src_color u32 + true_color u32).
fn build_draw_transparent_payload(src_color: u32) -> Vec<u8> {
    let mut v = Vec::new();
    // DrawBase
    v.extend_from_slice(&0u32.to_le_bytes()); // surface_id
    v.extend_from_slice(&10u32.to_le_bytes()); // top
    v.extend_from_slice(&20u32.to_le_bytes()); // left
    v.extend_from_slice(&30u32.to_le_bytes()); // bottom
    v.extend_from_slice(&40u32.to_le_bytes()); // right
    v.push(0); // clip_type = NONE

    // SpiceTransparent
    v.extend_from_slice(&0x100u32.to_le_bytes()); // src_bitmap
    v.extend_from_slice(&1u32.to_le_bytes()); // src_top
    v.extend_from_slice(&2u32.to_le_bytes()); // src_left
    v.extend_from_slice(&3u32.to_le_bytes()); // src_bottom
    v.extend_from_slice(&4u32.to_le_bytes()); // src_right
    v.extend_from_slice(&src_color.to_le_bytes()); // src_color (BGRX)
    v.extend_from_slice(&0u32.to_le_bytes()); // true_color (deprecated; ignored)

    v
}

#[test]
fn decode_draw_transparent_converts_bgrx_to_rgba() {
    // src_color = 0x00AB_CDEF → wire bytes [EF, CD, AB, 00]
    // RGBA conversion = R=0xAB, G=0xCD, B=0xEF, A=0xFF.
    let payload = build_draw_transparent_payload(0x00AB_CDEF);
    match decode_draw_transparent(&payload).expect("decode failed") {
        TransparentOutcome::Paint {
            base,
            chroma_rgba,
            src_bitmap_offset,
            src_top,
            src_left,
            src_bottom,
            src_right,
        } => {
            assert_eq!(chroma_rgba, [0xAB, 0xCD, 0xEF, 0xFF]);
            assert_eq!(base.surface_id, 0);
            assert_eq!(base.bbox.top, 10);
            assert_eq!(src_bitmap_offset, 0x100);
            assert_eq!(src_top, 1);
            assert_eq!(src_left, 2);
            assert_eq!(src_bottom, 3);
            assert_eq!(src_right, 4);
        }
    }
}

// -------------------------------------------------------------------------
// decode_draw_alpha_blend tests
// -------------------------------------------------------------------------

/// Build a DRAW_ALPHA_BLEND payload: DrawBase (21 bytes) +
/// SpiceAlphaBlend (22 bytes: alpha_flags u8 + alpha u8 +
/// src_bitmap u32 + src_area 4×u32).
fn build_draw_alpha_blend_payload(alpha: u8, alpha_flags: u8) -> Vec<u8> {
    let mut v = Vec::new();
    // DrawBase
    v.extend_from_slice(&0u32.to_le_bytes()); // surface_id
    v.extend_from_slice(&10u32.to_le_bytes()); // top
    v.extend_from_slice(&20u32.to_le_bytes()); // left
    v.extend_from_slice(&30u32.to_le_bytes()); // bottom
    v.extend_from_slice(&40u32.to_le_bytes()); // right
    v.push(0); // clip_type = NONE

    // SpiceAlphaBlend
    v.push(alpha_flags);
    v.push(alpha);
    v.extend_from_slice(&0x200u32.to_le_bytes()); // src_bitmap
    v.extend_from_slice(&1u32.to_le_bytes()); // src_top
    v.extend_from_slice(&2u32.to_le_bytes()); // src_left
    v.extend_from_slice(&3u32.to_le_bytes()); // src_bottom
    v.extend_from_slice(&4u32.to_le_bytes()); // src_right

    v
}

#[test]
fn decode_draw_alpha_blend_happy_path() {
    let payload = build_draw_alpha_blend_payload(128, 0);
    let AlphaBlend {
        base,
        alpha,
        alpha_flags,
        src_bitmap_offset,
        ..
    } = decode_draw_alpha_blend(&payload).expect("decode failed");
    assert_eq!(alpha, 128);
    assert_eq!(alpha_flags, 0);
    assert_eq!(base.surface_id, 0);
    assert_eq!(src_bitmap_offset, 0x200);
}

#[test]
fn decode_draw_alpha_blend_carries_alpha_flags() {
    // alpha_flags != 0 is surfaced so that the handler
    // can warn_once and still paint. The decoder does not skip.
    let payload = build_draw_alpha_blend_payload(128, 0x02);
    let AlphaBlend {
        alpha, alpha_flags, ..
    } = decode_draw_alpha_blend(&payload).expect("decode failed");
    assert_eq!(alpha, 128);
    assert_eq!(alpha_flags, 0x02);
}
