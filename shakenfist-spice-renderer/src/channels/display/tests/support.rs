//! Helpers shared by more than one of the display channel test files.

use super::*;

/// Build a `DisplayChannel` wired to a loopback socket.
pub(super) async fn test_display_channel() -> (DisplayChannel, TestChannelPeers) {
    let (channel, peers, _primary) = test_display_channel_full().await;
    (channel, peers)
}

/// A channel, its peers, and the handle it publishes the primary
/// surface's size through. The `SessionState` the handle came from
/// is dropped at once: the handle holds the sender itself, as it
/// does in a session once the main channel's task has ended.
pub(super) async fn test_display_channel_full(
) -> (DisplayChannel, TestChannelPeers, PrimarySurfaceSize) {
    let (stream, events, peers) = loopback().await;
    let primary = crate::session_state::SessionState::new().primary_surface_size();
    let channel = DisplayChannel::new(
        0,
        stream,
        events,
        primary.clone(),
        None,
        Arc::new(ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(DisplaySnapshot::default())),
        DisplayChannel::new_shared_glz_dictionary(1024 * 1024),
        LogConfig::default(),
        Arc::new(MmClock::new()),
        H264Offer::default(),
        1024 * 1024,
        image_compression::AUTO_GLZ,
    );
    (channel, peers, primary)
}

/// A `SpiceMsgSurfaceCreate` payload for `surface_id`.
pub(super) fn surface_create_payload(surface_id: u32, width: u32, height: u32) -> Vec<u8> {
    let mut v = Vec::new();
    SurfaceCreate {
        surface_id,
        width,
        height,
        format: 32,
        flags: 1,
    }
    .write(&mut v);
    v
}

/// Create surface `surface_id` on `channel`: a stream paints only
/// on a surface the channel has seen created.
pub(super) async fn create_surface(
    channel: &mut DisplayChannel,
    surface_id: u32,
    size: (u32, u32),
) {
    channel
        .handle_message(
            display_server::SURFACE_CREATE,
            &surface_create_payload(surface_id, size.0, size.1),
        )
        .await
        .expect("surface_create must not error");
}

/// A minimal 64x64 `SpiceMsgDisplayStreamCreate` payload, with no clip.
pub(super) fn stream_create_payload(stream_id: u32, codec_type: u8) -> Vec<u8> {
    stream_create_payload_with_dest(
        stream_id,
        codec_type,
        Rect {
            top: 0,
            left: 0,
            bottom: 64,
            right: 64,
        },
    )
}

/// As `stream_create_payload`, with the dest rect the server asks
/// for. A server chooses this rect, so it is free to send one that
/// encloses nothing.
pub(super) fn stream_create_payload_with_dest(
    stream_id: u32,
    codec_type: u8,
    dest: Rect,
) -> Vec<u8> {
    stream_create_payload_full(
        stream_id,
        codec_type,
        dest,
        Clip::none(),
        stream_flags::TOP_DOWN,
        (64, 64),
    )
}

/// As `stream_create_payload_with_dest`, with the clip and the
/// stream flags too.
///
/// `TOP_DOWN` is what spice-server and andris send, so it is what
/// the other helpers pass; a test that wants the bottom-up path
/// asks for it here.
pub(super) fn stream_create_payload_full(
    stream_id: u32,
    codec_type: u8,
    dest: Rect,
    clip: Clip,
    flags: u8,
    stream_size: (u32, u32),
) -> Vec<u8> {
    let mut v = Vec::new();
    StreamCreate {
        surface_id: 0,
        id: stream_id,
        flags,
        codec_type,
        stamp: 0,
        stream_width: stream_size.0,
        stream_height: stream_size.1,
        src_width: 0,
        src_height: 0,
        dest,
        clip,
    }
    .write(&mut v);
    v
}

/// SpiceRect as (top, left, bottom, right), the wire order.
pub(super) type WireRect = (u32, u32, u32, u32);

pub(super) fn rect((top, left, bottom, right): WireRect) -> Rect {
    Rect {
        top: top as i32,
        left: left as i32,
        bottom: bottom as i32,
        right: right as i32,
    }
}

/// A DRAW_COPY payload drawing `image` at (0, 0) from `src_rect`.
///
/// An empty `clip_rects` sends clip type NONE, otherwise RECTS.
pub(super) fn draw_copy_payload(
    src_rect: WireRect,
    clip_rects: &[WireRect],
    image: &SpiceImage,
) -> Vec<u8> {
    let base = DrawBase {
        surface_id: 0,
        bbox: rect((0, 0, 1, 1)),
        clip: if clip_rects.is_empty() {
            Clip::none()
        } else {
            Clip::rects(clip_rects.iter().copied().map(rect).collect())
        },
    };
    DrawCopyBuilder::new(&base, image, rect(src_rect)).build()
}

pub(super) fn image_descriptor(
    id: u64,
    image_type: ImageType,
    flags: u8,
    width: u32,
    height: u32,
) -> ImageDescriptor {
    ImageDescriptor {
        image_id: id,
        image_type: image_type as u8,
        flags,
        width,
        height,
    }
}

/// A top-down 32-bit BGRX Pixmap SpiceImage.
pub(super) fn pixmap_image(
    id: u64,
    flags: u8,
    width: u32,
    height: u32,
    stride: u32,
    pixels: &[u8],
) -> SpiceImage {
    SpiceImage {
        descriptor: image_descriptor(id, ImageType::Pixmap, flags, width, height),
        payload: ImagePayload::Bitmap(BitmapPayload {
            header: BitmapHeader {
                format: bitmap_fmt::BIT32,
                flags: bitmap_flags::TOP_DOWN,
                x: width,
                y: height,
                stride,
                palette: BitmapPalette::None,
            },
            data: pixels.to_vec(),
        }),
    }
}

/// A cache hit on `id`, claiming `width` x `height`.
///
/// Only the descriptor: FromCache carries no data after it, so with
/// no mask following, the image ends the payload as it does on the
/// wire.
pub(super) fn from_cache_image(
    image_type: ImageType,
    id: u64,
    width: u32,
    height: u32,
) -> SpiceImage {
    SpiceImage {
        descriptor: image_descriptor(id, image_type, 0, width, height),
        payload: ImagePayload::FromCache,
    }
}

/// (left, top, width, height, pixels) of each ImageReady emitted so
/// far.
pub(super) fn drain_image_events(
    peers: &mut TestChannelPeers,
) -> Vec<(u32, u32, u32, u32, Vec<u8>)> {
    let mut out = Vec::new();
    while let Ok(event) = peers.events.try_recv() {
        if let ChannelEvent::ImageReady {
            left,
            top,
            width,
            height,
            pixels,
            ..
        } = event
        {
            out.push((left, top, width, height, pixels));
        }
    }
    out
}

/// Draw a 2x2 Pixmap with CACHE_ME, so it is cached as `id`. Its
/// BGRX bytes are 1 to 16 in order.
pub(super) async fn cache_2x2_pixmap(
    channel: &mut DisplayChannel,
    peers: &mut TestChannelPeers,
    id: u64,
) {
    let pixels: Vec<u8> = (1..=16).collect();
    let image = pixmap_image(id, IMAGE_FLAGS_CACHE_ME, 2, 2, 8, &pixels);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");
    assert_eq!(
        drain_image_events(peers).len(),
        1,
        "the pixmap itself is drawn"
    );
}

/// A DRAW_ALPHA_BLEND of all of `image`, with its top left at (left, top).
pub(super) fn alpha_blend((left, top): (u32, u32), alpha: u8, image: &SpiceImage) -> Vec<u8> {
    let (width, height) = (image.descriptor.width, image.descriptor.height);
    let mut payload = Vec::new();
    DrawBase {
        surface_id: 0,
        bbox: rect((top, left, top + height, left + width)),
        clip: Clip::none(),
    }
    .write(&mut payload);
    payload.extend_from_slice(&[0, alpha]); // alpha_flags, alpha
    let image_at = payload.len() + 4 + Rect::SIZE;
    payload.extend_from_slice(&(image_at as u32).to_le_bytes());
    rect((0, 0, height, width)).write(&mut payload);
    image.write(&mut payload);
    payload
}
