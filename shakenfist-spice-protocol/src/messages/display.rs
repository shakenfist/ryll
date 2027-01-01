//! Display channel messages and the draw types they carry.
//!
//! Layouts follow spice-common's `spice.proto`, `channel DisplayChannel`
//! and the structs before it. spice.proto's `Rect` and `Point` are
//! signed, so their fields are `i32`; ryll's renderer has always used the
//! same bits as `u32`, and casts at its call sites.
//!
//! Images inside a draw message are addressed by pointers, which are
//! offsets from the start of the message body. [`DrawCopy`] holds its
//! images resolved; [`SpiceCopy`] is the same body as it is on the wire.
//!
//! The draw bodies other than DRAW_COPY's and DRAW_BLEND's (`SpiceFill`,
//! `SpiceOpaque` and the rest) are still `io::Result` readers over a slice;
//! moving them onto
//! [`BoundedReader`](crate::reader::BoundedReader) is shakenfist/ryll#136.

mod client;
mod draw_copy;
mod draw_ops;
mod geometry;
mod image;
mod stream;
mod surface;

pub use client::*;
pub use draw_copy::*;
pub use draw_ops::*;
pub use geometry::*;
pub use image::*;
pub use stream::*;
pub use surface::*;

/// Write spice.proto's `u32` size prefix then the bytes. Kept here because
/// `image.rs` (BinaryData) and `stream.rs` (StreamData, StreamDataSized) both use it.
fn write_sized_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

#[cfg(test)]
mod test_support {
    use super::*;
    use crate::constants::{bitmap_flags, bitmap_fmt, ImageType};

    pub(super) fn le32(values: &[u32]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    pub(super) fn rect(top: i32, left: i32, bottom: i32, right: i32) -> Rect {
        Rect {
            top,
            left,
            bottom,
            right,
        }
    }

    pub(super) fn descriptor(image_type: ImageType, id: u64) -> ImageDescriptor {
        ImageDescriptor {
            image_id: id,
            image_type: image_type as u8,
            flags: 0,
            width: 2,
            height: 2,
        }
    }

    /// A top-down 32-bit 2x2 bitmap whose rows are padded to 12 bytes.
    pub(super) fn bitmap_image(id: u64) -> SpiceImage {
        SpiceImage {
            descriptor: descriptor(ImageType::Pixmap, id),
            payload: ImagePayload::Bitmap(BitmapPayload {
                header: BitmapHeader {
                    format: bitmap_fmt::BIT32,
                    flags: bitmap_flags::TOP_DOWN,
                    x: 2,
                    y: 2,
                    stride: 12,
                    palette: BitmapPalette::None,
                },
                data: (1..=24).collect(),
            }),
        }
    }

    pub(super) fn jpeg_image(id: u64) -> SpiceImage {
        SpiceImage {
            descriptor: descriptor(ImageType::Jpeg, id),
            payload: ImagePayload::Jpeg(BinaryData {
                data: vec![0xFF, 0xD8, 0xFF, 0xD9],
            }),
        }
    }

    pub(super) fn from_cache_image(id: u64) -> SpiceImage {
        SpiceImage {
            descriptor: descriptor(ImageType::FromCache, id),
            payload: ImagePayload::FromCache,
        }
    }

    /// An LZ4 image whose body is top-down, 32-bit, and one 3-byte block.
    pub(super) fn lz4_image(id: u64) -> SpiceImage {
        SpiceImage {
            descriptor: descriptor(ImageType::Lz4, id),
            payload: ImagePayload::Lz4(BinaryData {
                data: vec![1, 8, 0, 0, 0, 3, 0xAA, 0xBB, 0xCC],
            }),
        }
    }

    /// A QUIC image, which this crate does not model: its bytes are kept
    /// as they are.
    pub(super) fn other_image(id: u64) -> SpiceImage {
        SpiceImage {
            descriptor: descriptor(ImageType::Quic, id),
            payload: ImagePayload::Other(vec![1, 8, 0, 0, 0, 3, 0xAA, 0xBB, 0xCC]),
        }
    }
}
