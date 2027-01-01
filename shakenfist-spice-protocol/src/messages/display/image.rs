//! Images: the descriptor and each payload the crate models.

use super::write_sized_bytes;
use crate::constants::{bitmap_flags, ImageType};
use crate::messages::WireType;
use crate::reader::{BoundedReader, LinkError};

/// spice.proto `ImageDescriptor`: the 18 bytes that open every image.
///
/// `image_type` is an [`ImageType`] value, kept raw so that an unknown
/// type survives a round trip. `flags` holds `IMAGE_FLAGS_*` bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageDescriptor {
    pub image_id: u64,
    pub image_type: u8,
    pub flags: u8,
    pub width: u32,
    pub height: u32,
}

impl ImageDescriptor {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 18;
}

impl WireType for ImageDescriptor {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(ImageDescriptor {
            image_id: r.read_u64()?,
            image_type: r.read_u8()?,
            flags: r.read_u8()?,
            width: r.read_u32()?,
            height: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.image_id.to_le_bytes());
        out.push(self.image_type);
        out.push(self.flags);
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
    }
}

/// The palette field of a [`BitmapHeader`] (spice.proto's anonymous `pal`
/// switch in `BitmapData`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitmapPalette {
    /// A null palette pointer: the bitmap has no palette. 32-bit and RGBA
    /// bitmaps never have one.
    None,
    /// A pointer to a spice.proto `Palette`, as an offset from the start
    /// of the message body. The reader never produces `Offset(0)`, which
    /// is written as, and reads back as, [`BitmapPalette::None`].
    Offset(u32),
    /// `bitmap_flags::PAL_FROM_CACHE` is set: the id of a palette the
    /// client cached earlier. The field is then a `u64` on the wire, not a
    /// pointer.
    FromCache(u64),
}

/// spice.proto `BitmapData` up to its pixels: the header of a `BITMAP`
/// (pixmap) image.
///
/// The header is 18 bytes, or 22 when `flags` has
/// `bitmap_flags::PAL_FROM_CACHE`, because the palette field is then a
/// `u64` cache id rather than a `u32` pointer. `palette` must agree with
/// that flag, or the value will not read back as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmapHeader {
    /// A `bitmap_fmt::*` value.
    pub format: u8,
    /// `bitmap_flags::*` bits.
    pub flags: u8,
    /// Width in pixels (spice.proto's `x`).
    pub x: u32,
    /// Height in rows (spice.proto's `y`).
    pub y: u32,
    /// Bytes from the start of one row to the start of the next.
    pub stride: u32,
    pub palette: BitmapPalette,
}

impl BitmapHeader {
    /// The size with a palette pointer, which is all ryll's pixmaps.
    pub const SIZE: usize = 18;

    /// The pixel data's length in bytes, `stride * y` (spice.proto's
    /// `image_size(8, stride, y)`), or `None` if that overflows `usize`.
    #[must_use]
    pub fn data_len(&self) -> Option<usize> {
        (self.stride as usize).checked_mul(self.y as usize)
    }
}

impl WireType for BitmapHeader {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        let format = r.read_u8()?;
        let flags = r.read_u8()?;
        let x = r.read_u32()?;
        let y = r.read_u32()?;
        let stride = r.read_u32()?;
        let palette = if flags & bitmap_flags::PAL_FROM_CACHE != 0 {
            BitmapPalette::FromCache(r.read_u64()?)
        } else {
            match r.read_u32()? {
                0 => BitmapPalette::None,
                offset => BitmapPalette::Offset(offset),
            }
        };
        Ok(BitmapHeader {
            format,
            flags,
            x,
            y,
            stride,
            palette,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        debug_assert_eq!(
            self.flags & bitmap_flags::PAL_FROM_CACHE != 0,
            matches!(self.palette, BitmapPalette::FromCache(_)),
            "PAL_FROM_CACHE and a FromCache palette go together"
        );
        out.push(self.format);
        out.push(self.flags);
        out.extend_from_slice(&self.x.to_le_bytes());
        out.extend_from_slice(&self.y.to_le_bytes());
        out.extend_from_slice(&self.stride.to_le_bytes());
        match self.palette {
            BitmapPalette::None => out.extend_from_slice(&0u32.to_le_bytes()),
            BitmapPalette::Offset(offset) => out.extend_from_slice(&offset.to_le_bytes()),
            BitmapPalette::FromCache(id) => out.extend_from_slice(&id.to_le_bytes()),
        }
    }
}

/// spice.proto `BitmapData`: a [`BitmapHeader`], then `stride * y` bytes
/// of pixel rows.
///
/// `data` must be [`BitmapHeader::data_len`] bytes long, or the value will
/// not read back as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmapPayload {
    pub header: BitmapHeader,
    pub data: Vec<u8>,
}

impl WireType for BitmapPayload {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        let header = BitmapHeader::read(r)?;
        let len = header.data_len().ok_or(LinkError::TooLarge {
            what: "bitmap data",
            value: usize::MAX,
            max: r.remaining(),
        })?;
        let data = r.read_bytes(len)?.to_vec();
        Ok(BitmapPayload { header, data })
    }

    fn write(&self, out: &mut Vec<u8>) {
        debug_assert_eq!(
            Some(self.data.len()),
            self.header.data_len(),
            "bitmap data is stride * y bytes"
        );
        self.header.write(out);
        out.extend_from_slice(&self.data);
    }
}

/// spice.proto `BinaryData`: a `u32` size, then that many bytes. JPEG
/// images carry one, as do QUIC, LZ, GLZ and LZ4 images.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinaryData {
    pub data: Vec<u8>,
}

impl BinaryData {
    /// Read the size and return the data it covers without copying it.
    /// [`BinaryData::read`] is this plus the copy.
    ///
    /// # Errors
    ///
    /// [`LinkError::Truncated`] if the size or the data runs past the end
    /// of `r`.
    pub fn read_data<'a>(r: &mut BoundedReader<'a>) -> Result<&'a [u8], LinkError> {
        let size = r.read_u32()? as usize;
        r.read_bytes(size)
    }
}

impl WireType for BinaryData {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(BinaryData {
            data: BinaryData::read_data(r)?.to_vec(),
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        write_sized_bytes(out, &self.data);
    }
}

/// spice.proto `JPEGAlphaData` up to its data: the header of a
/// `JPEG_ALPHA` image, which is a colour JPEG with a separate alpha plane.
///
/// `data_size` bytes follow it. The first `jpeg_size` are the JPEG, and
/// the rest are an LZ stream of type `XXXA`, which holds the alpha alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JpegAlphaHeader {
    /// `jpeg_alpha_flags::*` bits.
    pub flags: u8,
    pub jpeg_size: u32,
    /// The length of the JPEG and the alpha stream together.
    pub data_size: u32,
}

impl JpegAlphaHeader {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 9;

    /// Read the header, and return it with the JPEG and the alpha stream
    /// it covers, without copying them.
    ///
    /// # Errors
    ///
    /// [`LinkError::Truncated`] if the header or the data runs past the
    /// end of `r`, and [`LinkError::TooLarge`] if the JPEG is said to be
    /// longer than the data that holds it.
    pub fn read_data<'a>(
        r: &mut BoundedReader<'a>,
    ) -> Result<(Self, &'a [u8], &'a [u8]), LinkError> {
        let header = JpegAlphaHeader::read(r)?;
        let data = r.read_bytes(header.data_size as usize)?;
        let (jpeg, alpha) =
            data.split_at_checked(header.jpeg_size as usize)
                .ok_or(LinkError::TooLarge {
                    what: "JPEG_ALPHA jpeg_size",
                    value: header.jpeg_size as usize,
                    max: data.len(),
                })?;
        Ok((header, jpeg, alpha))
    }
}

impl WireType for JpegAlphaHeader {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(JpegAlphaHeader {
            flags: r.read_u8()?,
            jpeg_size: r.read_u32()?,
            data_size: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.flags);
        out.extend_from_slice(&self.jpeg_size.to_le_bytes());
        out.extend_from_slice(&self.data_size.to_le_bytes());
    }
}

/// What follows an [`ImageDescriptor`], by its `image_type`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImagePayload {
    /// `ImageType::Pixmap` (spice.proto `BITMAP`).
    Bitmap(BitmapPayload),
    /// `ImageType::Jpeg`.
    Jpeg(BinaryData),
    /// `ImageType::Lz4`. The data is opaque here: a top-down byte, a
    /// `bitmap_fmt` value, then big-endian length-prefixed LZ4 blocks,
    /// which the compression crate decodes.
    Lz4(BinaryData),
    /// `ImageType::FromCache` or `ImageType::FromCacheLossless`, which
    /// spice.proto gives no data: the descriptor's `image_id` names an
    /// image the client cached earlier.
    FromCache,
    /// Any other type, which has no variant of its own (QUIC, LZ_RGB,
    /// GLZ_RGB, LZ_PLT, SURFACE, ZLIB_GLZ_RGB, JPEG_ALPHA and unknown
    /// types): every byte from the end of the descriptor to the end of the
    /// image's region. In a draw message the region ends at the next image
    /// or the end of the body; see [`DrawCopy`](super::DrawCopy). For JPEG_ALPHA,
    /// [`JpegAlphaHeader::read_data`] takes them apart.
    Other(Vec<u8>),
}

impl ImagePayload {
    /// Whether this payload is the one spice.proto gives `image_type`.
    #[must_use]
    pub fn matches_type(&self, image_type: u8) -> bool {
        let modelled = match ImageType::from_u8(image_type) {
            Some(ImageType::Pixmap) => Some(matches!(self, ImagePayload::Bitmap(_))),
            Some(ImageType::Jpeg) => Some(matches!(self, ImagePayload::Jpeg(_))),
            Some(ImageType::Lz4) => Some(matches!(self, ImagePayload::Lz4(_))),
            Some(ImageType::FromCache | ImageType::FromCacheLossless) => {
                Some(matches!(self, ImagePayload::FromCache))
            }
            _ => None,
        };
        modelled.unwrap_or(matches!(self, ImagePayload::Other(_)))
    }
}

/// spice.proto `Image`: a descriptor and the payload its type selects.
///
/// The payload must be the one [`ImagePayload::matches_type`] accepts for
/// `descriptor.image_type`, or the value will not read back as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiceImage {
    pub descriptor: ImageDescriptor,
    pub payload: ImagePayload,
}

impl WireType for SpiceImage {
    /// Parse an image. An [`ImagePayload::Other`] takes every byte left in
    /// `r`, so read it from a reader bounded to the image, as
    /// [`DrawCopy::read`](super::DrawCopy::read) does.
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        let descriptor = ImageDescriptor::read(r)?;
        let payload = match ImageType::from_u8(descriptor.image_type) {
            Some(ImageType::Pixmap) => ImagePayload::Bitmap(BitmapPayload::read(r)?),
            Some(ImageType::Jpeg) => ImagePayload::Jpeg(BinaryData::read(r)?),
            Some(ImageType::Lz4) => ImagePayload::Lz4(BinaryData::read(r)?),
            Some(ImageType::FromCache | ImageType::FromCacheLossless) => ImagePayload::FromCache,
            _ => ImagePayload::Other(r.read_bytes(r.remaining())?.to_vec()),
        };
        Ok(SpiceImage {
            descriptor,
            payload,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        debug_assert!(
            self.payload.matches_type(self.descriptor.image_type),
            "the payload is the one the descriptor's type selects"
        );
        self.descriptor.write(out);
        match &self.payload {
            ImagePayload::Bitmap(bitmap) => bitmap.write(out),
            ImagePayload::Jpeg(jpeg) => jpeg.write(out),
            ImagePayload::Lz4(lz4) => lz4.write(out),
            ImagePayload::FromCache => {}
            ImagePayload::Other(bytes) => out.extend_from_slice(bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        bitmap_image, descriptor, from_cache_image, jpeg_image, le32, lz4_image, other_image,
    };
    use super::*;
    use crate::constants::{bitmap_fmt, jpeg_alpha_flags};
    use crate::messages::assert_round_trip;

    #[test]
    fn image_descriptor_round_trips_and_decodes_spice_proto_layout() {
        assert_round_trip(&ImageDescriptor {
            image_id: u64::MAX,
            image_type: 200,
            flags: 0xFF,
            width: 1,
            height: u32::MAX,
        });

        let mut data = Vec::new();
        data.extend_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes()); // id
        data.push(3); // type
        data.push(7); // flags
        data.extend_from_slice(&le32(&[1920, 1080])); // width, height
        assert_eq!(data.len(), ImageDescriptor::SIZE);
        assert_eq!(
            ImageDescriptor::decode(&data).unwrap(),
            ImageDescriptor {
                image_id: 0xDEAD_BEEF_CAFE_BABE,
                image_type: 3,
                flags: 7,
                width: 1920,
                height: 1080,
            }
        );
        assert!(ImageDescriptor::decode(&data[..17]).is_err());
    }

    fn bitmap_header(flags: u8, palette: BitmapPalette) -> BitmapHeader {
        BitmapHeader {
            format: bitmap_fmt::BIT8,
            flags,
            x: 3,
            y: 2,
            stride: 4,
            palette,
        }
    }

    #[test]
    fn bitmap_header_round_trips_each_palette() {
        assert_round_trip(&bitmap_header(bitmap_flags::TOP_DOWN, BitmapPalette::None));
        assert_round_trip(&bitmap_header(0, BitmapPalette::Offset(99)));
        assert_round_trip(&bitmap_header(
            bitmap_flags::PAL_FROM_CACHE,
            BitmapPalette::FromCache(u64::MAX),
        ));
        assert_round_trip(&BitmapHeader {
            format: 200,
            flags: !bitmap_flags::PAL_FROM_CACHE,
            x: u32::MAX,
            y: u32::MAX,
            stride: u32::MAX,
            palette: BitmapPalette::None,
        });
    }

    #[test]
    fn bitmap_header_decodes_spice_proto_layout() {
        // format, flags, x, y, stride, then a u32 palette pointer.
        let mut data = vec![bitmap_fmt::BIT32, bitmap_flags::TOP_DOWN];
        data.extend_from_slice(&le32(&[3, 2, 12, 0]));
        assert_eq!(data.len(), BitmapHeader::SIZE);
        let header = BitmapHeader::decode(&data).unwrap();
        assert_eq!(
            header,
            BitmapHeader {
                format: bitmap_fmt::BIT32,
                flags: bitmap_flags::TOP_DOWN,
                x: 3,
                y: 2,
                stride: 12,
                palette: BitmapPalette::None,
            }
        );
        assert_eq!(header.data_len(), Some(24));
        assert!(BitmapHeader::decode(&data[..17]).is_err());

        data[14..18].copy_from_slice(&40u32.to_le_bytes());
        assert_eq!(
            BitmapHeader::decode(&data).unwrap().palette,
            BitmapPalette::Offset(40)
        );

        // PAL_FROM_CACHE makes the palette field a u64 cache id, so the
        // header is 22 bytes.
        let mut cached = vec![bitmap_fmt::BIT8, bitmap_flags::PAL_FROM_CACHE];
        cached.extend_from_slice(&le32(&[3, 2, 4]));
        cached.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        let mut r = BoundedReader::new(&cached);
        assert_eq!(
            BitmapHeader::read(&mut r).unwrap().palette,
            BitmapPalette::FromCache(0x0102_0304_0506_0708)
        );
        assert_eq!(r.position(), 22);
        assert!(BitmapHeader::decode(&cached[..21]).is_err());
    }

    #[test]
    fn bitmap_payload_round_trips_and_reads_stride_times_rows() {
        let ImagePayload::Bitmap(bitmap) = bitmap_image(1).payload else {
            unreachable!()
        };
        assert_round_trip(&bitmap);
        assert_round_trip(&BitmapPayload {
            header: bitmap_header(0, BitmapPalette::None),
            data: vec![7; 8],
        });

        // The data is stride * y bytes; anything after it is not the
        // bitmap's.
        let mut data = Vec::new();
        bitmap_header(0, BitmapPalette::None).write(&mut data);
        data.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
        let mut r = BoundedReader::new(&data);
        let bitmap = BitmapPayload::read(&mut r).unwrap();
        assert_eq!(bitmap.data, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(r.remaining(), 1);
        assert_eq!(
            BitmapPayload::decode(&data[..BitmapHeader::SIZE + 7]),
            Err(LinkError::Truncated {
                needed: 8,
                available: 7,
            })
        );
    }

    #[test]
    fn jpeg_alpha_header_round_trips_and_decodes_spice_proto_layout() {
        assert_round_trip(&JpegAlphaHeader {
            flags: u8::MAX,
            jpeg_size: u32::MAX,
            data_size: u32::MAX,
        });

        // flags, jpeg_size, data_size, then the JPEG and the alpha. The
        // last byte belongs to whatever follows the image.
        let mut data = vec![jpeg_alpha_flags::TOP_DOWN];
        data.extend_from_slice(&le32(&[3, 5]));
        assert_eq!(data.len(), JpegAlphaHeader::SIZE);
        data.extend_from_slice(&[1, 2, 3, 4, 5, 99]);
        let mut r = BoundedReader::new(&data);
        let (header, jpeg, alpha) = JpegAlphaHeader::read_data(&mut r).unwrap();
        assert_eq!(
            header,
            JpegAlphaHeader {
                flags: jpeg_alpha_flags::TOP_DOWN,
                jpeg_size: 3,
                data_size: 5,
            }
        );
        assert_eq!((jpeg, alpha), (&[1u8, 2, 3][..], &[4u8, 5][..]));
        assert_eq!(r.remaining(), 1);
    }

    #[test]
    fn jpeg_alpha_sizes_that_do_not_fit_are_refused() {
        let read = |jpeg_size, data_size, body: &[u8]| {
            let mut data = vec![0];
            data.extend_from_slice(&le32(&[jpeg_size, data_size]));
            data.extend_from_slice(body);
            JpegAlphaHeader::read_data(&mut BoundedReader::new(&data)).map(|_| ())
        };
        assert!(read(2, 2, &[1, 2]).is_ok(), "an empty alpha stream fits");
        assert!(matches!(
            read(3, 2, &[1, 2, 3]),
            Err(LinkError::TooLarge { .. })
        ));
        assert!(matches!(
            read(1, 3, &[1, 2]),
            Err(LinkError::Truncated { .. })
        ));
        assert!(matches!(
            read(u32::MAX, u32::MAX, &[1, 2]),
            Err(LinkError::Truncated { .. })
        ));
        assert!(JpegAlphaHeader::read_data(&mut BoundedReader::new(&[0; 8])).is_err());
    }

    #[test]
    fn binary_data_round_trips_and_decodes_spice_proto_layout() {
        assert_round_trip(&BinaryData::default());
        assert_round_trip(&BinaryData {
            data: vec![1, 2, 3],
        });

        let data = [2, 0, 0, 0, 0xAB, 0xCD, 0xEF];
        let mut r = BoundedReader::new(&data);
        assert_eq!(BinaryData::read_data(&mut r).unwrap(), &[0xAB, 0xCD]);
        assert_eq!(r.remaining(), 1);
        assert_eq!(
            BinaryData::decode(&data[..5]),
            Err(LinkError::Truncated {
                needed: 2,
                available: 1,
            })
        );
    }

    #[test]
    fn spice_image_round_trips_each_payload() {
        assert_round_trip(&bitmap_image(1));
        assert_round_trip(&jpeg_image(2));
        assert_round_trip(&lz4_image(7));
        assert_round_trip(&SpiceImage {
            descriptor: descriptor(ImageType::Lz4, 8),
            payload: ImagePayload::Lz4(BinaryData::default()),
        });
        assert_round_trip(&from_cache_image(3));
        assert_round_trip(&SpiceImage {
            descriptor: descriptor(ImageType::FromCacheLossless, 4),
            payload: ImagePayload::FromCache,
        });
        assert_round_trip(&other_image(5));
        assert_round_trip(&SpiceImage {
            descriptor: ImageDescriptor {
                image_type: 250,
                ..descriptor(ImageType::Pixmap, 6)
            },
            payload: ImagePayload::Other(Vec::new()),
        });
    }

    #[test]
    fn spice_image_decodes_spice_proto_layout() {
        // A JPEG: descriptor, then BinaryData.
        let mut data = Vec::new();
        data.extend_from_slice(&9u64.to_le_bytes());
        data.extend_from_slice(&[ImageType::Jpeg as u8, 0]);
        data.extend_from_slice(&le32(&[2, 2, 4]));
        data.extend_from_slice(&[0xFF, 0xD8, 0xFF, 0xD9]);
        assert_eq!(SpiceImage::decode(&data).unwrap(), jpeg_image(9));

        // An LZ4 image is a BinaryData too: data_size, then the top-down
        // byte, the format and the blocks. The bytes after it are not the
        // image's.
        let mut data = Vec::new();
        data.extend_from_slice(&5u64.to_le_bytes());
        data.extend_from_slice(&[ImageType::Lz4 as u8, 0]);
        data.extend_from_slice(&le32(&[2, 2, 9]));
        data.extend_from_slice(&[1, 8, 0, 0, 0, 3, 0xAA, 0xBB, 0xCC, 0xEE]);
        let mut r = BoundedReader::new(&data);
        assert_eq!(SpiceImage::read(&mut r).unwrap(), lz4_image(5));
        assert_eq!(r.remaining(), 1);
        assert!(SpiceImage::decode(&data[..data.len() - 2]).is_err());

        // A cache hit is only its descriptor; the bytes after it are not
        // the image's.
        let mut data = Vec::new();
        descriptor(ImageType::FromCache, 3).write(&mut data);
        data.push(0xEE);
        let mut r = BoundedReader::new(&data);
        assert_eq!(SpiceImage::read(&mut r).unwrap(), from_cache_image(3));
        assert_eq!(r.remaining(), 1);

        // A type this crate does not model keeps every remaining byte.
        let mut data = Vec::new();
        descriptor(ImageType::GlzRgb, 4).write(&mut data);
        data.extend_from_slice(&[1, 2, 3]);
        assert_eq!(
            SpiceImage::decode(&data).unwrap().payload,
            ImagePayload::Other(vec![1, 2, 3])
        );
    }
}
