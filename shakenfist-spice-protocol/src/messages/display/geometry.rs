//! Geometry, clipping and the header that opens every draw message.

use crate::constants::clip_type;
use crate::messages::WireType;
use crate::reader::{BoundedReader, LinkError};

/// spice.proto `Rect`: four signed edges, in wire order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rect {
    pub top: i32,
    pub left: i32,
    pub bottom: i32,
    pub right: i32,
}

impl Rect {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 16;
}

impl WireType for Rect {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(Rect {
            top: r.read_i32()?,
            left: r.read_i32()?,
            bottom: r.read_i32()?,
            right: r.read_i32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        for v in [self.top, self.left, self.bottom, self.right] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// spice.proto `Clip`: a `clip_type::*` byte, then, for `RECTS` only, a
/// `u32` count and that many [`Rect`]s inline.
///
/// `rects` is empty unless `clip_type` is `RECTS`. The reader keeps that
/// invariant; a value built by hand must keep it too, or it will not read
/// back as written. An unknown clip type is kept, with no rectangles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Clip {
    pub clip_type: u8,
    pub rects: Vec<Rect>,
}

impl Clip {
    /// No clipping (`clip_type::NONE`).
    #[must_use]
    pub fn none() -> Self {
        Clip::default()
    }

    /// Clip to `rects` (`clip_type::RECTS`).
    #[must_use]
    pub fn rects(rects: Vec<Rect>) -> Self {
        Clip {
            clip_type: clip_type::RECTS,
            rects,
        }
    }
}

impl WireType for Clip {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        let clip_type = r.read_u8()?;
        let mut rects = Vec::new();
        if clip_type == clip_type::RECTS {
            let count = r.read_u32()? as usize;
            r.check_count("num_rects", count, Rect::SIZE)?;
            rects.reserve(count);
            for _ in 0..count {
                rects.push(Rect::read(r)?);
            }
        }
        Ok(Clip { clip_type, rects })
    }

    fn write(&self, out: &mut Vec<u8>) {
        debug_assert!(
            self.clip_type == clip_type::RECTS || self.rects.is_empty(),
            "only a RECTS clip carries rectangles"
        );
        out.push(self.clip_type);
        if self.clip_type == clip_type::RECTS {
            out.extend_from_slice(&(self.rects.len() as u32).to_le_bytes());
            for rect in &self.rects {
                rect.write(out);
            }
        }
    }
}

/// spice.proto `DisplayBase` (`SpiceMsgDisplayBase`): the surface, bounding
/// box and clip that open every draw message (DRAW_COPY, DRAW_FILL,
/// COPY_BITS, DRAW_BLACKNESS, ...).
///
/// The draw-specific body starts where the reader stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawBase {
    pub surface_id: u32,
    /// spice.proto's `box`.
    pub bbox: Rect,
    pub clip: Clip,
}

impl DrawBase {
    /// The size with no clip rectangles.
    pub const MIN_SIZE: usize = 4 + Rect::SIZE + 1;
}

impl WireType for DrawBase {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(DrawBase {
            surface_id: r.read_u32()?,
            bbox: Rect::read(r)?,
            clip: Clip::read(r)?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.surface_id.to_le_bytes());
        self.bbox.write(out);
        self.clip.write(out);
    }
}

/// 2D point with signed 32-bit coordinates (spice.proto `Point`).
///
/// Used both by `SpiceQMask.pos` and by COPY_BITS's `src_pos`. Both are
/// declared as `int32_t` in the upstream SPICE headers; we preserve the
/// sign in the parser and let call sites handle negatives defensively.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpicePoint {
    pub x: i32,
    pub y: i32,
}

impl SpicePoint {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 8;
}

impl WireType for SpicePoint {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(SpicePoint {
            x: r.read_i32()?,
            y: r.read_i32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.x.to_le_bytes());
        out.extend_from_slice(&self.y.to_le_bytes());
    }
}

/// Optional mask bitmap applied to a draw op (spice.proto `QMask`).
///
/// Wire layout: flags (1, `mask_flags::*`) + pos (SpicePoint, 8) +
/// bitmap_offset (4) = 13 bytes. `bitmap_offset` is an offset from the
/// start of the message body, and 0 means the mask is null; the reader
/// preserves it and leaves interpretation to callers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpiceQMask {
    pub flags: u8,
    pub pos: SpicePoint,
    pub bitmap_offset: u32,
}

impl SpiceQMask {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 13;
}

impl WireType for SpiceQMask {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(SpiceQMask {
            flags: r.read_u8()?,
            pos: SpicePoint::read(r)?,
            bitmap_offset: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.flags);
        self.pos.write(out);
        out.extend_from_slice(&self.bitmap_offset.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{le32, rect};
    use super::*;
    use crate::messages::assert_round_trip;

    // --- Geometry and DrawBase tests ---

    #[test]
    fn rect_and_clip_round_trip() {
        assert_round_trip(&Rect {
            top: -1,
            left: i32::MIN,
            bottom: i32::MAX,
            right: 0,
        });
        assert_round_trip(&Clip::none());
        assert_round_trip(&Clip::rects(Vec::new()));
        assert_round_trip(&Clip::rects(vec![rect(1, 2, 3, 4), rect(-5, -6, 7, 8)]));
        // An unknown clip type survives, and carries no rectangles.
        assert_round_trip(&Clip {
            clip_type: 9,
            rects: Vec::new(),
        });
    }

    #[test]
    fn clip_count_beyond_body_is_error() {
        let mut data = vec![clip_type::RECTS];
        data.extend_from_slice(&u32::MAX.to_le_bytes());
        data.extend_from_slice(&[0u8; 16]);
        assert_eq!(
            Clip::decode(&data),
            Err(LinkError::TooLarge {
                what: "num_rects",
                value: u32::MAX as usize,
                max: 1,
            })
        );
    }

    #[test]
    fn draw_base_round_trips() {
        assert_round_trip(&DrawBase {
            surface_id: 1,
            bbox: rect(10, 20, 30, 40),
            clip: Clip::none(),
        });
        assert_round_trip(&DrawBase {
            surface_id: u32::MAX,
            bbox: rect(-10, -20, 30, 40),
            clip: Clip::rects(vec![rect(1, 2, 3, 4)]),
        });
    }

    #[test]
    fn draw_base_decodes_spice_proto_layout() {
        // spice.proto DisplayBase: uint32 surface_id; Rect box (top, left,
        // bottom, right, each int32); Clip (type, then for RECTS a uint32
        // count and the rects).
        let mut data = le32(&[5, 0, 0, 100, 200]);
        data.push(clip_type::RECTS);
        data.extend_from_slice(&le32(&[2, 1, 2, 3, 4]));
        data.extend_from_slice(&(-5i32).to_le_bytes());
        data.extend_from_slice(&le32(&[6, 7, 8]));
        data.push(0xff); // the draw body starts here
        assert_eq!(data.len(), 58);

        let mut r = BoundedReader::new(&data);
        let base = DrawBase::read(&mut r).expect("decodes");
        assert_eq!(
            base,
            DrawBase {
                surface_id: 5,
                bbox: rect(0, 0, 100, 200),
                clip: Clip::rects(vec![rect(1, 2, 3, 4), rect(-5, 6, 7, 8)]),
            }
        );
        assert_eq!(r.position(), 57, "the reader stops where the body starts");

        let mut minimal = le32(&[1, 10, 20, 30, 40]);
        minimal.push(clip_type::NONE);
        assert_eq!(minimal.len(), DrawBase::MIN_SIZE);
        assert_eq!(
            DrawBase::decode(&minimal).expect("decodes").bbox,
            rect(10, 20, 30, 40)
        );
        assert!(DrawBase::decode(&minimal[..20]).is_err());
        // A RECTS clip whose rectangles are cut short.
        assert!(DrawBase::decode(&data[..56]).is_err());
    }

    // --- SpicePoint and SpiceQMask tests ---

    #[test]
    fn spice_point_and_qmask_round_trip() {
        assert_round_trip(&SpicePoint { x: -7, y: 42 });
        assert_round_trip(&SpiceQMask {
            flags: 1,
            pos: SpicePoint { x: 10, y: -20 },
            bitmap_offset: 0x1000,
        });
    }

    #[test]
    fn spice_point_decodes_signed_coordinates() {
        let mut data = (-7i32).to_le_bytes().to_vec();
        data.extend_from_slice(&42i32.to_le_bytes());
        assert_eq!(
            SpicePoint::decode(&data).expect("decodes"),
            SpicePoint { x: -7, y: 42 }
        );
        assert!(SpicePoint::decode(&data[..7]).is_err());
    }

    #[test]
    fn spice_qmask_decodes_spice_proto_layout() {
        // flags (1) + pos (2 x int32) + bitmap offset (uint32) = 13 bytes.
        let mut data = vec![1u8];
        data.extend_from_slice(&le32(&[10, 20, 0x1000]));
        assert_eq!(
            SpiceQMask::decode(&data).expect("decodes"),
            SpiceQMask {
                flags: 1,
                pos: SpicePoint { x: 10, y: 20 },
                bitmap_offset: 0x1000,
            }
        );
        assert!(SpiceQMask::decode(&data[..12]).is_err());
    }
}
