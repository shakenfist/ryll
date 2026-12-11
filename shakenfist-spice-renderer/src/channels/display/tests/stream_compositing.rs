//! The display channel driving stream frames through
//! `stream_compose`: the wiring between a stream's messages and what
//! the channel paints, not the pixel work itself, which is
//! `stream_compose`'s own tests' business.

use super::*;

/// The size of [`mjpeg_test_frame`]'s picture.
const TEST_FRAME: (u32, u32) = (24, 16);

/// A 24x16 MJPEG frame whose pixels all differ, so a row read
/// from the wrong offset or a flip that did not happen shows.
fn mjpeg_test_frame() -> (Vec<u8>, u32, u32) {
    use image::codecs::jpeg::JpegEncoder;

    const W: u32 = TEST_FRAME.0;
    const H: u32 = TEST_FRAME.1;
    let rgb: Vec<u8> = (0..H)
        .flat_map(|y| (0..W).flat_map(move |x| [(x * 10) as u8, (y * 15) as u8, 128]))
        .collect();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode(&rgb, W, H, image::ExtendedColorType::Rgb8)
        .expect("encode the test frame");
    (jpeg, W, H)
}

/// One painted image: where it went, and its pixels.
type PaintedImage = (u32, u32, u32, u32, Vec<u8>);

/// Create a stream with `clip` and `flags`, optionally send it a
/// `STREAM_CLIP` carrying `clip_update`, push one MJPEG frame into
/// the dest `(left, top, right, bottom)`, and return the images
/// the channel emitted.
///
/// The stream's own `STREAM_CREATE` dest is the same rect, so a
/// test that wants the create-time dest and the frame's to differ
/// drives the messages itself.
async fn stream_frame_paints(
    clip: Clip,
    clip_update: Option<Clip>,
    flags: u8,
    dest: Ltrb,
) -> Vec<PaintedImage> {
    stream_frame_paints_declaring((64, 64), TEST_FRAME, clip, clip_update, flags, dest)
        .await
        .0
}

/// The surface every compositing test paints on, larger than any
/// dest they use unless a test says otherwise.
const TEST_SURFACE: (u32, u32) = (64, 64);

/// As [`stream_frame_paints`], with the size `STREAM_CREATE`
/// declares for the stream and the size the frame's
/// `STREAM_DATA_SIZED` declares for itself, and handing back the
/// channel too.
async fn stream_frame_paints_declaring(
    stream_size: (u32, u32),
    frame_size: (u32, u32),
    clip: Clip,
    clip_update: Option<Clip>,
    flags: u8,
    dest: Ltrb,
) -> (Vec<PaintedImage>, DisplayChannel) {
    stream_frame_paints_on(
        Some(TEST_SURFACE),
        stream_size,
        frame_size,
        clip,
        clip_update,
        flags,
        dest,
    )
    .await
}

/// As [`stream_frame_paints_declaring`], on a surface of `surface`'s
/// size, or on one never created.
async fn stream_frame_paints_on(
    surface: Option<(u32, u32)>,
    stream_size: (u32, u32),
    frame_size: (u32, u32),
    clip: Clip,
    clip_update: Option<Clip>,
    flags: u8,
    dest: Ltrb,
) -> (Vec<PaintedImage>, DisplayChannel) {
    let (mut channel, mut peers) = test_display_channel().await;
    if let Some(size) = surface {
        create_surface(&mut channel, 0, size).await;
    }
    let rect = Rect {
        left: dest.0 as i32,
        top: dest.1 as i32,
        right: dest.2 as i32,
        bottom: dest.3 as i32,
    };
    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload_full(
                7,
                SPICE_VIDEO_CODEC_TYPE_MJPEG,
                rect,
                clip,
                flags,
                stream_size,
            ),
        )
        .await
        .expect("stream_create must not error");

    if let Some(clip) = clip_update {
        let mut message = Vec::new();
        StreamClip { id: 7, clip }.write(&mut message);
        channel
            .handle_message(display_server::STREAM_CLIP, &message)
            .await
            .expect("stream_clip must not error");
    }

    channel
        .handle_message(
            display_server::STREAM_DATA_SIZED,
            &stream_data_sized_payload(7, frame_size, dest),
        )
        .await
        .expect("stream_data_sized must not error");

    let mut images = Vec::new();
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
            images.push((left, top, width, height, pixels));
        }
    }
    (images, channel)
}

/// A `STREAM_DATA_SIZED` body carrying [`mjpeg_test_frame`] for
/// stream `id`, declaring `frame_size` and painting into `dest`.
fn stream_data_sized_payload(id: u32, frame_size: (u32, u32), dest: Ltrb) -> Vec<u8> {
    let (jpeg, _, _) = mjpeg_test_frame();
    let mut frame = Vec::new();
    StreamDataSized {
        base: StreamDataHeader {
            id,
            multi_media_time: 0,
        },
        width: frame_size.0,
        height: frame_size.1,
        dest: Rect {
            left: dest.0 as i32,
            top: dest.1 as i32,
            right: dest.2 as i32,
            bottom: dest.3 as i32,
        },
        data: jpeg,
    }
    .write(&mut frame);
    frame
}

/// The rectangles `stream_frame_paints` painted, without their
/// pixels.
fn painted_rects(images: &[PaintedImage]) -> Vec<(u32, u32, u32, u32)> {
    images
        .iter()
        .map(|&(left, top, width, height, _)| (left, top, width, height))
        .collect()
}

/// The dest every compositing test uses, and the clip rectangles
/// below are inside it: 16x8 at (4, 2), which is smaller than the
/// 24x16 frame, so every one of these also scales.
const COMPOSE_DEST: Ltrb = (4, 2, 20, 10);

fn clip_rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
    Rect {
        left,
        top,
        right,
        bottom,
    }
}

#[tokio::test]
async fn a_streams_clip_keeps_it_inside_what_the_server_allowed() {
    // Before #543 the clip was logged and discarded, so a stream
    // under an overlapping window painted its whole dest — over
    // the window in front of it.
    let painted = stream_frame_paints(
        Clip::rects(vec![clip_rect(8, 2, 16, 6)]),
        None,
        stream_flags::TOP_DOWN,
        COMPOSE_DEST,
    )
    .await;
    assert_eq!(
        painted_rects(&painted),
        vec![(8, 2, 8, 4)],
        "the frame is painted only where the clip allows"
    );
}

#[tokio::test]
async fn a_streams_clip_of_several_rectangles_paints_each_of_them() {
    let painted = stream_frame_paints(
        Clip::rects(vec![clip_rect(4, 2, 8, 4), clip_rect(12, 6, 20, 10)]),
        None,
        stream_flags::TOP_DOWN,
        COMPOSE_DEST,
    )
    .await;
    assert_eq!(painted_rects(&painted), vec![(4, 2, 4, 2), (12, 6, 8, 4)]);
}

#[tokio::test]
async fn a_clip_that_leaves_nothing_visible_paints_nothing() {
    // Each reason a frame goes unpainted is `visible_area`'s to
    // tell apart and its tests'; this is the channel acting on one.
    let (painted, channel) = stream_frame_paints_declaring(
        (64, 64),
        TEST_FRAME,
        Clip::rects(vec![clip_rect(100, 100, 120, 120)]),
        None,
        stream_flags::TOP_DOWN,
        COMPOSE_DEST,
    )
    .await;
    assert!(
        painted.is_empty(),
        "a clip that misses the dest must paint nothing, not everything"
    );
    let stream = &channel.streams[&7];
    assert_eq!(stream.frames_dropped_empty_dest, 1);
    assert_eq!(stream.warned_unpainted, Unpainted::Hidden.bit());
}

#[tokio::test]
async fn a_dest_larger_than_its_surface_is_painted_only_on_the_surface() {
    // The dest is the server's to choose, and composing all of
    // this one would build 256 MiB per frame out of a 24x16
    // picture. Only the part on the surface is built and painted.
    let painted = stream_frame_paints(
        Clip::none(),
        None,
        stream_flags::TOP_DOWN,
        (0, 0, 16_384, 4_096),
    )
    .await;
    assert_eq!(
        painted_rects(&painted),
        vec![(0, 0, TEST_SURFACE.0, TEST_SURFACE.1)]
    );
}

#[tokio::test]
async fn an_oversized_surface_bounds_its_streams_as_the_mirror_holds_it() {
    // The mirror clamps a surface declared past the cap rather than
    // refusing it, so it has pixels for a stream to paint into.
    use crate::display::MAX_SURFACE_DIMENSION;
    let declared = (MAX_SURFACE_DIMENSION + 1, TEST_FRAME.1);
    let (painted, _) = stream_frame_paints_on(
        Some(declared),
        TEST_FRAME,
        TEST_FRAME,
        Clip::none(),
        None,
        stream_flags::TOP_DOWN,
        (0, 0, declared.0, declared.1),
    )
    .await;
    assert_eq!(
        painted_rects(&painted),
        vec![(0, 0, MAX_SURFACE_DIMENSION, TEST_FRAME.1)]
    );
}

#[tokio::test]
async fn a_stream_on_a_surface_never_created_paints_nothing() {
    // Without a surface there is no extent to bound the work by,
    // and the surface mirror has nowhere to put the pixels.
    let (painted, channel) = stream_frame_paints_on(
        None,
        (64, 64),
        TEST_FRAME,
        Clip::none(),
        None,
        stream_flags::TOP_DOWN,
        COMPOSE_DEST,
    )
    .await;
    assert!(painted.is_empty());
    let stream = &channel.streams[&7];
    assert_eq!(stream.frames_decoded_ok, 0);
    assert_eq!(stream.frames_dropped_empty_dest, 1);
    assert_eq!(stream.warned_unpainted, Unpainted::NoSurface.bit());
}

#[tokio::test]
async fn a_destroyed_surface_stops_its_streams_painting() {
    let (painted, mut channel) = stream_frame_paints_declaring(
        (64, 64),
        TEST_FRAME,
        Clip::none(),
        None,
        stream_flags::TOP_DOWN,
        COMPOSE_DEST,
    )
    .await;
    assert_eq!(painted.len(), 1, "painted while the surface lived");
    channel
        .handle_message(display_server::SURFACE_DESTROY, &0u32.to_le_bytes())
        .await
        .expect("surface_destroy must not error");
    channel
        .handle_message(
            display_server::STREAM_DATA_SIZED,
            &stream_data_sized_payload(7, TEST_FRAME, COMPOSE_DEST),
        )
        .await
        .expect("stream_data_sized must not error");
    let stream = &channel.streams[&7];
    assert_eq!(stream.frames_dropped_empty_dest, 1);
    assert_eq!(stream.warned_unpainted, Unpainted::NoSurface.bit());
}

#[tokio::test]
async fn an_unclipped_stream_paints_its_whole_dest() {
    let painted =
        stream_frame_paints(Clip::none(), None, stream_flags::TOP_DOWN, COMPOSE_DEST).await;
    assert_eq!(painted_rects(&painted), vec![(4, 2, 16, 8)]);
}

#[tokio::test]
async fn stream_clip_replaces_the_clip_the_stream_was_created_with() {
    let painted = stream_frame_paints(
        Clip::rects(vec![clip_rect(4, 2, 8, 4)]),
        Some(Clip::rects(vec![clip_rect(12, 6, 20, 10)])),
        stream_flags::TOP_DOWN,
        COMPOSE_DEST,
    )
    .await;
    assert_eq!(
        painted_rects(&painted),
        vec![(12, 6, 8, 4)],
        "the clip the stream was created with is replaced, not merged"
    );
}

#[tokio::test]
async fn a_stream_clip_for_an_unknown_stream_is_ignored() {
    let (mut channel, _peers) = test_display_channel().await;
    let mut message = Vec::new();
    StreamClip {
        id: 9,
        clip: Clip::rects(Vec::new()),
    }
    .write(&mut message);
    channel
        .handle_message(display_server::STREAM_CLIP, &message)
        .await
        .expect("a clip for a stream nobody created is ignored");
    assert!(channel.streams.is_empty());
}

#[tokio::test]
async fn a_frame_wider_than_the_stream_declared_is_cropped_to_it() {
    // H.264 rounds the coded picture up to whole macroblocks, so
    // the decoder's output can be wider than the stream. That
    // surplus is padding, and the channel has to tell `compose`
    // what the stream declared or the padding is scaled in as if
    // it were picture.
    let (jpeg, frame_w, frame_h) = mjpeg_test_frame();
    let decoded = video::for_stream(SPICE_VIDEO_CODEC_TYPE_MJPEG, best_for_platform())
        .expect("an MJPEG decoder")
        .decode(&jpeg)
        .expect("the test frame decodes")
        .expect("MJPEG yields a frame per packet");
    let declared_w = frame_w - 8;

    let (painted, _) = stream_frame_paints_declaring(
        (declared_w, frame_h),
        (declared_w, frame_h),
        Clip::none(),
        None,
        stream_flags::TOP_DOWN,
        (0, 0, declared_w, frame_h),
    )
    .await;
    let (_, _, width, _, pixels) = painted.first().expect("the frame is painted");
    assert_eq!(*width, declared_w);
    let row = (declared_w as usize) * 4;
    assert_eq!(
        &pixels[..row],
        &decoded.rgba[..row],
        "the first row is the picture's own first row at 1:1, not a \
         row scaled from one that included the padding"
    );
}

#[tokio::test]
async fn a_sized_frame_is_cropped_to_its_own_size_not_the_streams() {
    // STREAM_DATA_SIZED exists for a stream whose picture changed
    // size after STREAM_CREATE, so its own width and height are
    // the picture's. Cropping to the create-time size instead
    // threw away real picture as if it were padding.
    let (jpeg, frame_w, frame_h) = mjpeg_test_frame();
    let decoded = video::for_stream(SPICE_VIDEO_CODEC_TYPE_MJPEG, best_for_platform())
        .expect("an MJPEG decoder")
        .decode(&jpeg)
        .expect("the test frame decodes")
        .expect("MJPEG yields a frame per packet");

    let (painted, _) = stream_frame_paints_declaring(
        (8, 8),
        TEST_FRAME,
        Clip::none(),
        None,
        stream_flags::TOP_DOWN,
        (0, 0, frame_w, frame_h),
    )
    .await;
    let (_, _, width, height, pixels) = painted.first().expect("the frame is painted");
    assert_eq!((*width, *height), TEST_FRAME);
    assert_eq!(
        pixels, &decoded.rgba,
        "the whole picture is painted at 1:1, none of it cropped away"
    );
}

#[tokio::test]
async fn a_bottom_up_stream_is_painted_the_right_way_up() {
    // Nothing in this ecosystem sends a bottom-up stream, so this
    // is the only thing that exercises the flip: the first server
    // that does should not have to be debugged through an
    // upside-down desktop. The dest is the frame's own size, so
    // the flip is the only thing happening to the pixels.
    let (jpeg, frame_w, frame_h) = mjpeg_test_frame();
    let decoded = video::for_stream(SPICE_VIDEO_CODEC_TYPE_MJPEG, best_for_platform())
        .expect("an MJPEG decoder")
        .decode(&jpeg)
        .expect("the test frame decodes")
        .expect("MJPEG yields a frame per packet");

    let painted = stream_frame_paints(Clip::none(), None, 0, (0, 0, frame_w, frame_h)).await;
    let (_, _, _, _, pixels) = painted.first().expect("the frame is painted");
    let row = (frame_w as usize) * 4;
    assert_eq!(
        &pixels[..row],
        &decoded.rgba[decoded.rgba.len() - row..],
        "the picture's top row is the stream's last row"
    );
}

// A frame whose size is not its dest's is scaled into it, which
// is what the server expects of a client (#543): it scales a
// region down to save bandwidth and leaves the client to scale it
// back. Painting the frame at its own size filled the dest's
// top-left corner and left the rest of the region stale.
//
// This drives a real frame through the channel and the surface
// mirror every mode paints with. The expected pixels come from
// `compose` itself, so what is tested here is the wiring — the
// channel composing with the stream's declared size, the frame's
// own dest, the stream's clip and its flag, and painting every
// tile it gets back. That the pixels are the right pixels is
// `stream_compose`'s own business, and its tests'.
#[tokio::test]
async fn stream_frame_larger_than_its_dest_is_scaled_into_it() {
    use crate::surface_mirror::SurfaceMirror;
    use image::codecs::jpeg::JpegEncoder;

    const SURFACE: u32 = 32;
    const FRAME_W: u32 = 24;
    const FRAME_H: u32 = 16;
    let (left, top, dest_w, dest_h) = (4u32, 2u32, 16u32, 8u32);

    // Each pixel differs from its neighbours, so a row read from
    // the wrong offset shows.
    let rgb: Vec<u8> = (0..FRAME_H)
        .flat_map(|y| (0..FRAME_W).flat_map(move |x| [(x * 10) as u8, (y * 15) as u8, 128]))
        .collect();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode(&rgb, FRAME_W, FRAME_H, image::ExtendedColorType::Rgb8)
        .expect("encode the test frame");

    let (mut channel, mut peers) = test_display_channel().await;
    create_surface(&mut channel, 0, (SURFACE, SURFACE)).await;
    // JPEG is lossy, so the expected pixels are a separate decode.
    let decoded = video::for_stream(SPICE_VIDEO_CODEC_TYPE_MJPEG, channel.jpeg_decoder.clone())
        .expect("an MJPEG decoder")
        .decode(&jpeg)
        .expect("the test frame decodes")
        .expect("MJPEG yields a frame per packet");
    assert_eq!((decoded.width, decoded.height), (FRAME_W, FRAME_H));

    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(7, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("stream_create must not error");
    let mut frame = Vec::new();
    StreamDataSized {
        base: StreamDataHeader {
            id: 7,
            multi_media_time: 0,
        },
        width: FRAME_W,
        height: FRAME_H,
        dest: Rect {
            top: top as i32,
            left: left as i32,
            bottom: (top + dest_h) as i32,
            right: (left + dest_w) as i32,
        },
        data: jpeg,
    }
    .write(&mut frame);
    channel
        .handle_message(display_server::STREAM_DATA_SIZED, &frame)
        .await
        .expect("stream_data_sized must not error");

    let mut mirror = SurfaceMirror::new();
    mirror.apply_event(&ChannelEvent::SurfaceCreated {
        display_channel_id: 0,
        surface_id: 0,
        width: SURFACE,
        height: SURFACE,
    });
    let mut painted = 0;
    while let Ok(event) = peers.events.try_recv() {
        if matches!(event, ChannelEvent::ImageReady { .. }) {
            mirror.apply_event(&event);
            painted += 1;
        }
    }
    assert_eq!(painted, 1, "the frame is painted once");

    // What the channel should have painted: the decoded frame
    // composed into the frame's own dest, unclipped and top-down.
    let mut want = compose(
        decoded,
        (FRAME_W, FRAME_H),
        (left, top, left + dest_w, top + dest_h),
        Some(&[(left, top, left + dest_w, top + dest_h)]),
        true,
    )
    .expect("the frame composes");
    assert_eq!(want.len(), 1);
    let want = want.pop().expect("one tile");
    assert_eq!(
        (want.width, want.height),
        (dest_w, dest_h),
        "the tile fills the dest, rather than the frame's own size"
    );

    let surface = mirror.primary_surface().expect("the surface exists");
    let pixel = |pixels: &[u8], stride: u32, x: u32, y: u32| {
        let i = ((y * stride + x) * 4) as usize;
        pixels[i..i + 4].to_vec()
    };
    for y in 0..SURFACE {
        for x in 0..SURFACE {
            let in_dest = (left..left + dest_w).contains(&x) && (top..top + dest_h).contains(&y);
            let expected = if in_dest {
                pixel(&want.rgba, dest_w, x - left, y - top)
            } else {
                vec![0, 0, 0, 255]
            };
            assert_eq!(
                pixel(surface.pixels(), SURFACE, x, y),
                expected,
                "surface pixel ({x}, {y})"
            );
        }
    }
}
