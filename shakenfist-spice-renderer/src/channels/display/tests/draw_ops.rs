//! Tests of the draw operations, driven through `handle_message`.

use super::*;

#[tokio::test]
async fn draw_copy_shorter_than_its_base_warns_and_is_skipped() {
    let (mut channel, _peer) = test_display_channel().await;
    channel
        .handle_message(display_server::DRAW_COPY, &[0; DrawBase::MIN_SIZE - 1])
        .await
        .expect("a DRAW_COPY shorter than its DrawBase is skipped");
    assert!(logging::warn_once_keys().contains(&"display:decode_failure:draw_copy:short_payload"));
}

#[tokio::test]
async fn draw_copy_with_its_clip_rects_cut_short_ends_the_channel() {
    let (mut channel, _peer) = test_display_channel().await;
    // surface_id, bbox, a RECTS clip claiming one rectangle, and no
    // rectangle: long enough for DrawBase::MIN_SIZE, short of the clip.
    let mut payload = vec![0; 4 + Rect::SIZE];
    payload.push(clip_type::RECTS);
    payload.extend_from_slice(&1u32.to_le_bytes());
    assert!(payload.len() >= DrawBase::MIN_SIZE);
    assert!(channel
        .handle_message(display_server::DRAW_COPY, &payload)
        .await
        .is_err());
}

#[tokio::test]
async fn draw_copy_with_a_million_duplicate_clip_rects_copies_once() {
    // #476: one DRAW_COPY of a cache hit with a million copies of a
    // full-size clip rectangle. Applied per listed rectangle that
    // copied the image a million times; merged, it is one copy.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let image = from_cache_image(ImageType::FromCache, 42, 2, 2);
    let full: WireRect = (0, 0, 2, 2);
    let clip_rects = vec![full; 1_000_000];
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload(full, &clip_rects, &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    let (left, top, width, height, _) = &events[0];
    assert_eq!((*left, *top, *width, *height), (0, 0, 2, 2));
}

#[tokio::test]
async fn draw_copy_with_overlapping_clip_rects_copies_each_pixel_once() {
    // An L of two overlapping rectangles: the top row and the left
    // column of a 2x2 image. Three pixels, each copied once.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let image = from_cache_image(ImageType::FromCache, 42, 2, 2);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[(0, 0, 1, 2), (0, 0, 2, 1)], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    let rects: Vec<_> = events
        .iter()
        .map(|(l, t, w, h, _)| (*l, *t, *w, *h))
        .collect();
    assert_eq!(rects, vec![(0, 0, 2, 1), (0, 1, 1, 1)]);
}

#[tokio::test]
async fn draw_copy_with_clip_rects_missing_the_destination_draws_nothing() {
    // A RECTS clip with no rectangle over the destination, and one
    // with no rectangles at all, both clip away the whole draw, as
    // spice-common's region intersection does.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let image = from_cache_image(ImageType::FromCache, 42, 2, 2);
    let mut empty_rects = draw_copy_payload((0, 0, 2, 2), &[(0, 0, 1, 1)], &image);
    // Rewrite the one-rectangle clip as a RECTS clip of none: drop
    // the rectangle and zero the count. The clip starts after the
    // surface id and the box.
    let clip_at = 4 + Rect::SIZE;
    assert_eq!(empty_rects[clip_at], clip_type::RECTS);
    empty_rects.drain(clip_at + 5..clip_at + 5 + Rect::SIZE);
    empty_rects[clip_at + 1..clip_at + 5].copy_from_slice(&0u32.to_le_bytes());

    for payload in [
        draw_copy_payload((0, 0, 2, 2), &[(10, 10, 20, 20)], &image),
        empty_rects,
    ] {
        channel
            .handle_message(display_server::DRAW_COPY, &payload)
            .await
            .expect("draw_copy must not error");
        assert!(drain_image_events(&mut peers).is_empty());
    }
}

/// A DRAW_BLACKNESS payload over `bbox` with `clip` and a null mask.
fn blackness_payload(bbox: WireRect, clip: Clip) -> Vec<u8> {
    let mut v = Vec::new();
    DrawBase {
        surface_id: 0,
        bbox: rect(bbox),
        clip,
    }
    .write(&mut v);
    v.extend_from_slice(&[0u8; SpiceBlackness::SIZE]);
    v
}

/// The clip of each FillRect emitted so far.
fn drain_fill_clips(peers: &mut TestChannelPeers) -> Vec<Vec<(u32, u32, u32, u32)>> {
    let mut out = Vec::new();
    while let Ok(event) = peers.events.try_recv() {
        if let ChannelEvent::FillRect { clip, .. } = event {
            out.push(clip);
        }
    }
    out
}

#[tokio::test]
async fn fill_clip_is_merged_and_clamped_to_its_box() {
    let (mut channel, mut peers) = test_display_channel().await;
    let bbox: WireRect = (0, 0, 100, 100);
    let clip = Clip::rects(vec![
        rect((0, 0, 50, 50)),
        rect((0, 0, 50, 50)),
        rect((0, 50, 50, 500)),
    ]);
    channel
        .handle_message(
            display_server::DRAW_BLACKNESS,
            &blackness_payload(bbox, clip),
        )
        .await
        .expect("draw_blackness must not error");
    assert_eq!(drain_fill_clips(&mut peers), vec![vec![(0, 0, 100, 50)]]);
}

#[tokio::test]
async fn fill_with_too_complex_a_clip_is_skipped() {
    let (mut channel, mut peers) = test_display_channel().await;
    let bbox: WireRect = (0, 0, 4096, 4096);
    let rects: Vec<Rect> = (0..=MAX_CLIP_RECTS as u32)
        .map(|i| rect((i, i, i + 1, i + 1)))
        .collect();
    channel
        .handle_message(
            display_server::DRAW_BLACKNESS,
            &blackness_payload(bbox, Clip::rects(rects)),
        )
        .await
        .expect("a refused clip is not an error");
    assert!(drain_fill_clips(&mut peers).is_empty());
}

#[tokio::test]
async fn draw_blend_with_op_put_draws_like_a_copy() {
    // DRAW_BLEND's body is DRAW_COPY's, and its image is found the
    // same way.
    let (mut channel, mut peers) = test_display_channel().await;
    cache_2x2_pixmap(&mut channel, &mut peers, 42).await;

    let image = from_cache_image(ImageType::FromCache, 42, 2, 2);
    channel
        .handle_message(
            display_server::DRAW_BLEND,
            &draw_copy_payload((1, 1, 2, 2), &[], &image),
        )
        .await
        .expect("draw_blend must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].4, vec![15, 14, 13, 255]);
}

#[tokio::test]
async fn draw_copy_src_bitmap_into_its_fixed_fields_is_refused() {
    // spice.proto puts a draw's images after its fixed fields; a
    // pointer back into them names no image.
    let (mut channel, mut peers) = test_display_channel().await;
    let pixels: Vec<u8> = (1..=16).collect();
    let image = pixmap_image(1, 0, 2, 2, 8, &pixels);
    let mut payload = draw_copy_payload((0, 0, 2, 2), &[], &image);
    let copy_at = DrawBase::MIN_SIZE;
    payload[copy_at..copy_at + 4].copy_from_slice(&1u32.to_le_bytes());
    channel
        .handle_message(display_server::DRAW_COPY, &payload)
        .await
        .expect("a refused pointer is not an error");

    assert!(drain_image_events(&mut peers).is_empty());
    assert!(logging::warn_once_keys()
        .contains(&"display:decode_failure:draw_copy:src_bitmap_in_fixed_part"));
}
