//! Tests of the image cache and of alpha blends.

use super::*;

#[tokio::test]
async fn from_cache_larger_than_the_cached_image_is_refused() {
    // #174: cache a 2x2 pixmap as id 42 (16 bytes), then draw it
    // from the cache claiming a larger size. Before the fix the
    // crop sliced out of the 16 bytes and panicked, and the clip
    // path indexed the same way, so each size is also tried with a
    // full-image source rect, which skips the crop, clipped to a
    // strip. 3x3 is inside the pixel cap, so only the cache-size
    // check refuses it; 10000x10000 is over the cap and is
    // refused earlier.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    for size in [3u32, 10000] {
        let image = from_cache_image(ImageType::FromCache, 42, size, size);
        let strip: WireRect = (0, 0, 1, size);
        let whole: WireRect = (0, 0, size, size);
        for (src_rect, clip_rects) in [(strip, &[][..]), (whole, &[strip][..])] {
            channel
                .handle_message(
                    display_server::DRAW_COPY,
                    &draw_copy_payload(src_rect, clip_rects, &image),
                )
                .await
                .expect("a refused cache hit is not an error");
            assert!(
                drain_image_events(&mut peers).is_empty(),
                "{size}x{size} over a cached 2x2 must be refused"
            );
        }
    }
}

#[tokio::test]
async fn from_cache_crops_a_source_rect_past_the_image_to_the_image() {
    // The crop clamps the source rect to the image, so a rect
    // running off the right and bottom yields the part that
    // exists rather than reading past the cached pixels.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let image = from_cache_image(ImageType::FromCache, 42, 2, 2);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((1, 1, 100, 100), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    let (_, _, width, height, rgba) = &events[0];
    assert_eq!((*width, *height), (1, 1));
    // Bottom-right source pixel: BGRX (13, 14, 15, 16) -> RGBA.
    assert_eq!(rgba, &vec![15, 14, 13, 255]);
}

#[tokio::test]
async fn from_cache_ending_the_payload_is_drawn() {
    // #442: spice-server marshals a cache hit as the bare
    // descriptor, after the draw's fixed fields and before the
    // (here absent) mask, so it ends the payload. A guard that
    // wanted data after the descriptor dropped every such draw.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let image = from_cache_image(ImageType::FromCache, 42, 2, 2);
    let payload = draw_copy_payload((0, 0, 2, 2), &[], &image);
    let mut image_bytes = Vec::new();
    image.write(&mut image_bytes);
    assert!(payload.ends_with(&image_bytes));
    channel
        .handle_message(display_server::DRAW_COPY, &payload)
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    let (_, _, width, height, rgba) = &events[0];
    assert_eq!((*width, *height), (2, 2));
    assert_eq!(
        rgba,
        &vec![3, 2, 1, 255, 7, 6, 5, 255, 11, 10, 9, 255, 15, 14, 13, 255]
    );
}

#[tokio::test]
async fn from_cache_ending_a_draw_transparent_payload_is_drawn() {
    // DRAW_TRANSPARENT has no mask, so its source image always ends
    // the payload and every cache hit on it hit the #442 guard.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_le_bytes()); // surface_id
    for edge in [0u32, 0, 2, 2] {
        payload.extend_from_slice(&edge.to_le_bytes()); // dest box
    }
    payload.push(0); // clip_type NONE

    // SpiceTransparent: src_bitmap, src_area, src_color, true_color
    // = 28 bytes, then the image.
    let src_bitmap = (payload.len() + 28) as u32;
    payload.extend_from_slice(&src_bitmap.to_le_bytes());
    for edge in [0u32, 0, 2, 2] {
        payload.extend_from_slice(&edge.to_le_bytes()); // src_area
    }
    payload.extend_from_slice(&[0u8; 8]);
    from_cache_image(ImageType::FromCache, 42, 2, 2).write(&mut payload);
    channel
        .handle_message(display_server::DRAW_TRANSPARENT, &payload)
        .await
        .expect("draw_transparent must not error");

    let mut chroma_draws = 0;
    while let Ok(event) = peers.events.try_recv() {
        if matches!(event, ChannelEvent::ImageReadyChroma { .. }) {
            chroma_draws += 1;
        }
    }
    assert_eq!(chroma_draws, 1);
}

#[tokio::test]
async fn from_cache_lossless_reads_the_image_cache() {
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let image = from_cache_image(ImageType::FromCacheLossless, 42, 2, 2);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((1, 1, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    let (_, _, _, _, rgba) = &events[0];
    // Bottom-right source pixel: BGRX (13, 14, 15, 16) -> RGBA.
    assert_eq!(rgba, &vec![15, 14, 13, 255]);
}

#[tokio::test]
async fn cache_replace_me_replaces_the_cached_image() {
    // spice-server resends a lossy cached image losslessly with
    // CACHE_REPLACE_ME (not CACHE_ME) before it names it with
    // FromCacheLossless, so the resend must overwrite the entry.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let replacement: Vec<u8> = (101..=116).collect();
    let image = pixmap_image(42, IMAGE_FLAGS_CACHE_REPLACE_ME, 2, 2, 8, &replacement);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");
    assert_eq!(drain_image_events(&mut peers).len(), 1);

    let image = from_cache_image(ImageType::FromCacheLossless, 42, 2, 2);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((1, 1, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    let (_, _, _, _, rgba) = &events[0];
    assert_eq!(rgba, &vec![115, 114, 113, 255]);
}

#[tokio::test]
async fn a_visible_blend_is_drawn_with_its_alpha() {
    let (mut channel, mut peers) = test_display_channel().await;
    let image = pixmap_image(0x1234, 0, 2, 1, 8, &[10, 20, 30, 0, 40, 50, 60, 0]);
    channel
        .handle_message(
            display_server::DRAW_ALPHA_BLEND,
            &alpha_blend((5, 7), 128, &image),
        )
        .await
        .expect("draw_alpha_blend must not error");

    let mut drawn = Vec::new();
    while let Ok(event) = peers.events.try_recv() {
        match event {
            ChannelEvent::ImageReadyAlpha {
                surface_id,
                left,
                top,
                width,
                height,
                pixels,
                alpha,
                ..
            } => drawn.push((surface_id, (left, top, width, height), alpha, pixels)),
            ChannelEvent::ImageReady { .. } => panic!("drawn without blending"),
            _ => {}
        }
    }
    let pixels = vec![30, 20, 10, 255, 60, 50, 40, 255];
    assert_eq!(drawn, [(0, (5, 7, 2, 1), 128, pixels)]);
}

/// Whether anything was sent to be drawn, blended or not.
fn anything_drawn(peers: &mut TestChannelPeers) -> bool {
    let mut drawn = false;
    while let Ok(event) = peers.events.try_recv() {
        drawn |= matches!(
            event,
            ChannelEvent::ImageReady { .. } | ChannelEvent::ImageReadyAlpha { .. }
        );
    }
    drawn
}

/// Blend `first` with an alpha of 0, which must draw nothing, then
/// draw `second` and return its pixels.
async fn draw_after_invisible_blend(first: &SpiceImage, second: &SpiceImage) -> Vec<u8> {
    let (mut channel, mut peers) = test_display_channel().await;
    channel
        .handle_message(
            display_server::DRAW_ALPHA_BLEND,
            &alpha_blend((0, 0), 0, first),
        )
        .await
        .expect("draw_alpha_blend must not error");
    assert!(!anything_drawn(&mut peers));

    let (width, height) = (second.descriptor.width, second.descriptor.height);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, height, width), &[], second),
        )
        .await
        .expect("draw_copy must not error");
    let mut events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    events.remove(0).4
}

#[tokio::test]
async fn an_invisible_blend_still_caches_its_image() {
    let image = pixmap_image(0x1234, IMAGE_FLAGS_CACHE_ME, 1, 1, 4, &[10, 20, 30, 0]);
    let cached = from_cache_image(ImageType::FromCache, 0x1234, 1, 1);
    let drawn = draw_after_invisible_blend(&image, &cached).await;
    assert_eq!(drawn, [30, 20, 10, 255]);
}

#[tokio::test]
async fn an_invisible_blend_still_feeds_the_glz_dictionary() {
    let glz_image = |header_id: u64, body: &[u8]| {
        let mut stream = b"  ZL".to_vec();
        stream.extend_from_slice(&[0, 1, 0, 1, 0x18]); // GLZ 1.1, top-down RGB32
        for value in [2u32, 1, 8] {
            stream.extend_from_slice(&value.to_be_bytes());
        }
        stream.extend_from_slice(&header_id.to_be_bytes());
        stream.extend_from_slice(&1u32.to_be_bytes()); // window head dist
        stream.extend_from_slice(body);
        let mut data = (stream.len() as u32).to_le_bytes().to_vec();
        data.extend_from_slice(&stream);
        SpiceImage {
            descriptor: image_descriptor(100 + header_id, ImageType::GlzRgb, 0, 2, 1),
            payload: ImagePayload::Other(data),
        }
    };
    // Two literal pixels, then two pixels from the image before.
    let first = glz_image(1, &[1, 10, 20, 30, 40, 50, 60]);
    let second = glz_image(2, &[0x40, 0, 1]);
    let drawn = draw_after_invisible_blend(&first, &second).await;
    assert_eq!(drawn, [30, 20, 10, 255, 60, 50, 40, 255]);
}

#[tokio::test]
async fn an_invisible_blend_of_an_image_not_kept_is_not_decoded() {
    let (mut channel, mut peers) = test_display_channel().await;
    let image = pixmap_image(0x1234, 0, 1, 1, 4, &[10, 20, 30, 0]);
    channel
        .handle_message(
            display_server::DRAW_ALPHA_BLEND,
            &alpha_blend((0, 0), 0, &image),
        )
        .await
        .expect("draw_alpha_blend must not error");
    assert!(!anything_drawn(&mut peers));
    assert_eq!(channel.decode_total_count, 0);
}
