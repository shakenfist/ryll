//! The display channel's tests, one file per subject.

use super::*;
use crate::channels::test_support::{loopback, NullTraffic, TestChannelPeers};
use shakenfist_spice_protocol::constants::{clip_type, image_compression};
use shakenfist_spice_protocol::messages::{
    BitmapPalette, BitmapPayload, Clip, DrawCopyBuilder, ImagePayload, JpegAlphaHeader, SpiceImage,
    StreamDataHeader, StreamDataSized,
};

mod dispatch;
mod draw_decode;
mod draw_ops;
mod glz;
mod image_cache;
mod images;
mod link_up;
mod stream_report;
mod streams;
mod support;
mod telemetry;
use support::*;

mod stream_compositing;
