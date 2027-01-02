//! Tests of DRAW_COPY image decode and placement.

use super::*;

// -------------------------------------------------------------------------
// DRAW_COPY image decode and placement
//
// These drive `handle_message` with DRAW_COPY payloads from the
// protocol crate's builder, so the whole of `decode_image_and_emit`
// runs: the decode arm, the cache, the source-rect crop and the
// clip-rect split.
// -------------------------------------------------------------------------

/// A draw of all of `image` at the top left of a surface: its base,
/// the image's pointer, its source rect and `after`, then the image
/// itself.
fn draw_payload(surface_id: u32, after: &[u8], image: &SpiceImage) -> Vec<u8> {
    let (width, height) = (image.descriptor.width, image.descriptor.height);
    let mut payload = Vec::new();
    DrawBase {
        surface_id,
        bbox: rect((0, 0, height, width)),
        clip: Clip::none(),
    }
    .write(&mut payload);
    let image_at = payload.len() + 4 + Rect::SIZE + after.len();
    payload.extend_from_slice(&(image_at as u32).to_le_bytes());
    rect((0, 0, height, width)).write(&mut payload);
    payload.extend_from_slice(after);
    image.write(&mut payload);
    payload
}

/// A DRAW_COPY to any surface: OP_PUT, no scaling and no mask.
fn draw_copy_to(surface_id: u32, image: &SpiceImage) -> Vec<u8> {
    let mut after = ropd::OP_PUT.to_le_bytes().to_vec();
    after.extend_from_slice(&[0; 14]);
    draw_payload(surface_id, &after, image)
}

/// A 2x1 RGBA pixmap of a red and a green pixel with these alphas.
fn rgba_pixmap(id: u64, alphas: [u8; 2]) -> SpiceImage {
    let pixels = [0, 0, 200, alphas[0], 0, 200, 0, alphas[1]];
    let mut image = pixmap_image(id, IMAGE_FLAGS_CACHE_ME, 2, 1, 8, &pixels);
    let ImagePayload::Bitmap(bitmap) = &mut image.payload else {
        unreachable!()
    };
    bitmap.header.format = bitmap_fmt::RGBA;
    image
}

#[tokio::test]
async fn images_are_opaque_on_the_primary_surface_alone() {
    let (mut channel, mut peers) = test_display_channel().await;
    let image = rgba_pixmap(7, [0, 128]);
    let cached = from_cache_image(ImageType::FromCache, 7, 2, 1);
    for (surface_id, image, alphas) in [
        (0, &image, [255, 255]),
        (0, &cached, [255, 255]),
        (3, &cached, [0, 128]),
    ] {
        channel
            .handle_message(display_server::DRAW_COPY, &draw_copy_to(surface_id, image))
            .await
            .expect("draw_copy must not error");
        let events = drain_image_events(&mut peers);
        assert_eq!(events.len(), 1);
        let expected = vec![200, 0, 0, alphas[0], 0, 200, 0, alphas[1]];
        assert_eq!(events[0].4, expected, "surface {surface_id}");
    }
}

#[tokio::test]
async fn a_blend_from_the_cache_has_the_alpha_an_opaque_copy_hid() {
    let (mut channel, mut peers) = test_display_channel().await;
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_to(0, &rgba_pixmap(7, [0, 128])),
        )
        .await
        .expect("draw_copy must not error");
    assert_eq!(drain_image_events(&mut peers).len(), 1);

    let cached = from_cache_image(ImageType::FromCache, 7, 2, 1);
    channel
        .handle_message(
            display_server::DRAW_ALPHA_BLEND,
            &alpha_blend((0, 0), 255, &cached),
        )
        .await
        .expect("draw_alpha_blend must not error");

    // Over a black surface, only the half-transparent pixel shows.
    let mut surface = crate::DisplaySurface::new(0, 2, 1);
    while let Ok(event) = peers.events.try_recv() {
        if let ChannelEvent::ImageReadyAlpha { pixels, alpha, .. } = event {
            surface.blit_alpha(0, 0, 2, 1, &pixels, alpha);
        }
    }
    assert_eq!(surface.pixels(), [0, 0, 0, 255, 0, 100, 0, 255]);
}

#[tokio::test]
async fn a_chroma_keyed_image_is_opaque_on_the_primary_surface() {
    let (mut channel, mut peers) = test_display_channel().await;
    // src_color is the red pixel's 0x00RRGGBB; true_color is ignored.
    let mut colours = 0x00C8_0000u32.to_le_bytes().to_vec();
    colours.extend_from_slice(&[0; 4]);
    let payload = draw_payload(0, &colours, &rgba_pixmap(7, [0, 128]));
    channel
        .handle_message(display_server::DRAW_TRANSPARENT, &payload)
        .await
        .expect("draw_transparent must not error");

    let mut surface = crate::DisplaySurface::new(0, 2, 1);
    while let Ok(event) = peers.events.try_recv() {
        if let ChannelEvent::ImageReadyChroma {
            pixels,
            chroma_rgba,
            ..
        } = event
        {
            surface.blit_chroma(0, 0, 2, 1, &pixels, chroma_rgba);
        }
    }
    assert_eq!(surface.pixels(), [0, 0, 0, 255, 0, 200, 0, 255]);
}

#[tokio::test]
async fn pixmap_with_padded_stride_skips_the_padding() {
    // 2x2, stride 12: each row is 8 bytes of BGRX then 4 of padding.
    let (mut channel, mut peers) = test_display_channel().await;
    let pixels = [
        1, 2, 3, 0, 4, 5, 6, 0, 0xEE, 0xEE, 0xEE, 0xEE, //
        7, 8, 9, 0, 10, 11, 12, 0, 0xEE, 0xEE, 0xEE, 0xEE,
    ];
    let image = pixmap_image(1, 0, 2, 2, 12, &pixels);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    let (_, _, width, height, rgba) = &events[0];
    assert_eq!((*width, *height), (2, 2));
    assert_eq!(
        rgba,
        &vec![3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 12, 11, 10, 255]
    );
}

#[tokio::test]
async fn pixmap_with_stride_narrower_than_a_row_is_refused() {
    // #173: 16384 is the per-side cap, so this passes `rgba_len`.
    // With stride 4 and four bytes of data it also passes the
    // stride * height check, and the row copy then sliced 65536
    // bytes out of four and panicked.
    let (mut channel, mut peers) = test_display_channel().await;
    let image = pixmap_image(1, 0, 16384, 1, 4, &[1, 2, 3, 4]);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 1, 16384), &[], &image),
        )
        .await
        .expect("a refused pixmap is not an error");

    assert!(drain_image_events(&mut peers).is_empty());
}

/// A top-down 32-bit LZ4 image of `pixels` (B,G,R,X), as one block.
fn lz4_image(id: u64, flags: u8, width: u32, height: u32, pixels: &[u8]) -> SpiceImage {
    let block = lz4_flex::block::compress(pixels);
    let mut body = vec![1, bitmap_fmt::BIT32];
    body.extend_from_slice(&(block.len() as u32).to_be_bytes());
    body.extend_from_slice(&block);
    SpiceImage {
        descriptor: image_descriptor(id, ImageType::Lz4, flags, width, height),
        payload: ImagePayload::Lz4(BinaryData { data: body }),
    }
}

#[tokio::test]
async fn lz4_image_is_drawn_and_cached_under_its_descriptor_id() {
    // The LZ4 decoder does not know the image's id, so the cache
    // must key it by the descriptor's, which is what a later
    // FromCache names.
    let (mut channel, mut peers) = test_display_channel().await;
    let pixels: Vec<u8> = (1..=16).collect();
    let expected = vec![3, 2, 1, 255, 7, 6, 5, 255, 11, 10, 9, 255, 15, 14, 13, 255];
    let image = lz4_image(0x1234, IMAGE_FLAGS_CACHE_ME, 2, 2, &pixels);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    let (_, _, width, height, rgba) = &events[0];
    assert_eq!((*width, *height), (2, 2));
    assert_eq!(rgba, &expected);

    let image = from_cache_image(ImageType::FromCache, 0x1234, 2, 2);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1, "the cache hit is drawn");
    assert_eq!(events[0].4, expected);
}

#[tokio::test]
async fn pixmap_image_is_drawn_and_cached_under_its_descriptor_id() {
    // Non-GLZ images are cached under the id in their descriptor,
    // which is what a later FromCache names.
    let (mut channel, mut peers) = test_display_channel().await;
    let pixels: Vec<u8> = (1..=16).collect();
    let expected = vec![3, 2, 1, 255, 7, 6, 5, 255, 11, 10, 9, 255, 15, 14, 13, 255];
    let image = pixmap_image(0x1234, IMAGE_FLAGS_CACHE_ME, 2, 2, 8, &pixels);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].4, expected);

    let image = from_cache_image(ImageType::FromCache, 0x1234, 2, 2);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1, "the cache hit is drawn");
    assert_eq!(events[0].4, expected);
}

/// A top-down 2x2 LZ_RGB32 image of four literal BGR pixels: a
/// little-endian data_size, the 28-byte big-endian LZ header, one
/// control byte (four literals follow), then the pixels.
fn lz_rgb_image(id: u64, flags: u8, bgr: &[u8; 12]) -> SpiceImage {
    let mut lz = Vec::new();
    lz.extend_from_slice(b"  ZL");
    lz.extend_from_slice(&1u16.to_be_bytes());
    lz.extend_from_slice(&0u16.to_be_bytes());
    lz.extend_from_slice(&[0, 0, 0]);
    lz.push(8); // LZ_IMAGE_TYPE_RGB32
    for value in [2u32, 2, 8, 1] {
        // width, height, stride, top_down
        lz.extend_from_slice(&value.to_be_bytes());
    }
    lz.push(3);
    lz.extend_from_slice(bgr);
    let mut data = (lz.len() as u32).to_le_bytes().to_vec();
    data.extend_from_slice(&lz);
    SpiceImage {
        descriptor: image_descriptor(id, ImageType::LzRgb, flags, 2, 2),
        payload: ImagePayload::Other(data),
    }
}

#[tokio::test]
async fn lz_image_is_drawn_and_cached_under_its_descriptor_id() {
    // Like LZ4, the LZ decoder does not know the image's id.
    let (mut channel, mut peers) = test_display_channel().await;
    let bgr: [u8; 12] = std::array::from_fn(|i| i as u8 + 1);
    let expected = vec![3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 12, 11, 10, 255];
    let image = lz_rgb_image(0x1234, IMAGE_FLAGS_CACHE_ME, &bgr);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].4, expected);

    let image = from_cache_image(ImageType::FromCache, 0x1234, 2, 2);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1, "the cache hit is drawn");
    assert_eq!(events[0].4, expected);
}

/// An 8x32 JPEG_ALPHA image, red over blue, whose alpha is 40 over the
/// red and 200 over the blue. It is not square, so that its width and
/// height cannot be taken for each other. `jpeg_width` is 8 but for a
/// JPEG that does not fit.
fn jpeg_alpha_image(id: u64, top_down: bool, jpeg_width: u32) -> SpiceImage {
    let rgb = image::RgbImage::from_fn(jpeg_width, 32, |_, y| {
        image::Rgb(if y < 16 { [255, 0, 0] } else { [0, 0, 255] })
    });
    let mut jpeg = Vec::new();
    rgb.write_to(
        &mut std::io::Cursor::new(&mut jpeg),
        image::ImageFormat::Jpeg,
    )
    .expect("failed to encode test JPEG");

    let mut lz = b"  ZL".to_vec();
    // Version, type XXXA, width, height, stride, top_down.
    for value in [0x0001_0001, 10, 8, 32, 32, u32::from(top_down)] {
        lz.extend_from_slice(&value.to_be_bytes());
    }
    let halves = if top_down { [40, 200] } else { [200, 40] };
    for alpha in halves {
        // One literal, then a run of 127 = 7 + 118 + 2.
        lz.extend_from_slice(&[0, alpha, 0xE0, 118, 0]);
    }

    let mut data = Vec::new();
    JpegAlphaHeader {
        flags: u8::from(top_down),
        jpeg_size: jpeg.len() as u32,
        data_size: (jpeg.len() + lz.len()) as u32,
    }
    .write(&mut data);
    data.extend_from_slice(&jpeg);
    data.extend_from_slice(&lz);
    SpiceImage {
        descriptor: image_descriptor(id, ImageType::JpegAlpha, IMAGE_FLAGS_CACHE_ME, 8, 32),
        payload: ImagePayload::Other(data),
    }
}

/// Check that `rgba` is [`jpeg_alpha_image`]'s with these alphas. Its
/// colours have been through a JPEG, so they are only near.
fn assert_red_over_blue(rgba: &[u8], alphas: [u8; 2]) {
    assert_eq!(rgba.len(), 8 * 32 * 4);
    for (i, px) in rgba.as_chunks::<4>().0.iter().enumerate() {
        let below = i / (8 * 16);
        let (strong, weak) = if below == 0 { (0, 2) } else { (2, 0) };
        assert!(px[strong] > 200 && px[weak] < 60, "pixel {i}: {px:?}");
        assert_eq!(px[3], alphas[below], "pixel {i}");
    }
}

#[tokio::test]
async fn jpeg_alpha_image_is_drawn_the_right_way_up_with_its_alpha() {
    for top_down in [true, false] {
        let (mut channel, mut peers) = test_display_channel().await;
        let image = jpeg_alpha_image(0x1234, top_down, 8);
        let cached = from_cache_image(ImageType::FromCache, 0x1234, 8, 32);
        // A blend that cannot be seen still puts it in the cache.
        channel
            .handle_message(
                display_server::DRAW_ALPHA_BLEND,
                &alpha_blend((0, 0), 0, &image),
            )
            .await
            .expect("draw_alpha_blend must not error");
        assert!(peers.events.try_recv().is_err(), "nothing is drawn");

        // The screen has no alpha; another surface keeps it, as does
        // the cache.
        for (surface_id, image, alphas) in [
            (3, &cached, [40, 200]),
            (0, &image, [255, 255]),
            (3, &image, [40, 200]),
        ] {
            channel
                .handle_message(display_server::DRAW_COPY, &draw_copy_to(surface_id, image))
                .await
                .expect("draw_copy must not error");
            let events = drain_image_events(&mut peers);
            assert_eq!(events.len(), 1);
            assert_eq!((events[0].2, events[0].3), (8, 32));
            assert_red_over_blue(&events[0].4, alphas);
        }

        channel
            .handle_message(
                display_server::DRAW_ALPHA_BLEND,
                &alpha_blend((0, 0), 255, &image),
            )
            .await
            .expect("draw_alpha_blend must not error");
        let Ok(ChannelEvent::ImageReadyAlpha { pixels, .. }) = peers.events.try_recv() else {
            panic!("the blend is drawn");
        };
        assert_red_over_blue(&pixels, [40, 200]);
    }
}

#[tokio::test]
async fn jpeg_alpha_image_that_does_not_decode_warns_and_is_skipped() {
    let (mut channel, mut peers) = test_display_channel().await;
    let spoilt = |spoil: fn(&mut Vec<u8>)| {
        let mut image = jpeg_alpha_image(1, true, 8);
        let ImagePayload::Other(data) = &mut image.payload else {
            unreachable!()
        };
        spoil(data);
        image
    };
    let cases = [
        // Bytes 1 to 4 are jpeg_size, and the JPEG starts at byte 9.
        ("bad_sizes", spoilt(|data| data[4] = 0xFF)),
        ("alpha_failed", spoilt(|data| data[0] = 0)),
        ("jpeg_failed", spoilt(|data| data[9] = 0)),
        ("size_mismatch", jpeg_alpha_image(1, true, 24)),
    ];
    for (n, (failure, image)) in cases.iter().enumerate() {
        channel
            .handle_message(display_server::DRAW_COPY, &draw_copy_to(0, image))
            .await
            .expect("an undecodable image is not an error");
        assert!(drain_image_events(&mut peers).is_empty(), "{failure}");
        assert_eq!(channel.decode_failed_count, n as u64 + 1, "{failure}");
        let key = format!("display:decode_failure:jpeg_alpha:{failure}");
        assert!(logging::warn_once_keys().contains(&key.as_str()), "{key}");
    }
}

#[tokio::test]
async fn lz4_data_size_past_the_payload_warns_and_is_skipped() {
    let (mut channel, mut peers) = test_display_channel().await;
    let pixels: Vec<u8> = (1..=16).collect();
    let image = lz4_image(1, 0, 2, 2, &pixels);
    let ImagePayload::Lz4(lz4) = &image.payload else {
        unreachable!()
    };
    // The image ends the payload, so its data_size is just before
    // its body; claim one byte more than there is.
    let mut payload = draw_copy_payload((0, 0, 2, 2), &[], &image);
    let size_at = payload.len() - lz4.data.len() - 4;
    payload[size_at..size_at + 4].copy_from_slice(&(lz4.data.len() as u32 + 1).to_le_bytes());
    channel
        .handle_message(display_server::DRAW_COPY, &payload)
        .await
        .expect("a short LZ4 image is not an error");

    assert!(drain_image_events(&mut peers).is_empty());
    assert!(logging::warn_once_keys().contains(&"display:decode_failure:lz4:short_data"));
}

#[tokio::test]
async fn lz4_image_that_does_not_decode_warns_and_is_skipped() {
    // Three pixels' worth of data for a 2x2 image.
    let (mut channel, mut peers) = test_display_channel().await;
    let image = lz4_image(1, 0, 2, 2, &[0; 12]);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("an undecodable LZ4 image is not an error");

    assert!(drain_image_events(&mut peers).is_empty());
    assert!(logging::warn_once_keys().contains(&"display:decode_failure:lz4:decode_failed"));
}

#[tokio::test]
async fn pixmap_with_a_cached_palette_reads_rows_after_the_palette_id() {
    // PAL_FROM_CACHE makes BitmapData's palette field a u64 cache id,
    // so the rows start 22 bytes in, not 18.
    let (mut channel, mut peers) = test_display_channel().await;
    let pixels: Vec<u8> = (1..=16).collect();
    let mut image = pixmap_image(1, 0, 2, 2, 8, &pixels);
    if let ImagePayload::Bitmap(bitmap) = &mut image.payload {
        bitmap.header.flags |= bitmap_flags::PAL_FROM_CACHE;
        bitmap.header.palette = BitmapPalette::FromCache(5);
    }
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].4,
        vec![3, 2, 1, 255, 7, 6, 5, 255, 11, 10, 9, 255, 15, 14, 13, 255]
    );
}
