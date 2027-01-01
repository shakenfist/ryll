//! DRAW_COPY and DRAW_BLEND, on the wire and with their images resolved.

use super::{BitmapPalette, DrawBase, ImagePayload, Rect, SpiceImage, SpicePoint, SpiceQMask};
use crate::constants::{image_scale_mode, ropd};
use crate::messages::WireType;
use crate::reader::{BoundedReader, LinkError};

/// The bytes an image pointer in a draw message addresses: from `offset`
/// to the next pointer after it in `pointers`, or to the end of `body`.
///
/// `body` is the whole message body, which offsets are measured from, and
/// `fixed_len` the length of the message's fixed fields. A null (0)
/// pointer gives `None`.
///
/// spice-server appends each pointee after the fixed fields, in pointer
/// order (`marshaller.c`, `spice_marshaller_get_ptr_submarshaller`), so
/// one image's bytes end where the next begins.
fn pointee<'a>(
    body: &'a [u8],
    fixed_len: usize,
    offset: u32,
    pointers: &[u32],
) -> Result<Option<BoundedReader<'a>>, LinkError> {
    if offset == 0 {
        return Ok(None);
    }
    let offset = offset as usize;
    if offset < fixed_len {
        return Err(LinkError::PointerIntoFixedPart { offset, fixed_len });
    }
    let end = pointers
        .iter()
        .map(|&p| p as usize)
        .filter(|&p| p > offset)
        .min()
        .unwrap_or(body.len())
        .min(body.len());
    let len = end.saturating_sub(offset);
    BoundedReader::new(body).sub_reader(offset, len).map(Some)
}

/// spice.proto `Copy`, the body of DRAW_COPY after its [`DrawBase`], as it
/// is on the wire. DRAW_BLEND's `Blend` is the same struct.
///
/// `src_bitmap` and `mask.bitmap_offset` point at images, as offsets from
/// the start of the message body, with 0 for null. [`DrawCopy`] resolves
/// them; this type is for a reader that needs to see each step, as ryll's
/// renderer does, and is read and resolved by the same code.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpiceCopy {
    pub src_bitmap: u32,
    pub src_area: Rect,
    /// `ropd::*` bits.
    pub rop_descriptor: u16,
    /// An `image_scale_mode::*` value.
    pub scale_mode: u8,
    pub mask: SpiceQMask,
}

impl SpiceCopy {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 4 + Rect::SIZE + 2 + 1 + SpiceQMask::SIZE;

    /// A reader over the source image's bytes, or `None` if `src_bitmap`
    /// is null. The bytes run to the mask image, if that comes next, or to
    /// the end of `body`.
    ///
    /// `body` is the whole message body and `fixed_len` the length of the
    /// [`DrawBase`] and this struct, which is where the reader that read
    /// them stopped.
    ///
    /// # Errors
    ///
    /// [`LinkError::PointerIntoFixedPart`] if the offset is inside the
    /// fixed fields, and [`LinkError::BadOffset`] if it is past the end of
    /// `body`.
    pub fn src_bitmap_reader<'a>(
        &self,
        body: &'a [u8],
        fixed_len: usize,
    ) -> Result<Option<BoundedReader<'a>>, LinkError> {
        pointee(body, fixed_len, self.src_bitmap, &self.pointers())
    }

    /// As [`SpiceCopy::src_bitmap_reader`], for the mask image.
    ///
    /// # Errors
    ///
    /// As [`SpiceCopy::src_bitmap_reader`].
    pub fn mask_bitmap_reader<'a>(
        &self,
        body: &'a [u8],
        fixed_len: usize,
    ) -> Result<Option<BoundedReader<'a>>, LinkError> {
        pointee(body, fixed_len, self.mask.bitmap_offset, &self.pointers())
    }

    fn pointers(&self) -> [u32; 2] {
        [self.src_bitmap, self.mask.bitmap_offset]
    }
}

impl WireType for SpiceCopy {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(SpiceCopy {
            src_bitmap: r.read_u32()?,
            src_area: Rect::read(r)?,
            rop_descriptor: r.read_u16()?,
            scale_mode: r.read_u8()?,
            mask: SpiceQMask::read(r)?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.src_bitmap.to_le_bytes());
        self.src_area.write(out);
        out.extend_from_slice(&self.rop_descriptor.to_le_bytes());
        out.push(self.scale_mode);
        self.mask.write(out);
    }
}

/// spice.proto `QMask` with its image resolved. [`SpiceQMask`] is the same
/// struct as it is on the wire, with the image as an offset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QMask {
    /// `mask_flags::*` bits.
    pub flags: u8,
    pub pos: SpicePoint,
    pub bitmap: Option<SpiceImage>,
}

/// `SPICE_MSG_DISPLAY_DRAW_COPY`, with its images resolved. DRAW_BLEND has
/// the same layout.
///
/// Offsets exist only on the wire. The reader follows them and checks
/// that each lies after the fixed fields and within the body; the writer
/// lays the images out after the fixed fields, source first and then the
/// mask, as spice-server does (`dcc-send.cpp`,
/// `red_marshall_qxl_draw_copy`), and points at them. So a value read from
/// any accepted layout writes out in that canonical one and reads back
/// unchanged.
///
/// Read it from a reader over the whole message body, since offsets are
/// measured from the start of the reader's buffer. An image whose payload
/// is [`ImagePayload::Other`] runs to the next image or the end of the
/// body, so unlike most readers this one does not ignore trailing bytes
/// after such an image: they are part of it.
///
/// A bitmap with a palette pointer is refused with
/// [`LinkError::Unsupported`], because palettes are not modelled. ryll
/// draws only 32-bit bitmaps, which have none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawCopy {
    pub base: DrawBase,
    pub src_bitmap: Option<SpiceImage>,
    pub src_area: Rect,
    /// `ropd::*` bits.
    pub rop_descriptor: u16,
    /// An `image_scale_mode::*` value.
    pub scale_mode: u8,
    pub mask: QMask,
}

/// Read the image at a pointee, returning it and the offset just past it.
fn read_pointee(
    region: Option<BoundedReader<'_>>,
    offset: u32,
) -> Result<Option<(SpiceImage, usize)>, LinkError> {
    let Some(mut region) = region else {
        return Ok(None);
    };
    let image = SpiceImage::read(&mut region)?;
    if let ImagePayload::Bitmap(bitmap) = &image.payload {
        if matches!(bitmap.header.palette, BitmapPalette::Offset(_)) {
            return Err(LinkError::Unsupported {
                what: "bitmap palette pointer",
            });
        }
    }
    Ok(Some((image, offset as usize + region.position())))
}

impl WireType for DrawCopy {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        let body = r.slice_at(0, r.position() + r.remaining())?;
        let base = DrawBase::read(r)?;
        let copy = SpiceCopy::read(r)?;
        let fixed_len = r.position();

        let src = read_pointee(copy.src_bitmap_reader(body, fixed_len)?, copy.src_bitmap)?;
        let mask = read_pointee(
            copy.mask_bitmap_reader(body, fixed_len)?,
            copy.mask.bitmap_offset,
        )?;

        // Leave the reader after the last byte any image used.
        let end = [&src, &mask]
            .iter()
            .filter_map(|image| image.as_ref().map(|(_, end)| *end))
            .fold(fixed_len, usize::max);
        r.read_bytes(end - fixed_len)?;

        Ok(DrawCopy {
            base,
            src_bitmap: src.map(|(image, _)| image),
            src_area: copy.src_area,
            rop_descriptor: copy.rop_descriptor,
            scale_mode: copy.scale_mode,
            mask: QMask {
                flags: copy.mask.flags,
                pos: copy.mask.pos,
                bitmap: mask.map(|(image, _)| image),
            },
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        DrawCopyBuilder {
            base: &self.base,
            src_bitmap: self.src_bitmap.as_ref(),
            src_area: self.src_area,
            rop_descriptor: self.rop_descriptor,
            scale_mode: self.scale_mode,
            mask_flags: self.mask.flags,
            mask_pos: self.mask.pos,
            mask_bitmap: self.mask.bitmap.as_ref(),
        }
        .write(out);
    }
}

/// Builds a DRAW_COPY or DRAW_BLEND body from borrowed parts, so that a
/// sender need not copy its pixels into a [`DrawCopy`] first.
///
/// It lays the body out in two passes, as spice-server's marshaller does:
/// the [`DrawBase`] and [`SpiceCopy`] with null image pointers, then the
/// source image, then the mask image, and finally each pointer patched to
/// its image's offset from the start of the body. [`DrawCopy::write`] is
/// this builder, so both produce the same bytes for the same values.
#[derive(Debug, Clone, Copy)]
pub struct DrawCopyBuilder<'a> {
    base: &'a DrawBase,
    src_bitmap: Option<&'a SpiceImage>,
    src_area: Rect,
    rop_descriptor: u16,
    scale_mode: u8,
    mask_flags: u8,
    mask_pos: SpicePoint,
    mask_bitmap: Option<&'a SpiceImage>,
}

impl<'a> DrawCopyBuilder<'a> {
    /// Copy `src_area` of `src_bitmap` to `base`'s box, with `OP_PUT`,
    /// `INTERPOLATE` scaling and no mask.
    #[must_use]
    pub fn new(base: &'a DrawBase, src_bitmap: &'a SpiceImage, src_area: Rect) -> Self {
        DrawCopyBuilder {
            base,
            src_bitmap: Some(src_bitmap),
            src_area,
            rop_descriptor: ropd::OP_PUT,
            scale_mode: image_scale_mode::INTERPOLATE,
            mask_flags: 0,
            mask_pos: SpicePoint::default(),
            mask_bitmap: None,
        }
    }

    /// Set the `ropd::*` bits.
    #[must_use]
    pub fn rop_descriptor(mut self, rop_descriptor: u16) -> Self {
        self.rop_descriptor = rop_descriptor;
        self
    }

    /// Set the `image_scale_mode::*` value.
    #[must_use]
    pub fn scale_mode(mut self, scale_mode: u8) -> Self {
        self.scale_mode = scale_mode;
        self
    }

    /// Set the mask: its `mask_flags::*` bits, position and image.
    #[must_use]
    pub fn mask(mut self, flags: u8, pos: SpicePoint, bitmap: Option<&'a SpiceImage>) -> Self {
        self.mask_flags = flags;
        self.mask_pos = pos;
        self.mask_bitmap = bitmap;
        self
    }

    /// Append the body to `out`. Offsets are measured from where it starts.
    pub fn write(&self, out: &mut Vec<u8>) {
        let start = out.len();
        self.base.write(out);
        let copy_at = out.len();
        SpiceCopy {
            src_bitmap: 0,
            src_area: self.src_area,
            rop_descriptor: self.rop_descriptor,
            scale_mode: self.scale_mode,
            mask: SpiceQMask {
                flags: self.mask_flags,
                pos: self.mask_pos,
                bitmap_offset: 0,
            },
        }
        .write(out);

        let src_bitmap = append_pointee(out, start, self.src_bitmap);
        let mask_bitmap = append_pointee(out, start, self.mask_bitmap);
        patch_u32(out, copy_at, src_bitmap);
        patch_u32(out, copy_at + SpiceCopy::SIZE - 4, mask_bitmap);
    }

    /// The body as a new buffer.
    #[must_use]
    pub fn build(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write(&mut out);
        out
    }
}

/// Append `image`, if any, and return its offset from `start`, or 0 for
/// none. A message body's length is a `u32` on the wire, so an offset
/// within one fits.
fn append_pointee(out: &mut Vec<u8>, start: usize, image: Option<&SpiceImage>) -> u32 {
    let Some(image) = image else {
        return 0;
    };
    let offset = (out.len() - start) as u32;
    image.write(out);
    offset
}

/// Overwrite the placeholder `u32` at `at`, which the caller wrote.
fn patch_u32(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        bitmap_image, descriptor, from_cache_image, jpeg_image, le32, lz4_image, other_image, rect,
    };
    use super::super::{Clip, ImageDescriptor};
    use super::*;
    use crate::constants::{bitmap_flags, clip_type, mask_flags, ImageType};
    use crate::messages::assert_round_trip;

    fn draw_copy(src_bitmap: Option<SpiceImage>, mask_bitmap: Option<SpiceImage>) -> DrawCopy {
        DrawCopy {
            base: DrawBase {
                surface_id: 0,
                bbox: rect(10, 20, 12, 22),
                clip: Clip::rects(vec![rect(10, 20, 11, 22)]),
            },
            src_bitmap,
            src_area: rect(0, 0, 2, 2),
            rop_descriptor: ropd::OP_PUT,
            scale_mode: image_scale_mode::NEAREST,
            mask: QMask {
                flags: mask_flags::INVERS,
                pos: SpicePoint { x: -1, y: 1 },
                bitmap: mask_bitmap,
            },
        }
    }

    #[test]
    fn spice_copy_round_trips_and_decodes_spice_proto_layout() {
        assert_round_trip(&SpiceCopy::default());
        let copy = SpiceCopy {
            src_bitmap: 57,
            src_area: rect(1, 2, 3, 4),
            rop_descriptor: ropd::OP_PUT,
            scale_mode: image_scale_mode::NEAREST,
            mask: SpiceQMask {
                flags: mask_flags::INVERS,
                pos: SpicePoint { x: -5, y: 6 },
                bitmap_offset: 93,
            },
        };
        assert_round_trip(&copy);

        // src_bitmap, src_area, rop_descriptor, scale_mode, then the QMask.
        let mut data = le32(&[57, 1, 2, 3, 4]);
        data.extend_from_slice(&ropd::OP_PUT.to_le_bytes());
        data.extend_from_slice(&[image_scale_mode::NEAREST, mask_flags::INVERS]);
        data.extend_from_slice(&(-5i32).to_le_bytes());
        data.extend_from_slice(&le32(&[6, 93]));
        assert_eq!(data.len(), SpiceCopy::SIZE);
        assert_eq!(SpiceCopy::decode(&data).unwrap(), copy);
        assert!(SpiceCopy::decode(&data[..SpiceCopy::SIZE - 1]).is_err());
    }

    #[test]
    fn draw_copy_round_trips_each_payload_and_a_mask() {
        for image in [
            bitmap_image(1),
            jpeg_image(2),
            lz4_image(10),
            from_cache_image(3),
            other_image(4),
        ] {
            assert_round_trip(&draw_copy(Some(image.clone()), None));
            // A mask image follows the source, which ends where it starts.
            assert_round_trip(&draw_copy(Some(image.clone()), Some(other_image(5))));
            assert_round_trip(&draw_copy(Some(other_image(6)), Some(image)));
        }
        assert_round_trip(&draw_copy(None, None));
        assert_round_trip(&draw_copy(None, Some(bitmap_image(7))));
        assert_round_trip(&DrawCopy {
            base: DrawBase {
                surface_id: 3,
                bbox: rect(0, 0, 0, 0),
                clip: Clip::none(),
            },
            ..draw_copy(Some(from_cache_image(8)), Some(from_cache_image(9)))
        });
    }

    /// The bytes ryll's renderer tests built by hand for DRAW_COPY before
    /// the builder existed: the base, the 36-byte Copy with `src_bitmap`
    /// pointing just past it and no mask, then the image.
    fn hand_laid_draw_copy(clip_rects: &[(u32, u32, u32, u32)], image: &[u8]) -> Vec<u8> {
        let mut v = le32(&[0, 0, 0, 1, 1]); // surface_id, box: top, left, bottom, right
        if clip_rects.is_empty() {
            v.push(clip_type::NONE);
        } else {
            v.push(clip_type::RECTS);
            v.extend_from_slice(&(clip_rects.len() as u32).to_le_bytes());
            for (top, left, bottom, right) in clip_rects {
                v.extend_from_slice(&le32(&[*top, *left, *bottom, *right]));
            }
        }
        let src_bitmap = (v.len() + 36) as u32;
        v.extend_from_slice(&le32(&[src_bitmap, 0, 0, 2, 2])); // src_bitmap, src_area
        v.extend_from_slice(&[0u8; 16]); // rop, scale_mode, mask
        v.extend_from_slice(image);
        v
    }

    #[test]
    fn draw_copy_builder_matches_hand_laid_bytes() {
        for clip_rects in [&[][..], &[(0, 0, 1, 1), (5, 6, 7, 8)][..]] {
            let base = DrawBase {
                surface_id: 0,
                bbox: rect(0, 0, 1, 1),
                clip: if clip_rects.is_empty() {
                    Clip::none()
                } else {
                    Clip::rects(
                        clip_rects
                            .iter()
                            .map(|&(t, l, b, r)| rect(t as i32, l as i32, b as i32, r as i32))
                            .collect(),
                    )
                },
            };
            for image in [bitmap_image(1), from_cache_image(2)] {
                let mut image_bytes = Vec::new();
                image.write(&mut image_bytes);
                let expected = hand_laid_draw_copy(clip_rects, &image_bytes);

                let built = DrawCopyBuilder::new(&base, &image, rect(0, 0, 2, 2))
                    .rop_descriptor(0)
                    .build();
                assert_eq!(built, expected);

                // DrawCopy::write is the builder, and the bytes read back.
                let value = DrawCopy::decode(&expected).unwrap();
                assert_eq!(value.src_bitmap.as_ref(), Some(&image));
                assert_eq!(value.mask, QMask::default());
                let mut written = Vec::new();
                value.write(&mut written);
                assert_eq!(written, expected);
            }
        }
    }

    #[test]
    fn draw_copy_builder_offsets_are_from_the_body_start() {
        let value = draw_copy(Some(jpeg_image(1)), Some(from_cache_image(2)));
        let mut body = Vec::new();
        value.write(&mut body);

        // A body appended after other bytes carries the same offsets.
        let mut out = vec![0xAA; 6];
        DrawCopyBuilder::new(&value.base, &jpeg_image(1), value.src_area)
            .scale_mode(image_scale_mode::NEAREST)
            .mask(
                mask_flags::INVERS,
                SpicePoint { x: -1, y: 1 },
                Some(&from_cache_image(2)),
            )
            .write(&mut out);
        assert_eq!(&out[6..], &body[..]);

        // The pointers lead to the source, then the mask straight after it.
        let mut r = BoundedReader::new(&body);
        DrawBase::read(&mut r).unwrap();
        let copy = SpiceCopy::read(&mut r).unwrap();
        let fixed_len = r.position();
        assert_eq!(copy.src_bitmap as usize, fixed_len);
        assert_eq!(
            copy.mask.bitmap_offset as usize,
            fixed_len + ImageDescriptor::SIZE + 4 + 4
        );
        assert_eq!(body.len(), copy.mask.bitmap_offset as usize + 18);
    }

    #[test]
    fn draw_copy_bounds_an_unmodelled_image_at_the_mask() {
        // Hand-lay a source of an unmodelled type and a mask after it: the
        // source's bytes stop where the mask starts.
        let base = DrawBase {
            surface_id: 0,
            bbox: rect(0, 0, 1, 1),
            clip: Clip::none(),
        };
        let mut body = Vec::new();
        base.write(&mut body);
        let fixed_len = body.len() + SpiceCopy::SIZE;
        let mut src = Vec::new();
        descriptor(ImageType::Quic, 1).write(&mut src);
        src.extend_from_slice(&[1, 2, 3]);
        SpiceCopy {
            src_bitmap: fixed_len as u32,
            mask: SpiceQMask {
                bitmap_offset: (fixed_len + src.len()) as u32,
                ..SpiceQMask::default()
            },
            ..SpiceCopy::default()
        }
        .write(&mut body);
        body.extend_from_slice(&src);
        from_cache_image(2).write(&mut body);

        let value = DrawCopy::decode(&body).unwrap();
        assert_eq!(
            value.src_bitmap.unwrap().payload,
            ImagePayload::Other(vec![1, 2, 3])
        );
        assert_eq!(value.mask.bitmap, Some(from_cache_image(2)));
    }

    #[test]
    fn draw_copy_rewrites_another_layout_in_spice_server_order() {
        // The mask before the source, with a gap between the fixed fields
        // and the first image: accepted, and written back in canonical
        // order, which then reads back unchanged.
        let base = DrawBase {
            surface_id: 0,
            bbox: rect(0, 0, 1, 1),
            clip: Clip::none(),
        };
        let mut body = Vec::new();
        base.write(&mut body);
        let fixed_len = body.len() + SpiceCopy::SIZE;
        let mask_at = fixed_len + 3;
        let src_at = mask_at + ImageDescriptor::SIZE;
        SpiceCopy {
            src_bitmap: src_at as u32,
            mask: SpiceQMask {
                bitmap_offset: mask_at as u32,
                ..SpiceQMask::default()
            },
            ..SpiceCopy::default()
        }
        .write(&mut body);
        body.extend_from_slice(&[0xEE; 3]);
        from_cache_image(2).write(&mut body);
        other_image(1).write(&mut body);

        let mut r = BoundedReader::new(&body);
        let value = DrawCopy::read(&mut r).unwrap();
        assert_eq!(r.position(), body.len());
        assert_eq!(value.src_bitmap, Some(other_image(1)));
        assert_eq!(value.mask.bitmap, Some(from_cache_image(2)));
        assert_round_trip(&value);
    }

    /// A DRAW_COPY body whose pointers are `src_bitmap` and `mask_bitmap`,
    /// as offsets from the end of the fixed fields, followed by `images`.
    fn draw_copy_body(
        src_bitmap: Option<usize>,
        mask_bitmap: Option<usize>,
        images: &[u8],
    ) -> Vec<u8> {
        let base = DrawBase {
            surface_id: 0,
            bbox: rect(0, 0, 1, 1),
            clip: Clip::none(),
        };
        let mut body = Vec::new();
        base.write(&mut body);
        let fixed_len = body.len() + SpiceCopy::SIZE;
        let pointer = |at: Option<usize>| at.map_or(0, |at| (fixed_len + at) as u32);
        SpiceCopy {
            src_bitmap: pointer(src_bitmap),
            mask: SpiceQMask {
                bitmap_offset: pointer(mask_bitmap),
                ..SpiceQMask::default()
            },
            ..SpiceCopy::default()
        }
        .write(&mut body);
        body.extend_from_slice(images);
        body
    }

    #[test]
    fn draw_copy_bounds_an_unmodelled_mask_at_a_later_source() {
        // The mask first, of an unmodelled type, and the source after it:
        // the mask's bytes stop where the source starts.
        let mut images = Vec::new();
        descriptor(ImageType::Quic, 1).write(&mut images);
        images.extend_from_slice(&[1, 2, 3]);
        let src_at = images.len();
        from_cache_image(2).write(&mut images);

        let value = DrawCopy::decode(&draw_copy_body(Some(src_at), Some(0), &images)).unwrap();
        assert_eq!(
            value.mask.bitmap.as_ref().unwrap().payload,
            ImagePayload::Other(vec![1, 2, 3])
        );
        assert_eq!(value.src_bitmap, Some(from_cache_image(2)));
        assert_round_trip(&value);
    }

    #[test]
    fn draw_copy_reads_an_aliased_image_for_both_pointers() {
        // Both pointers at the same offset: each reads the image there,
        // and an unmodelled one runs to the end of the body for both. The
        // writer lays out two copies, which read back as the same value.
        for image in [from_cache_image(1), other_image(2)] {
            let mut images = Vec::new();
            image.write(&mut images);
            let body = draw_copy_body(Some(0), Some(0), &images);

            let mut r = BoundedReader::new(&body);
            let value = DrawCopy::read(&mut r).unwrap();
            assert_eq!(r.position(), body.len());
            assert_eq!(value.src_bitmap.as_ref(), Some(&image));
            assert_eq!(value.mask.bitmap.as_ref(), Some(&image));
            assert_round_trip(&value);
        }
    }

    #[test]
    fn draw_copy_refuses_a_pointer_at_the_end_of_the_body() {
        // An offset equal to the body's length addresses an empty region,
        // which has no room for an image descriptor.
        let body = draw_copy_body(Some(0), None, &[]);
        assert_eq!(
            DrawCopy::decode(&body),
            Err(LinkError::Truncated {
                needed: 8,
                available: 0,
            })
        );
        let body = draw_copy_body(None, Some(0), &[]);
        assert!(matches!(
            DrawCopy::decode(&body),
            Err(LinkError::Truncated { .. })
        ));
    }

    #[test]
    fn draw_copy_refuses_bad_pointers() {
        let base = DrawBase {
            surface_id: 0,
            bbox: rect(0, 0, 1, 1),
            clip: Clip::rects(vec![rect(0, 0, 1, 1)]),
        };
        let fixed_len = 4 + Rect::SIZE + 1 + 4 + Rect::SIZE + SpiceCopy::SIZE;
        let body = |src_bitmap: u32, mask_bitmap: u32| {
            let mut body = Vec::new();
            base.write(&mut body);
            SpiceCopy {
                src_bitmap,
                mask: SpiceQMask {
                    bitmap_offset: mask_bitmap,
                    ..SpiceQMask::default()
                },
                ..SpiceCopy::default()
            }
            .write(&mut body);
            assert_eq!(body.len(), fixed_len);
            from_cache_image(1).write(&mut body);
            body
        };

        let good = fixed_len as u32;
        assert!(DrawCopy::decode(&body(good, 0)).is_ok());
        // Into the clip rectangles, and into the Copy itself.
        for into_fixed in [30, fixed_len as u32 - 1] {
            assert_eq!(
                DrawCopy::decode(&body(into_fixed, 0)),
                Err(LinkError::PointerIntoFixedPart {
                    offset: into_fixed as usize,
                    fixed_len,
                })
            );
            assert_eq!(
                DrawCopy::decode(&body(good, into_fixed)),
                Err(LinkError::PointerIntoFixedPart {
                    offset: into_fixed as usize,
                    fixed_len,
                })
            );
        }
        // Past the end, and too close to it for a descriptor.
        let len = fixed_len + ImageDescriptor::SIZE;
        assert_eq!(
            DrawCopy::decode(&body(len as u32 + 1, 0)),
            Err(LinkError::BadOffset {
                offset: len + 1,
                len: 0,
                buffer_len: len,
            })
        );
        assert!(matches!(
            DrawCopy::decode(&body(good + 1, 0)),
            Err(LinkError::Truncated { .. })
        ));
        // A truncated fixed part.
        assert!(DrawCopy::decode(&body(good, 0)[..fixed_len - 1]).is_err());
    }

    #[test]
    fn draw_copy_refuses_a_palette_pointer() {
        let mut image = bitmap_image(1);
        if let ImagePayload::Bitmap(bitmap) = &mut image.payload {
            bitmap.header.palette = BitmapPalette::Offset(4);
        }
        let mut body = Vec::new();
        draw_copy(Some(image), None).write(&mut body);
        assert_eq!(
            DrawCopy::decode(&body),
            Err(LinkError::Unsupported {
                what: "bitmap palette pointer",
            })
        );

        // A palette from the cache is a value, not a pointer.
        let mut image = bitmap_image(1);
        if let ImagePayload::Bitmap(bitmap) = &mut image.payload {
            bitmap.header.flags |= bitmap_flags::PAL_FROM_CACHE;
            bitmap.header.palette = BitmapPalette::FromCache(77);
        }
        assert_round_trip(&draw_copy(Some(image), None));
    }
}
