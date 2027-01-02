//! The display channel's tests, one file per subject.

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
use shakenfist_spice_protocol::constants::{clip_type, image_compression, ropd};
use shakenfist_spice_protocol::messages::{
    BitmapPalette, BitmapPayload, Clip, DrawCopyBuilder, ImagePayload, JpegAlphaHeader,
    SpiceBlackness, SpiceImage, StreamDataHeader, StreamDataSized,
};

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
