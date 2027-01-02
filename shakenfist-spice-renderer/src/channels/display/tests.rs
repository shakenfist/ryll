//! The display channel's tests, one file per subject.
//!
//! Most names are imported from their child module below. `stream_report_should_send`,
//! `clamp_stream_report_params`, `MAX_CONCURRENT_STREAMS`, `StreamState` and `MAX_RECENT_DECODES` instead
//! arrive through `use super::*`, because `display.rs` imports them itself; phase 4 drops those imports and
//! these tests must then import them by name.

use super::draw_decode::{
    decode_copy_bits, decode_draw_alpha_blend, decode_draw_blend, decode_draw_fill,
    decode_draw_opaque, decode_draw_solid_fill, decode_draw_transparent, AlphaBlend, BlendOutcome,
    CopyBitsOutcome, FillOutcome, OpaqueOutcome, SolidFillOutcome, TransparentOutcome,
};
use super::images::{glz_stream_limit, inflate_glz_stream, InflateGlzError};
use super::send::preferred_video_codecs;
use super::stream_report::{
    STREAM_REPORT_DROP_SEQ_LEN_LIMIT, STREAM_REPORT_MAX_TIMEOUT_MS, STREAM_REPORT_MIN_TIMEOUT_MS,
    STREAM_REPORT_MIN_WINDOW_SIZE,
};
#[cfg(feature = "h264-decode")]
use super::streams::H264_NO_PICTURE_WARN_FRAMES;
use super::telemetry::{push_ack_interval, recent_decode_duration_stats, RECENT_ACK_INTERVALS_CAP};
use super::*;
use crate::channels::test_support::{loopback, NullTraffic, TestChannelPeers};
use shakenfist_spice_protocol::constants::{
    bitmap_flags, bitmap_fmt, clip_type, image_compression, ropd,
};
use shakenfist_spice_protocol::messages::{
    BinaryData, BitmapHeader, BitmapPalette, BitmapPayload, Clip, DrawCopyBuilder, ImageDescriptor,
    ImagePayload, JpegAlphaHeader, SpiceBlackness, SpiceImage, StreamDataHeader, StreamDataSized,
};
use shakenfist_spice_protocol::parse::read_u32_le;
use shakenfist_spice_protocol::{ImageType, IMAGE_FLAGS_CACHE_ME, IMAGE_FLAGS_CACHE_REPLACE_ME};

mod dispatch;
mod draw_decode;
mod draw_ops;
mod glz;
mod image_cache;
mod images;
mod link_up;
mod stream_compositing;
mod stream_report;
mod streams;
mod support;
mod telemetry;
use support::*;
