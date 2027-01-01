//! Tests of GLZ images and the shared dictionary.

use super::*;

// -------------------------------------------------------------------------
// ZLIB_GLZ_RGB inflate bounds (#176)
// -------------------------------------------------------------------------

fn deflate(data: &[u8]) -> Vec<u8> {
    use flate2::write::ZlibEncoder;
    use std::io::Write;
    let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

#[test]
fn inflate_glz_stream_refuses_bomb_past_limit() {
    // A 1x1 image has a limit of 4 + 1 + 64 bytes. 1 MiB of zeros
    // deflates to about a kilobyte and must be refused, even when
    // the header claims the most the limit allows.
    let zlib = deflate(&vec![0u8; 1024 * 1024]);
    assert!(zlib.len() < 4096);
    let limit = glz_stream_limit(1, 1).unwrap();
    assert!(matches!(
        inflate_glz_stream(&zlib, limit, 1, 1),
        Err(InflateGlzError::ExceedsDeclared)
    ));
}

#[test]
fn inflate_glz_stream_accepts_limit_refuses_one_over() {
    // The boundary: a stream exactly at the limit is accepted, one
    // byte over it is refused.
    let limit = glz_stream_limit(1, 1).unwrap();
    let ok = deflate(&vec![7u8; limit]);
    assert_eq!(inflate_glz_stream(&ok, limit, 1, 1).unwrap().len(), limit);
    let over = deflate(&vec![7u8; limit + 1]);
    assert!(matches!(
        inflate_glz_stream(&over, limit, 1, 1),
        Err(InflateGlzError::ExceedsDeclared)
    ));
}

#[test]
fn inflate_glz_stream_stops_at_the_declared_size_not_the_limit() {
    // Two full stored blocks, then a block of the reserved type.
    // Inflated whole, the stream is a zlib error; stopped one byte
    // past a declared size of 10, it never reaches the bad block and
    // is refused as exceeding the declared size. The stored data is
    // well over 32 KiB because miniz_oxide, flate2's default backend,
    // inflates a window ahead of what the reader asks for.
    let mut zlib = vec![0x78, 0x01];
    for _ in 0..2 {
        zlib.extend_from_slice(&[0x00, 0xFF, 0xFF, 0x00, 0x00]);
        zlib.extend_from_slice(&[0u8; 0xFFFF]);
    }
    zlib.push(0x07);
    let stored = 2 * 0xFFFF;
    assert!(glz_stream_limit(256, 256).unwrap() > stored);
    assert!(matches!(
        inflate_glz_stream(&zlib, 10, 256, 256),
        Err(InflateGlzError::ExceedsDeclared)
    ));
    assert!(matches!(
        inflate_glz_stream(&zlib, stored + 1, 256, 256),
        Err(InflateGlzError::Zlib(_))
    ));
}

#[test]
fn inflate_glz_stream_refuses_oversized_declared_size() {
    let zlib = deflate(&[1, 2, 3]);
    assert!(matches!(
        inflate_glz_stream(&zlib, usize::MAX, 2, 2),
        Err(InflateGlzError::DeclaredTooLarge)
    ));
}

#[test]
fn inflate_glz_stream_refuses_declared_size_mismatch() {
    let zlib = deflate(&[1, 2, 3]);
    assert!(matches!(
        inflate_glz_stream(&zlib, 4, 2, 2),
        Err(InflateGlzError::SizeMismatch { inflated: 3 })
    ));
    assert_eq!(inflate_glz_stream(&zlib, 3, 2, 2).unwrap(), vec![1, 2, 3]);
}

#[test]
fn inflate_glz_stream_refuses_absurd_dimensions() {
    let zlib = deflate(&[1, 2, 3]);
    assert!(matches!(
        inflate_glz_stream(&zlib, 3, 65535, 65535),
        Err(InflateGlzError::DimensionsRefused)
    ));
}

/// A 2x2 GLZ stream: the 33 byte header, then one control byte for
/// four literal BGR pixels. Decodes to the RGBA returned alongside.
fn glz_2x2_stream() -> (Vec<u8>, Vec<u8>) {
    let mut stream = Vec::new();
    stream.extend_from_slice(b"  ZL");
    stream.extend_from_slice(&[0, 1, 0, 0]); // version 1.0
    stream.push(0x10); // top down
    stream.extend_from_slice(&2u32.to_be_bytes()); // width
    stream.extend_from_slice(&2u32.to_be_bytes()); // height
    stream.extend_from_slice(&8u32.to_be_bytes()); // stride
    stream.extend_from_slice(&1u64.to_be_bytes()); // image id
    stream.extend_from_slice(&0u32.to_be_bytes()); // window head dist
    stream.push(3); // four literal pixels
    let mut rgba = Vec::new();
    for i in 0..4u8 {
        let (b, g, r) = (i * 3 + 1, i * 3 + 2, i * 3 + 3);
        stream.extend_from_slice(&[b, g, r]);
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    (stream, rgba)
}

/// A 2x2 ZLIB_GLZ_RGB SpiceImage whose wire header claims
/// `declared_glz_size` bytes of GLZ stream.
fn zlib_glz_image(declared_glz_size: u32, glz_stream: &[u8]) -> SpiceImage {
    let zlib = deflate(glz_stream);
    let mut data = Vec::new();
    data.extend_from_slice(&declared_glz_size.to_le_bytes());
    data.extend_from_slice(&(zlib.len() as u32).to_le_bytes());
    data.extend_from_slice(&zlib);
    SpiceImage {
        descriptor: image_descriptor(7, ImageType::ZlibGlzRgb, 0, 2, 2),
        payload: ImagePayload::Other(data),
    }
}

#[tokio::test]
async fn zlib_glz_image_is_inflated_decoded_and_drawn() {
    let (mut channel, mut peers) = test_display_channel().await;
    let (stream, rgba) = glz_2x2_stream();
    let image = zlib_glz_image(stream.len() as u32, &stream);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("draw_copy must not error");

    let events = drain_image_events(&mut peers);
    assert_eq!(events.len(), 1);
    let (_, _, width, height, pixels) = &events[0];
    assert_eq!((*width, *height), (2, 2));
    assert_eq!(pixels, &rgba);
}

/// A GLZ stream of `refs` cross-image references, each naming the
/// id one before this image's own, which an empty dictionary has
/// never held. Two pixels wide per reference, so the references
/// cover the whole image.
fn glz_cross_ref_stream(refs: u32) -> Vec<u8> {
    let mut stream = Vec::new();
    stream.extend_from_slice(b"  ZL");
    stream.extend_from_slice(&[0, 1, 0, 1, 0x18]); // GLZ 1.1, top-down RGB32
    for value in [refs * 2, 1, refs * 8] {
        stream.extend_from_slice(&value.to_be_bytes());
    }
    stream.extend_from_slice(&1u64.to_be_bytes()); // image id
    stream.extend_from_slice(&1u32.to_be_bytes()); // window head dist
    for _ in 0..refs {
        // Two pixels from image_dist 1 at no extra offset.
        stream.extend_from_slice(&[0x40, 0x00, 0x01]);
    }
    stream
}

/// The dictionary's abandoned-reference count has to reach the
/// published snapshot, which is the only place a bug report can
/// read it: `StatsResult` has no member for it. Asserted through a
/// real decode rather than by setting the field, so deleting the
/// line that publishes it fails here.
#[tokio::test]
async fn abandoned_glz_cross_refs_reach_the_published_snapshot() {
    let (mut channel, _peers) = test_display_channel().await;
    let refs = 3u32;
    let stream = glz_cross_ref_stream(refs);
    let zlib = deflate(&stream);
    let mut data = Vec::new();
    data.extend_from_slice(&(stream.len() as u32).to_le_bytes());
    data.extend_from_slice(&(zlib.len() as u32).to_le_bytes());
    data.extend_from_slice(&zlib);
    let image = SpiceImage {
        descriptor: image_descriptor(9, ImageType::ZlibGlzRgb, 0, refs * 2, 1),
        payload: ImagePayload::Other(data),
    };

    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, refs * 2, 1), &[], &image),
        )
        .await
        .expect("an image with unsatisfiable references is not an error");

    // The first reference waits out the image's whole budget and
    // is the one the `glz:cross_ref_timeout` warning names; every
    // later one is abandoned without waiting, which is what this
    // counter carries.
    assert_eq!(
        channel.glz_dictionary.cross_refs_abandoned(),
        u64::from(refs) - 1,
        "the dictionary counted the abandoned references"
    );
    channel.update_snapshot();
    assert_eq!(
        channel
            .snapshot
            .lock()
            .expect("lock poisoned")
            .glz_dictionary_cross_refs_abandoned,
        u64::from(refs) - 1,
        "and the snapshot publishes what the dictionary counted"
    );
}

/// A 1x2 RGB32 GLZ image, wrapped in zlib or not, whose header's id
/// is not its descriptor's.
fn glz_1x2(
    descriptor_id: u64,
    header_id: u64,
    flags: u8,
    top_down: bool,
    zlib: bool,
    body: &[u8],
) -> SpiceImage {
    let mut stream = b"  ZL".to_vec();
    stream.extend_from_slice(&[0, 1, 0, 1, if top_down { 0x18 } else { 0x08 }]);
    for value in [1u32, 2, 4] {
        stream.extend_from_slice(&value.to_be_bytes());
    }
    stream.extend_from_slice(&header_id.to_be_bytes());
    stream.extend_from_slice(&1u32.to_be_bytes()); // window head dist
    stream.extend_from_slice(body);
    let mut data = (stream.len() as u32).to_le_bytes().to_vec();
    let image_type = if zlib {
        let deflated = deflate(&stream);
        data.extend_from_slice(&(deflated.len() as u32).to_le_bytes());
        data.extend_from_slice(&deflated);
        ImageType::ZlibGlzRgb
    } else {
        data.extend_from_slice(&stream);
        ImageType::GlzRgb
    };
    SpiceImage {
        descriptor: image_descriptor(descriptor_id, image_type, flags, 1, 2),
        payload: ImagePayload::Other(data),
    }
}

/// Two literal pixels, blue 10 then blue 20, for [`glz_1x2`].
const TWO_BLUES: &[u8] = &[1, 10, 0, 0, 20, 0, 0];

/// Draw a 1x2 image and return the blue of its two rows from the top
/// down, or None if nothing was drawn.
async fn drawn_blues(
    channel: &mut DisplayChannel,
    peers: &mut TestChannelPeers,
    image: &SpiceImage,
) -> Option<[u8; 2]> {
    let payload = draw_copy_payload((0, 0, 2, 1), &[], image);
    channel
        .handle_message(display_server::DRAW_COPY, &payload)
        .await
        .expect("draw_copy must not error");
    let events = drain_image_events(peers);
    let (.., pixels) = events.first()?;
    Some([pixels[2], pixels[6]])
}

#[tokio::test]
async fn glz_images_are_cached_when_the_server_asks_for_it() {
    for (flags, from_cache) in [
        (IMAGE_FLAGS_CACHE_ME, ImageType::FromCache),
        (IMAGE_FLAGS_CACHE_REPLACE_ME, ImageType::FromCacheLossless),
    ] {
        for zlib in [false, true] {
            let (mut channel, mut peers) = test_display_channel().await;
            let image = glz_1x2(0x1234, 5, flags, false, zlib, TWO_BLUES);
            let drawn = drawn_blues(&mut channel, &mut peers, &image).await;
            assert_eq!(drawn, Some([20, 10]));
            assert_eq!(channel.glz_dictionary.image_ids(), [5]);

            let cached = from_cache_image(from_cache, 0x1234, 1, 2);
            let drawn = drawn_blues(&mut channel, &mut peers, &cached).await;
            assert_eq!(drawn, Some([20, 10]), "zlib: {zlib}");

            // The dictionary has it in the order it was sent, which
            // the reference counts in.
            let copy = glz_1x2(0x5678, 6, 0, true, zlib, &[0x40, 0, 1]);
            let drawn = drawn_blues(&mut channel, &mut peers, &copy).await;
            assert_eq!(drawn, Some([10, 20]), "zlib: {zlib}");
        }
    }
}

#[tokio::test]
async fn glz_images_are_not_cached_unasked() {
    let (mut channel, mut peers) = test_display_channel().await;
    let image = glz_1x2(0x1234, 5, 0, true, false, TWO_BLUES);
    assert!(drawn_blues(&mut channel, &mut peers, &image)
        .await
        .is_some());
    assert!(channel.image_cache.is_empty());
    assert_eq!(channel.glz_dictionary.image_ids(), [5]);
}

#[tokio::test]
async fn neither_invalidating_pixmaps_nor_reset_touches_the_glz_dictionary() {
    let mut list = 1u16.to_le_bytes().to_vec();
    list.push(1); // a pixmap
    list.extend_from_slice(&5u64.to_le_bytes());
    for (msg_type, payload) in [
        (display_server::INVALIDATE_LIST, &list[..]),
        (display_server::INVAL_ALL_PIXMAPS, &[0]), // no channels to wait for
        (display_server::RESET, &[]),
    ] {
        let (mut channel, mut peers) = test_display_channel().await;
        // The same id in the cache and the dictionary.
        let image = glz_1x2(5, 5, IMAGE_FLAGS_CACHE_ME, true, false, TWO_BLUES);
        assert!(drawn_blues(&mut channel, &mut peers, &image)
            .await
            .is_some());
        assert_eq!(channel.image_cache.len(), 1);
        channel
            .handle_message(msg_type, payload)
            .await
            .expect("the message must not error");

        assert!(channel.image_cache.is_empty());
        let copy = glz_1x2(6, 6, 0, true, false, &[0x40, 0, 1]);
        let drawn = drawn_blues(&mut channel, &mut peers, &copy).await;
        assert_eq!(drawn, Some([10, 20]), "message {msg_type}");
    }
}

#[tokio::test]
async fn zlib_glz_image_with_a_wrong_declared_size_is_refused() {
    let (mut channel, mut peers) = test_display_channel().await;
    let (stream, _) = glz_2x2_stream();
    let image = zlib_glz_image(stream.len() as u32 + 1, &stream);
    channel
        .handle_message(
            display_server::DRAW_COPY,
            &draw_copy_payload((0, 0, 2, 2), &[], &image),
        )
        .await
        .expect("a refused image is not an error");

    assert!(drain_image_events(&mut peers).is_empty());
}
