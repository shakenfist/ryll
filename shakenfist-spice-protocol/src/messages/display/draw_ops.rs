//! Brushes and the draw bodies other than DRAW_COPY's and DRAW_BLEND's.

use super::{SpicePoint, SpiceQMask};
use crate::messages::WireType;
use byteorder::{LittleEndian, ReadBytesExt};
use std::io::{self, Cursor};

/// Tagged-union brush (SpiceBrush in draw.h).
///
/// Wire format: 1-byte type tag followed by a type-dependent body.
/// * type=0 (NONE): no body.
/// * type=1 (SOLID): u32 colour (BGRX).
/// * type=2 (PATTERN): u64 pat_bitmap_offset + SpicePoint pos (16 bytes).
#[derive(Debug, Clone)]
pub enum SpiceBrush {
    None,
    Solid {
        color: u32,
    },
    Pattern {
        pat_bitmap_offset: u64,
        pos: SpicePoint,
    },
}

impl SpiceBrush {
    /// Parse a brush. Returns the brush and the number of bytes
    /// consumed (1 for the type tag + body size).
    pub fn read(data: &[u8]) -> io::Result<(Self, usize)> {
        if data.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Not enough data for SpiceBrush",
            ));
        }

        let brush_type = data[0];
        match brush_type {
            crate::constants::brush::NONE => Ok((SpiceBrush::None, 1)),
            crate::constants::brush::SOLID => {
                if data.len() < 1 + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Not enough data for SpiceBrush",
                    ));
                }
                let mut cursor = Cursor::new(&data[1..]);
                let color = cursor.read_u32::<LittleEndian>()?;
                Ok((SpiceBrush::Solid { color }, 1 + 4))
            }
            crate::constants::brush::PATTERN => {
                if data.len() < 1 + 16 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Not enough data for SpiceBrush",
                    ));
                }
                let mut cursor = Cursor::new(&data[1..]);
                let pat_bitmap_offset = cursor.read_u64::<LittleEndian>()?;
                let pos = SpicePoint::decode(&data[1 + 8..1 + 16])?;
                Ok((
                    SpiceBrush::Pattern {
                        pat_bitmap_offset,
                        pos,
                    },
                    1 + 16,
                ))
            }
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Unknown SpiceBrush type: {}", other),
            )),
        }
    }
}

/// DRAW_FILL body (SpiceFill in draw.h).
///
/// Wire layout: brush (variable) + rop_descriptor (u16) + mask
/// (SpiceQMask, 13 bytes).
#[derive(Debug, Clone)]
pub struct SpiceFill {
    pub brush: SpiceBrush,
    pub rop_descriptor: u16,
    pub mask: SpiceQMask,
}

impl SpiceFill {
    /// Parse a fill. Returns the struct and total bytes consumed so
    /// the caller can locate any trailing bitmap bytes referenced by
    /// the brush or mask.
    pub fn read(data: &[u8]) -> io::Result<(Self, usize)> {
        let (brush, brush_len) = SpiceBrush::read(data)?;

        let after_brush = brush_len;
        if data.len() < after_brush + 2 + SpiceQMask::SIZE {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Not enough data for SpiceFill",
            ));
        }

        let mut cursor = Cursor::new(&data[after_brush..after_brush + 2]);
        let rop_descriptor = cursor.read_u16::<LittleEndian>()?;

        let mask_start = after_brush + 2;
        let mask = SpiceQMask::decode(&data[mask_start..mask_start + SpiceQMask::SIZE])?;

        let total = mask_start + SpiceQMask::SIZE;
        Ok((
            SpiceFill {
                brush,
                rop_descriptor,
                mask,
            },
            total,
        ))
    }
}

/// DRAW_BLACKNESS body (SpiceBlackness in draw.h).
///
/// DRAW_WHITENESS and DRAW_INVERS share the identical wire payload,
/// so they are provided as type aliases below.
#[derive(Debug, Clone)]
pub struct SpiceBlackness {
    pub mask: SpiceQMask,
}

impl SpiceBlackness {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = SpiceQMask::SIZE;

    pub fn read(data: &[u8]) -> io::Result<Self> {
        if data.len() < Self::SIZE {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Not enough data for SpiceBlackness",
            ));
        }
        let mask = SpiceQMask::decode(&data[..SpiceQMask::SIZE])?;
        Ok(SpiceBlackness { mask })
    }
}

/// Alias for `SpiceBlackness` — DRAW_WHITENESS has the identical
/// wire payload (just a SpiceQMask).
pub type SpiceWhiteness = SpiceBlackness;

/// Alias for `SpiceBlackness` — DRAW_INVERS has the identical wire
/// payload (just a SpiceQMask).
pub type SpiceInvers = SpiceBlackness;

/// DRAW_OPAQUE body (SpiceOpaque in draw.h).
///
/// Wire layout: src_bitmap (u32) + src_area (SpiceRect: 4*u32) +
/// brush (variable) + rop_descriptor (u16) + scale_mode (u8) + mask
/// (13 bytes). `src_bitmap` is a byte offset into the surrounding
/// message payload (same convention as `SpiceCopy.src_bitmap`);
/// image-payload decode is not implemented.
#[derive(Debug, Clone)]
pub struct SpiceOpaque {
    pub src_bitmap: u32,
    pub src_top: u32,
    pub src_left: u32,
    pub src_bottom: u32,
    pub src_right: u32,
    pub brush: SpiceBrush,
    pub rop_descriptor: u16,
    pub scale_mode: u8,
    pub mask: SpiceQMask,
}

impl SpiceOpaque {
    /// Parse an opaque draw. Returns the struct and total bytes
    /// consumed.
    pub fn read(data: &[u8]) -> io::Result<(Self, usize)> {
        // Fixed preamble: src_bitmap (4) + src_area (16) = 20 bytes.
        if data.len() < 20 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Not enough data for SpiceOpaque",
            ));
        }

        let mut cursor = Cursor::new(&data[..20]);
        let src_bitmap = cursor.read_u32::<LittleEndian>()?;
        let src_top = cursor.read_u32::<LittleEndian>()?;
        let src_left = cursor.read_u32::<LittleEndian>()?;
        let src_bottom = cursor.read_u32::<LittleEndian>()?;
        let src_right = cursor.read_u32::<LittleEndian>()?;

        let (brush, brush_len) = SpiceBrush::read(&data[20..])?;
        let after_brush = 20 + brush_len;

        if data.len() < after_brush + 2 + 1 + SpiceQMask::SIZE {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Not enough data for SpiceOpaque",
            ));
        }

        let mut cursor = Cursor::new(&data[after_brush..after_brush + 3]);
        let rop_descriptor = cursor.read_u16::<LittleEndian>()?;
        let scale_mode = cursor.read_u8()?;

        let mask_start = after_brush + 3;
        let mask = SpiceQMask::decode(&data[mask_start..mask_start + SpiceQMask::SIZE])?;

        let total = mask_start + SpiceQMask::SIZE;
        Ok((
            SpiceOpaque {
                src_bitmap,
                src_top,
                src_left,
                src_bottom,
                src_right,
                brush,
                rop_descriptor,
                scale_mode,
                mask,
            },
            total,
        ))
    }
}

/// DRAW_TRANSPARENT body (SpiceTransparent in draw.h).
///
/// Wire layout: src_bitmap (u32) + src_area (4*u32) + src_color
/// (u32, BGRX) + true_color (u32, BGRX). Total 28 bytes.
#[derive(Debug, Clone)]
pub struct SpiceTransparent {
    pub src_bitmap: u32,
    pub src_top: u32,
    pub src_left: u32,
    pub src_bottom: u32,
    pub src_right: u32,
    pub src_color: u32,
    pub true_color: u32,
}

impl SpiceTransparent {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 28;

    pub fn read(data: &[u8]) -> io::Result<Self> {
        if data.len() < Self::SIZE {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Not enough data for SpiceTransparent",
            ));
        }

        let mut cursor = Cursor::new(data);
        let src_bitmap = cursor.read_u32::<LittleEndian>()?;
        let src_top = cursor.read_u32::<LittleEndian>()?;
        let src_left = cursor.read_u32::<LittleEndian>()?;
        let src_bottom = cursor.read_u32::<LittleEndian>()?;
        let src_right = cursor.read_u32::<LittleEndian>()?;
        let src_color = cursor.read_u32::<LittleEndian>()?;
        let true_color = cursor.read_u32::<LittleEndian>()?;

        Ok(SpiceTransparent {
            src_bitmap,
            src_top,
            src_left,
            src_bottom,
            src_right,
            src_color,
            true_color,
        })
    }
}

/// DRAW_ALPHA_BLEND body (SpiceAlphaBlend in draw.h).
///
/// Wire layout: alpha_flags (u8), alpha (u8), src_bitmap (u32) and
/// src_area (4*u32). Total 22 bytes.
#[derive(Debug, Clone)]
pub struct SpiceAlphaBlend {
    pub alpha_flags: u8,
    pub alpha: u8,
    pub src_bitmap: u32,
    pub src_top: u32,
    pub src_left: u32,
    pub src_bottom: u32,
    pub src_right: u32,
}

impl SpiceAlphaBlend {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 22;

    pub fn read(data: &[u8]) -> io::Result<Self> {
        if data.len() < Self::SIZE {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Not enough data for SpiceAlphaBlend",
            ));
        }

        let mut cursor = Cursor::new(data);
        let alpha_flags = cursor.read_u8()?;
        let alpha = cursor.read_u8()?;
        let src_bitmap = cursor.read_u32::<LittleEndian>()?;
        let src_top = cursor.read_u32::<LittleEndian>()?;
        let src_left = cursor.read_u32::<LittleEndian>()?;
        let src_bottom = cursor.read_u32::<LittleEndian>()?;
        let src_right = cursor.read_u32::<LittleEndian>()?;

        Ok(SpiceAlphaBlend {
            alpha_flags,
            alpha,
            src_bitmap,
            src_top,
            src_left,
            src_bottom,
            src_right,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- SpiceBrush tests ---

    #[test]
    fn test_spice_brush_none() {
        // type = 0 (NONE), no body
        let data = vec![0u8];
        let (brush, consumed) = SpiceBrush::read(&data).expect("SpiceBrush NONE read failed");
        assert!(matches!(brush, SpiceBrush::None));
        assert_eq!(consumed, 1);
    }

    #[test]
    fn test_spice_brush_solid() {
        let mut data = Vec::new();
        // type = 1 (SOLID)
        data.push(1u8);
        // color = 0x11223344 (u32 LE BGRX)
        data.extend_from_slice(&0x1122_3344u32.to_le_bytes());

        assert_eq!(data.len(), 5);

        let (brush, consumed) = SpiceBrush::read(&data).expect("SpiceBrush SOLID read failed");
        match brush {
            SpiceBrush::Solid { color } => assert_eq!(color, 0x1122_3344),
            other => panic!("Expected Solid variant, got {:?}", other),
        }
        assert_eq!(consumed, 5);
    }

    #[test]
    fn test_spice_brush_pattern() {
        let mut data = Vec::new();
        // type = 2 (PATTERN)
        data.push(2u8);
        // pat_bitmap_offset = 0xDEADBEEF (u64 LE)
        data.extend_from_slice(&0xDEAD_BEEFu64.to_le_bytes());
        // pos.x = 3, pos.y = -4 (i32 LE each)
        data.extend_from_slice(&3i32.to_le_bytes());
        data.extend_from_slice(&(-4i32).to_le_bytes());

        assert_eq!(data.len(), 17);

        let (brush, consumed) = SpiceBrush::read(&data).expect("SpiceBrush PATTERN read failed");
        match brush {
            SpiceBrush::Pattern {
                pat_bitmap_offset,
                pos,
            } => {
                assert_eq!(pat_bitmap_offset, 0xDEAD_BEEF);
                assert_eq!(pos.x, 3);
                assert_eq!(pos.y, -4);
            }
            other => panic!("Expected Pattern variant, got {:?}", other),
        }
        assert_eq!(consumed, 17);
    }

    #[test]
    fn test_spice_brush_unknown_type() {
        // type = 99 — not 0/1/2
        let data = vec![99u8];
        let result = SpiceBrush::read(&data);
        let err = result.expect_err("Expected InvalidData for unknown brush type");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    // --- SpiceFill tests ---

    #[test]
    fn test_spice_fill_solid_brush() {
        let mut data = Vec::new();
        // brush: type=1 (SOLID), color=0xAABBCCDD — 5 bytes
        data.push(1u8);
        data.extend_from_slice(&0xAABB_CCDDu32.to_le_bytes());
        // rop_descriptor = 0x000C (u16) — 2 bytes
        data.extend_from_slice(&0x000Cu16.to_le_bytes());
        // mask: flags=0, pos=(0,0), bitmap_offset=0 — 13 bytes
        data.push(0u8);
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());

        // Expected: 5 + 2 + 13 = 20 bytes
        assert_eq!(data.len(), 20);

        let (fill, consumed) = SpiceFill::read(&data).expect("SpiceFill SOLID read failed");
        match fill.brush {
            SpiceBrush::Solid { color } => assert_eq!(color, 0xAABB_CCDD),
            other => panic!("Expected Solid brush, got {:?}", other),
        }
        assert_eq!(fill.rop_descriptor, 0x000C);
        assert_eq!(fill.mask.flags, 0);
        assert_eq!(fill.mask.bitmap_offset, 0);
        assert_eq!(consumed, 20);
    }

    #[test]
    fn test_spice_fill_pattern_brush() {
        let mut data = Vec::new();
        // brush: type=2 (PATTERN), pat_bitmap_offset=0x40, pos=(1,2)
        // — 17 bytes
        data.push(2u8);
        data.extend_from_slice(&0x40u64.to_le_bytes());
        data.extend_from_slice(&1i32.to_le_bytes());
        data.extend_from_slice(&2i32.to_le_bytes());
        // rop_descriptor = 0x00CC — 2 bytes
        data.extend_from_slice(&0x00CCu16.to_le_bytes());
        // mask: flags=1, pos=(5,6), bitmap_offset=0x80 — 13 bytes
        data.push(1u8);
        data.extend_from_slice(&5i32.to_le_bytes());
        data.extend_from_slice(&6i32.to_le_bytes());
        data.extend_from_slice(&0x80u32.to_le_bytes());

        // Expected: 17 + 2 + 13 = 32 bytes
        assert_eq!(data.len(), 32);

        let (fill, consumed) = SpiceFill::read(&data).expect("SpiceFill PATTERN read failed");
        match fill.brush {
            SpiceBrush::Pattern {
                pat_bitmap_offset,
                pos,
            } => {
                assert_eq!(pat_bitmap_offset, 0x40);
                assert_eq!(pos.x, 1);
                assert_eq!(pos.y, 2);
            }
            other => panic!("Expected Pattern brush, got {:?}", other),
        }
        assert_eq!(fill.rop_descriptor, 0x00CC);
        assert_eq!(fill.mask.flags, 1);
        assert_eq!(fill.mask.pos.x, 5);
        assert_eq!(fill.mask.pos.y, 6);
        assert_eq!(fill.mask.bitmap_offset, 0x80);
        assert_eq!(consumed, 32);
    }

    // --- SpiceBlackness tests (shared with Whiteness/Invers aliases) ---

    #[test]
    fn test_spice_blackness_valid() {
        let mut data = Vec::new();
        // mask: flags=0, pos=(7,8), bitmap_offset=0 — 13 bytes
        data.push(0u8);
        data.extend_from_slice(&7i32.to_le_bytes());
        data.extend_from_slice(&8i32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());

        assert_eq!(data.len(), 13);

        let blackness = SpiceBlackness::read(&data).expect("SpiceBlackness valid read failed");
        assert_eq!(blackness.mask.flags, 0);
        assert_eq!(blackness.mask.pos.x, 7);
        assert_eq!(blackness.mask.pos.y, 8);
        assert_eq!(blackness.mask.bitmap_offset, 0);
    }

    #[test]
    fn test_spice_blackness_too_short() {
        // 12 bytes (one short of the 13-byte SpiceQMask body).
        let data = vec![0u8; 12];
        let result = SpiceBlackness::read(&data);
        assert!(
            matches!(result, Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof, got {:?}",
            result
        );
    }

    // --- SpiceFill too-short --

    #[test]
    fn test_spice_fill_too_short() {
        // Brush::None is a 1-byte tag; rop_descriptor is 2 bytes; mask is
        // 13 bytes. A 10-byte payload (brush + rop + 7 bytes of mask) is
        // short enough that the mask parse must fail.
        let mut data = Vec::new();
        data.push(crate::constants::brush::NONE); // 1
        data.extend_from_slice(&0u16.to_le_bytes()); // 2
        data.extend_from_slice(&[0u8; 7]); // 7 (mask needs 13)

        let result = SpiceFill::read(&data);
        assert!(
            matches!(result, Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof, got {:?}",
            result
        );
    }

    // --- SpiceOpaque tests ---

    #[test]
    fn test_spice_opaque_solid_brush() {
        let mut data = Vec::new();
        // src_bitmap = 0x100 (offset 0)
        data.extend_from_slice(&0x100u32.to_le_bytes());
        // src_area: top=10, left=20, bottom=30, right=40 (offsets 4..20)
        data.extend_from_slice(&10u32.to_le_bytes());
        data.extend_from_slice(&20u32.to_le_bytes());
        data.extend_from_slice(&30u32.to_le_bytes());
        data.extend_from_slice(&40u32.to_le_bytes());
        // brush: SOLID, colour=0x11223344 — 5 bytes (offsets 20..25)
        data.push(1u8);
        data.extend_from_slice(&0x1122_3344u32.to_le_bytes());
        // rop_descriptor = 0x000C (offset 25..27)
        data.extend_from_slice(&0x000Cu16.to_le_bytes());
        // scale_mode = 0 (offset 27)
        data.push(0u8);
        // mask: flags=0, pos=(0,0), bitmap_offset=0 — 13 bytes (offsets 28..41)
        data.push(0u8);
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());

        // Expected: 4 + 16 + 5 + 2 + 1 + 13 = 41 bytes
        assert_eq!(data.len(), 41);

        let (opaque, consumed) = SpiceOpaque::read(&data).expect("SpiceOpaque SOLID read failed");
        assert_eq!(opaque.src_bitmap, 0x100);
        assert_eq!(opaque.src_top, 10);
        assert_eq!(opaque.src_left, 20);
        assert_eq!(opaque.src_bottom, 30);
        assert_eq!(opaque.src_right, 40);
        match opaque.brush {
            SpiceBrush::Solid { color } => assert_eq!(color, 0x1122_3344),
            other => panic!("Expected Solid brush, got {:?}", other),
        }
        assert_eq!(opaque.rop_descriptor, 0x000C);
        assert_eq!(opaque.scale_mode, 0);
        assert_eq!(opaque.mask.flags, 0);
        assert_eq!(opaque.mask.bitmap_offset, 0);
        assert_eq!(consumed, 41);
    }

    #[test]
    fn test_spice_opaque_too_short() {
        // 19 bytes — shorter than the 20-byte fixed preamble
        // (src_bitmap u32 + src_area 4×u32).
        let data = vec![0u8; 19];
        let result = SpiceOpaque::read(&data);
        assert!(
            matches!(result, Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof, got {:?}",
            result
        );
    }

    // --- SpiceTransparent tests ---

    #[test]
    fn test_spice_transparent_valid() {
        let mut data = Vec::new();
        // src_bitmap = 0x200 (offset 0)
        data.extend_from_slice(&0x200u32.to_le_bytes());
        // src_area: top=1, left=2, bottom=3, right=4 (offsets 4..20)
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&2u32.to_le_bytes());
        data.extend_from_slice(&3u32.to_le_bytes());
        data.extend_from_slice(&4u32.to_le_bytes());
        // src_color = 0xAABBCCDD (offset 20..24)
        data.extend_from_slice(&0xAABB_CCDDu32.to_le_bytes());
        // true_color = 0x11223344 (offset 24..28)
        data.extend_from_slice(&0x1122_3344u32.to_le_bytes());

        assert_eq!(data.len(), 28);

        let t = SpiceTransparent::read(&data).expect("SpiceTransparent valid read failed");
        assert_eq!(t.src_bitmap, 0x200);
        assert_eq!(t.src_top, 1);
        assert_eq!(t.src_left, 2);
        assert_eq!(t.src_bottom, 3);
        assert_eq!(t.src_right, 4);
        assert_eq!(t.src_color, 0xAABB_CCDD);
        assert_eq!(t.true_color, 0x1122_3344);
    }

    #[test]
    fn test_spice_transparent_too_short() {
        let data = vec![0u8; 27]; // one byte short of the 28-byte minimum
        let result = SpiceTransparent::read(&data);
        assert!(
            result.is_err(),
            "Expected error for too-short SpiceTransparent input"
        );
    }

    // --- SpiceAlphaBlend tests ---

    #[test]
    fn test_spice_alpha_blend_valid() {
        let mut data = Vec::new();
        // alpha_flags = 0x01 (flags8, offset 0)
        data.push(0x01);
        // alpha = 128 (u8, offset 1)
        data.push(128u8);
        // src_bitmap = 0x300 (u32, offset 2..6)
        data.extend_from_slice(&0x300u32.to_le_bytes());
        // src_area: top=5, left=6, bottom=7, right=8 (offsets 6..22)
        data.extend_from_slice(&5u32.to_le_bytes());
        data.extend_from_slice(&6u32.to_le_bytes());
        data.extend_from_slice(&7u32.to_le_bytes());
        data.extend_from_slice(&8u32.to_le_bytes());

        assert_eq!(data.len(), 22);

        let ab = SpiceAlphaBlend::read(&data).expect("SpiceAlphaBlend valid read failed");
        assert_eq!(ab.alpha_flags, 0x01);
        assert_eq!(ab.alpha, 128);
        assert_eq!(ab.src_bitmap, 0x300);
        assert_eq!(ab.src_top, 5);
        assert_eq!(ab.src_left, 6);
        assert_eq!(ab.src_bottom, 7);
        assert_eq!(ab.src_right, 8);
    }

    #[test]
    fn test_spice_alpha_blend_too_short() {
        let data = vec![0u8; 21]; // one byte short of the 22-byte minimum
        let result = SpiceAlphaBlend::read(&data);
        assert!(
            result.is_err(),
            "Expected error for too-short SpiceAlphaBlend input"
        );
    }
}
