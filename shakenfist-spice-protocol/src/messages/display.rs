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

pub use draw_copy::*;
pub use draw_ops::*;
pub use geometry::*;
pub use image::*;

fn write_sized_bytes(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
}

/// `SPICE_MSG_DISPLAY_SURFACE_CREATE` (server to client).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceCreate {
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    /// A `surface_fmt::*` value.
    pub format: u32,
    /// `SPICE_SURFACE_FLAGS_*`: bit 0 is PRIMARY.
    pub flags: u32,
}

impl SurfaceCreate {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 20;
}

impl WireType for SurfaceCreate {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(SurfaceCreate {
            surface_id: r.read_u32()?,
            width: r.read_u32()?,
            height: r.read_u32()?,
            format: r.read_u32()?,
            flags: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        for v in [
            self.surface_id,
            self.width,
            self.height,
            self.format,
            self.flags,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// `SPICE_MSG_DISPLAY_SURFACE_DESTROY` (server to client).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceDestroy {
    pub surface_id: u32,
}

impl WireType for SurfaceDestroy {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(SurfaceDestroy {
            surface_id: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.surface_id.to_le_bytes());
    }
}

/// One head of a [`DisplayMonitorsConfig`] (spice.proto `Head`). Unlike
/// the vdagent's monitor positions, spice.proto makes `x` and `y`
/// unsigned here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayHead {
    pub monitor_id: u32,
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
    pub flags: u32,
}

impl DisplayHead {
    /// The size on the wire, in bytes.
    pub const SIZE: usize = 28;
}

impl WireType for DisplayHead {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(DisplayHead {
            monitor_id: r.read_u32()?,
            surface_id: r.read_u32()?,
            width: r.read_u32()?,
            height: r.read_u32()?,
            x: r.read_u32()?,
            y: r.read_u32()?,
            flags: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        for v in [
            self.monitor_id,
            self.surface_id,
            self.width,
            self.height,
            self.x,
            self.y,
            self.flags,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

/// `SPICE_MSG_DISPLAY_MONITORS_CONFIG` (server to client): a `u16` count,
/// a `u16` `max_allowed`, then that many [`DisplayHead`]s.
///
/// Not the guest agent's monitors message, which is
/// [`vd_agent::MonitorsConfig`](super::vd_agent::MonitorsConfig).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayMonitorsConfig {
    pub max_allowed: u16,
    /// At most `u16::MAX` heads, the most the count can say.
    pub heads: Vec<DisplayHead>,
}

impl WireType for DisplayMonitorsConfig {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        let count = r.read_u16()? as usize;
        let max_allowed = r.read_u16()?;
        r.check_count("monitors_config count", count, DisplayHead::SIZE)?;
        let mut heads = Vec::with_capacity(count);
        for _ in 0..count {
            heads.push(DisplayHead::read(r)?);
        }
        Ok(DisplayMonitorsConfig { max_allowed, heads })
    }

    fn write(&self, out: &mut Vec<u8>) {
        debug_assert!(self.heads.len() <= u16::MAX as usize);
        out.extend_from_slice(&(self.heads.len() as u16).to_le_bytes());
        out.extend_from_slice(&self.max_allowed.to_le_bytes());
        for head in &self.heads {
            head.write(out);
        }
    }
}

/// `SPICE_MSG_DISPLAY_STREAM_CREATE` (server to client): a video stream
/// drawn into `dest` on a surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamCreate {
    pub surface_id: u32,
    pub id: u32,
    /// `stream_flags::*`.
    pub flags: u8,
    /// A `SPICE_VIDEO_CODEC_TYPE_*` value.
    pub codec_type: u8,
    pub stamp: u64,
    pub stream_width: u32,
    pub stream_height: u32,
    pub src_width: u32,
    pub src_height: u32,
    pub dest: Rect,
    pub clip: Clip,
}

impl StreamCreate {
    /// The size with a clip of type NONE.
    pub const MIN_SIZE: usize = 51;
}

impl WireType for StreamCreate {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(StreamCreate {
            surface_id: r.read_u32()?,
            id: r.read_u32()?,
            flags: r.read_u8()?,
            codec_type: r.read_u8()?,
            stamp: r.read_u64()?,
            stream_width: r.read_u32()?,
            stream_height: r.read_u32()?,
            src_width: r.read_u32()?,
            src_height: r.read_u32()?,
            dest: Rect::read(r)?,
            clip: Clip::read(r)?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.surface_id.to_le_bytes());
        out.extend_from_slice(&self.id.to_le_bytes());
        out.push(self.flags);
        out.push(self.codec_type);
        out.extend_from_slice(&self.stamp.to_le_bytes());
        for v in [
            self.stream_width,
            self.stream_height,
            self.src_width,
            self.src_height,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        self.dest.write(out);
        self.clip.write(out);
    }
}

/// spice.proto `StreamDataHeader`: which stream a frame belongs to, and
/// when to show it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamDataHeader {
    pub id: u32,
    pub multi_media_time: u32,
}

impl WireType for StreamDataHeader {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(StreamDataHeader {
            id: r.read_u32()?,
            multi_media_time: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.id.to_le_bytes());
        out.extend_from_slice(&self.multi_media_time.to_le_bytes());
    }
}

/// `SPICE_MSG_DISPLAY_STREAM_DATA` (server to client): one encoded frame,
/// as a `u32` size and that many bytes.
///
/// [`StreamDataRef`] is the same message with the frame borrowed from the
/// body, for a reader that need not copy it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamData {
    pub base: StreamDataHeader,
    pub data: Vec<u8>,
}

/// A [`StreamData`] whose frame borrows the message body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamDataRef<'a> {
    pub base: StreamDataHeader,
    pub data: &'a [u8],
}

impl<'a> StreamDataRef<'a> {
    /// Parse a body without copying its frame. [`StreamData::read`] is
    /// this plus the copy.
    ///
    /// # Errors
    ///
    /// [`LinkError::Truncated`] if the header, the size or the frame runs
    /// past the end of `r`.
    pub fn read(r: &mut BoundedReader<'a>) -> Result<Self, LinkError> {
        Ok(StreamDataRef {
            base: StreamDataHeader::read(r)?,
            data: BinaryData::read_data(r)?,
        })
    }
}

impl From<StreamDataRef<'_>> for StreamData {
    fn from(frame: StreamDataRef<'_>) -> Self {
        StreamData {
            base: frame.base,
            data: frame.data.to_vec(),
        }
    }
}

impl WireType for StreamData {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        StreamDataRef::read(r).map(StreamData::from)
    }

    fn write(&self, out: &mut Vec<u8>) {
        self.base.write(out);
        write_sized_bytes(out, &self.data);
    }
}

/// `SPICE_MSG_DISPLAY_STREAM_DATA_SIZED` (server to client): a frame that
/// also carries its size and destination, for a stream whose size
/// changes.
///
/// [`StreamDataSizedRef`] is the same message with the frame borrowed from
/// the body, for a reader that need not copy it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDataSized {
    pub base: StreamDataHeader,
    pub width: u32,
    pub height: u32,
    pub dest: Rect,
    pub data: Vec<u8>,
}

/// A [`StreamDataSized`] whose frame borrows the message body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamDataSizedRef<'a> {
    pub base: StreamDataHeader,
    pub width: u32,
    pub height: u32,
    pub dest: Rect,
    pub data: &'a [u8],
}

impl<'a> StreamDataSizedRef<'a> {
    /// Parse a body without copying its frame. [`StreamDataSized::read`]
    /// is this plus the copy.
    ///
    /// # Errors
    ///
    /// [`LinkError::Truncated`] if the fixed fields, the size or the frame
    /// runs past the end of `r`.
    pub fn read(r: &mut BoundedReader<'a>) -> Result<Self, LinkError> {
        Ok(StreamDataSizedRef {
            base: StreamDataHeader::read(r)?,
            width: r.read_u32()?,
            height: r.read_u32()?,
            dest: Rect::read(r)?,
            data: BinaryData::read_data(r)?,
        })
    }
}

impl From<StreamDataSizedRef<'_>> for StreamDataSized {
    fn from(frame: StreamDataSizedRef<'_>) -> Self {
        StreamDataSized {
            base: frame.base,
            width: frame.width,
            height: frame.height,
            dest: frame.dest,
            data: frame.data.to_vec(),
        }
    }
}

impl WireType for StreamDataSized {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        StreamDataSizedRef::read(r).map(StreamDataSized::from)
    }

    fn write(&self, out: &mut Vec<u8>) {
        self.base.write(out);
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        self.dest.write(out);
        write_sized_bytes(out, &self.data);
    }
}

/// `SPICE_MSG_DISPLAY_STREAM_CLIP` (server to client): a stream's new
/// clip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamClip {
    pub id: u32,
    pub clip: Clip,
}

impl WireType for StreamClip {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(StreamClip {
            id: r.read_u32()?,
            clip: Clip::read(r)?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.id.to_le_bytes());
        self.clip.write(out);
    }
}

/// `SPICE_MSG_DISPLAY_STREAM_DESTROY` (server to client).
/// `STREAM_DESTROY_ALL` has an empty body and needs no type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDestroy {
    pub id: u32,
}

impl WireType for StreamDestroy {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(StreamDestroy { id: r.read_u32()? })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.id.to_le_bytes());
    }
}

/// `SPICE_MSG_DISPLAY_STREAM_ACTIVATE_REPORT` (server to client): start
/// sending [`StreamReport`]s for a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamActivateReport {
    pub stream_id: u32,
    pub unique_id: u32,
    pub max_window_size: u32,
    pub timeout_ms: u32,
}

impl WireType for StreamActivateReport {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(StreamActivateReport {
            stream_id: r.read_u32()?,
            unique_id: r.read_u32()?,
            max_window_size: r.read_u32()?,
            timeout_ms: r.read_u32()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        for v in [
            self.stream_id,
            self.unique_id,
            self.max_window_size,
            self.timeout_ms,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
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
    use super::test_support::{le32, rect};
    use super::*;
    use crate::constants::clip_type;
    use crate::messages::assert_round_trip;

    // --- Surface and monitors tests ---

    #[test]
    fn surface_messages_round_trip() {
        assert_round_trip(&SurfaceCreate {
            surface_id: 0,
            width: 1024,
            height: 768,
            format: crate::constants::surface_fmt::FMT_32_XRGB,
            flags: 1,
        });
        assert_round_trip(&SurfaceDestroy { surface_id: 3 });
    }

    #[test]
    fn surface_create_decodes_spice_proto_layout() {
        let data = le32(&[0, 1024, 768, 32, 1]);
        assert_eq!(
            SurfaceCreate::decode(&data).expect("decodes"),
            SurfaceCreate {
                surface_id: 0,
                width: 1024,
                height: 768,
                format: 32,
                flags: 1,
            }
        );
        assert!(SurfaceCreate::decode(&data[..19]).is_err());
        assert_eq!(
            SurfaceDestroy::decode(&[7, 0, 0, 0]),
            Ok(SurfaceDestroy { surface_id: 7 })
        );
        assert!(SurfaceDestroy::decode(&[7, 0, 0]).is_err());
    }

    fn head(monitor_id: u32) -> DisplayHead {
        DisplayHead {
            monitor_id,
            surface_id: 0,
            width: 1920,
            height: 1080,
            x: 1920 * monitor_id,
            y: 0,
            flags: 0,
        }
    }

    #[test]
    fn monitors_config_round_trips() {
        assert_round_trip(&DisplayHead { y: 10, ..head(1) });
        assert_round_trip(&DisplayMonitorsConfig {
            max_allowed: 4,
            heads: Vec::new(),
        });
        assert_round_trip(&DisplayMonitorsConfig {
            max_allowed: 4,
            heads: vec![head(0), head(1)],
        });
    }

    #[test]
    fn monitors_config_decodes_spice_proto_layout() {
        // uint16 count; uint16 max_allowed; Head (seven uint32s) * count.
        let mut data = vec![1, 0, 4, 0];
        data.extend_from_slice(&le32(&[0, 0, 1920, 1080, 0, 0, 0]));
        assert_eq!(
            DisplayMonitorsConfig::decode(&data).expect("decodes"),
            DisplayMonitorsConfig {
                max_allowed: 4,
                heads: vec![head(0)],
            }
        );
        // A count the body cannot hold is refused before reserving.
        data[0] = 2;
        assert!(matches!(
            DisplayMonitorsConfig::decode(&data),
            Err(LinkError::TooLarge { .. })
        ));
    }

    // --- Stream tests ---

    fn stream_create() -> StreamCreate {
        StreamCreate {
            surface_id: 0,
            id: 7,
            flags: crate::constants::stream_flags::TOP_DOWN,
            codec_type: 1,
            stamp: 0x0102_0304_0506_0708,
            stream_width: 640,
            stream_height: 480,
            src_width: 1280,
            src_height: 960,
            dest: rect(10, 20, 490, 660),
            clip: Clip::none(),
        }
    }

    #[test]
    fn stream_messages_round_trip() {
        assert_round_trip(&stream_create());
        assert_round_trip(&StreamCreate {
            clip: Clip::rects(vec![rect(10, 20, 100, 200)]),
            ..stream_create()
        });
        assert_round_trip(&StreamDataHeader {
            id: u32::MAX,
            multi_media_time: 0,
        });
        let base = StreamDataHeader {
            id: 7,
            multi_media_time: 12345,
        };
        assert_round_trip(&StreamData {
            base,
            data: vec![0xff, 0xd8, 0xff, 0xd9],
        });
        assert_round_trip(&StreamData {
            base,
            data: Vec::new(),
        });
        assert_round_trip(&StreamDataSized {
            base,
            width: 320,
            height: 240,
            dest: rect(0, 0, 240, 320),
            data: vec![1, 2, 3],
        });
        assert_round_trip(&StreamClip {
            id: 7,
            clip: Clip::rects(vec![rect(1, 2, 3, 4)]),
        });
        assert_round_trip(&StreamDestroy { id: 7 });
        assert_round_trip(&StreamActivateReport {
            stream_id: 7,
            unique_id: 9,
            max_window_size: 30,
            timeout_ms: 1000,
        });
    }

    #[test]
    fn stream_create_decodes_spice_proto_layout() {
        // surface_id, id (uint32 each); flags, codec_type (uint8 each);
        // stamp (uint64); stream and src sizes (four uint32s); dest Rect;
        // Clip.
        let mut data = le32(&[0, 7]);
        data.extend_from_slice(&[1, 1]);
        data.extend_from_slice(&0x0102_0304_0506_0708u64.to_le_bytes());
        data.extend_from_slice(&le32(&[640, 480, 1280, 960, 10, 20, 490, 660]));
        data.push(clip_type::NONE);
        assert_eq!(data.len(), StreamCreate::MIN_SIZE);
        assert_eq!(
            StreamCreate::decode(&data).expect("decodes"),
            stream_create()
        );
        // Ryll's renderer used to accept 50 bytes, stopping before the
        // clip; spice.proto makes the clip type part of the message.
        assert!(StreamCreate::decode(&data[..50]).is_err());
    }

    #[test]
    fn stream_data_decodes_spice_proto_layout() {
        // StreamDataHeader (id, multi_media_time); uint32 data_size; data.
        let mut data = le32(&[7, 12345, 3]);
        data.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]); // one trailing byte
        let frame = StreamData::decode(&data).expect("decodes");
        assert_eq!(frame.base.id, 7);
        assert_eq!(frame.base.multi_media_time, 12345);
        assert_eq!(frame.data, vec![0xaa, 0xbb, 0xcc]);
        // A data_size running past the body is refused.
        assert!(StreamData::decode(&data[..14]).is_err());

        // ... plus uint32 width, height and a dest Rect before data_size.
        let mut sized = le32(&[7, 12345, 320, 240, 0, 0, 240, 320, 2]);
        sized.extend_from_slice(&[0xaa, 0xbb]);
        let frame = StreamDataSized::decode(&sized).expect("decodes");
        assert_eq!((frame.width, frame.height), (320, 240));
        assert_eq!(frame.dest, rect(0, 0, 240, 320));
        assert_eq!(frame.data, vec![0xaa, 0xbb]);
        assert!(StreamDataSized::decode(&sized[..37]).is_err());
    }

    #[test]
    fn stream_data_refs_borrow_the_frame_the_owned_readers_copy() {
        let mut data = le32(&[7, 12345, 3]);
        data.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
        let mut r = BoundedReader::new(&data);
        let frame = StreamDataRef::read(&mut r).expect("decodes");
        assert_eq!(frame.data, &data[12..15]);
        assert_eq!(r.position(), 15);
        assert_eq!(StreamData::from(frame), StreamData::decode(&data).unwrap());
        assert!(StreamDataRef::read(&mut BoundedReader::new(&data[..14])).is_err());

        let mut sized = le32(&[7, 12345, 320, 240, 0, 0, 240, 320, 2]);
        sized.extend_from_slice(&[0xaa, 0xbb]);
        let mut r = BoundedReader::new(&sized);
        let frame = StreamDataSizedRef::read(&mut r).expect("decodes");
        assert_eq!(frame.data, &sized[36..]);
        assert_eq!(r.remaining(), 0);
        assert_eq!(
            StreamDataSized::from(frame),
            StreamDataSized::decode(&sized).unwrap()
        );
        assert!(StreamDataSizedRef::read(&mut BoundedReader::new(&sized[..37])).is_err());
    }

    #[test]
    fn small_stream_messages_decode_spice_proto_layout() {
        let mut clip = le32(&[7]);
        clip.push(clip_type::NONE);
        assert_eq!(
            StreamClip::decode(&clip),
            Ok(StreamClip {
                id: 7,
                clip: Clip::none(),
            })
        );
        assert!(StreamClip::decode(&clip[..4]).is_err());
        assert_eq!(
            StreamDestroy::decode(&le32(&[7])),
            Ok(StreamDestroy { id: 7 })
        );
        let report = le32(&[7, 9, 30, 1000]);
        assert_eq!(
            StreamActivateReport::decode(&report),
            Ok(StreamActivateReport {
                stream_id: 7,
                unique_id: 9,
                max_window_size: 30,
                timeout_ms: 1000,
            })
        );
        assert!(StreamActivateReport::decode(&report[..15]).is_err());
    }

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
