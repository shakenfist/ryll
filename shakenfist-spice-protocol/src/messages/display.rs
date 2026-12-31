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
//! moving them onto [`BoundedReader`] is shakenfist/ryll#136.
use super::WireType;
use crate::reader::{BoundedReader, LinkError};

mod draw_copy;
mod draw_ops;
mod geometry;
mod image;
mod stream;
mod surface;

pub use draw_copy::*;
pub use draw_ops::*;
pub use geometry::*;
pub use image::*;
pub use stream::*;
pub use surface::*;

fn write_sized_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// `SPICE_MSGC_DISPLAY_INIT` (client to server): the client's pixmap cache
/// and GLZ dictionary. spice.proto makes both sizes signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInit {
    pub cache_id: u8,
    /// In pixels.
    pub cache_size: i64,
    pub glz_dict_id: u8,
    /// In pixels.
    pub glz_dict_window: i32,
}

impl WireType for DisplayInit {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(DisplayInit {
            cache_id: r.read_u8()?,
            cache_size: i64::from_le_bytes(r.read_array()?),
            glz_dict_id: r.read_u8()?,
            glz_dict_window: r.read_i32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.cache_id);
        out.extend_from_slice(&self.cache_size.to_le_bytes());
        out.push(self.glz_dict_id);
        out.extend_from_slice(&self.glz_dict_window.to_le_bytes());
    }
}

/// `SPICE_MSGC_DISPLAY_STREAM_REPORT` (client to server): how a stream's
/// frames have been arriving.
///
/// `num_frames == 0` with `num_drops == u32::MAX` says the client cannot
/// decode the stream, and `audio_delay == u32::MAX` says there is no audio
/// playback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamReport {
    pub stream_id: u32,
    pub unique_id: u32,
    pub start_frame_mm_time: u32,
    pub end_frame_mm_time: u32,
    pub num_frames: u32,
    pub num_drops: u32,
    pub last_frame_delay: i32,
    pub audio_delay: u32,
}

impl StreamReport {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 32;
}

impl WireType for StreamReport {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(StreamReport {
            stream_id: r.read_u32()?,
            unique_id: r.read_u32()?,
            start_frame_mm_time: r.read_u32()?,
            end_frame_mm_time: r.read_u32()?,
            num_frames: r.read_u32()?,
            num_drops: r.read_u32()?,
            last_frame_delay: r.read_i32()?,
            audio_delay: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        for v in [
            self.stream_id,
            self.unique_id,
            self.start_frame_mm_time,
            self.end_frame_mm_time,
            self.num_frames,
            self.num_drops,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.last_frame_delay.to_le_bytes());
        out.extend_from_slice(&self.audio_delay.to_le_bytes());
    }
}

/// `SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION` (client to server).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferredCompression {
    /// An `image_compression::*` value.
    pub image_compression: u8,
}

impl WireType for PreferredCompression {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(PreferredCompression {
            image_compression: r.read_u8()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.push(self.image_compression);
    }
}

/// `SPICE_MSGC_DISPLAY_PREFERRED_VIDEO_CODEC_TYPE` (client to server): a
/// `u8` count, then that many `SPICE_VIDEO_CODEC_TYPE_*` bytes, most
/// preferred first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferredVideoCodecType {
    /// At most 255, the most the count can say.
    pub codecs: Vec<u8>,
}

impl WireType for PreferredVideoCodecType {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        let count = r.read_u8()? as usize;
        Ok(PreferredVideoCodecType {
            codecs: r.read_bytes(count)?.to_vec(),
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        debug_assert!(self.codecs.len() <= u8::MAX as usize);
        out.push(self.codecs.len() as u8);
        out.extend_from_slice(&self.codecs);
    }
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

#[cfg(test)]
mod tests {
    use super::test_support::le32;
    use super::*;
    use crate::messages::assert_round_trip;

    // --- Client message tests ---

    #[test]
    fn client_messages_round_trip() {
        assert_round_trip(&DisplayInit {
            cache_id: 1,
            cache_size: -1,
            glz_dict_id: 1,
            glz_dict_window: i32::MIN,
        });
        assert_round_trip(&StreamReport {
            stream_id: 0x1111_2222,
            unique_id: 0xdead_beef,
            start_frame_mm_time: 100,
            end_frame_mm_time: 200,
            num_frames: 5,
            num_drops: 1,
            last_frame_delay: -42,
            audio_delay: u32::MAX,
        });
        assert_round_trip(&PreferredCompression {
            image_compression: crate::constants::image_compression::AUTO_GLZ,
        });
        assert_round_trip(&PreferredVideoCodecType { codecs: Vec::new() });
        assert_round_trip(&PreferredVideoCodecType { codecs: vec![3, 1] });
    }

    /// The bytes ryll's display channel sends at link-up, laid out from
    /// spice.proto's client messages.
    #[test]
    fn client_messages_write_spice_proto_layout() {
        let mut init = Vec::new();
        DisplayInit {
            cache_id: 1,
            cache_size: 20 * 1024 * 1024,
            glz_dict_id: 1,
            glz_dict_window: 3 * 1024 * 1024,
        }
        .write(&mut init);
        // uint8 id; int64 size; uint8 id; int32 window.
        assert_eq!(
            init,
            vec![1, 0x00, 0x00, 0x40, 0x01, 0, 0, 0, 0, 1, 0x00, 0x00, 0x30, 0x00]
        );
        assert_eq!(
            DisplayInit::decode(&init).expect("decodes").cache_size,
            20 * 1024 * 1024
        );

        let mut report = Vec::new();
        StreamReport {
            stream_id: 0x1111_2222,
            unique_id: 0xdead_beef,
            start_frame_mm_time: 100,
            end_frame_mm_time: 200,
            num_frames: 5,
            num_drops: 1,
            last_frame_delay: -42,
            audio_delay: u32::MAX,
        }
        .write(&mut report);
        let mut expected = le32(&[0x1111_2222, 0xdead_beef, 100, 200, 5, 1]);
        expected.extend_from_slice(&(-42i32).to_le_bytes());
        expected.extend_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(report, expected);
        assert_eq!(report.len(), StreamReport::SIZE);

        let mut codecs = Vec::new();
        PreferredVideoCodecType { codecs: vec![3, 1] }.write(&mut codecs);
        assert_eq!(codecs, vec![2, 3, 1]);
        assert!(PreferredVideoCodecType::decode(&[2, 3]).is_err());
    }
}
