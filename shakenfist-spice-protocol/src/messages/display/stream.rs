//! Video stream messages, server to client.

use super::{write_sized_bytes, BinaryData, Clip, Rect};
use crate::messages::WireType;
use crate::reader::{BoundedReader, LinkError};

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
/// sending [`StreamReport`](super::StreamReport)s for a stream.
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

#[cfg(test)]
mod tests {
    use super::super::test_support::{le32, rect};
    use super::*;
    use crate::constants::clip_type;
    use crate::messages::assert_round_trip;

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
}
