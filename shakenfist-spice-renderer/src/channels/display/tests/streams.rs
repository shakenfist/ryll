//! Tests of video stream handling.

use super::*;

// -------------------------------------------------------------------------
// STREAM_CREATE bounds and ordering
//
// These drive `handle_message` directly rather than testing the
// constants, because the defects worth catching here are ordering
// defects: which of the cap check, the decoder construction and the
// teardown of a previous stream runs first decides whether a
// hostile CREATE can evict a working stream or force a megabyte
// allocation per message.
// -------------------------------------------------------------------------

/// Codec 2 is VP8: a real SPICE codec type that `video::for_stream`
/// does not build a decoder for, so it takes the UnsupportedCodec
/// arm without being obvious junk.
const CODEC_VP8_UNSUPPORTED: u8 = 2;

#[tokio::test]
async fn stream_create_past_the_cap_is_refused_and_counted() {
    let (mut channel, _peer) = test_display_channel().await;

    for stream_id in 0..MAX_CONCURRENT_STREAMS as u32 {
        channel
            .handle_message(
                display_server::STREAM_CREATE,
                &stream_create_payload(stream_id, SPICE_VIDEO_CODEC_TYPE_MJPEG),
            )
            .await
            .expect("stream_create must not error");
    }
    assert_eq!(channel.streams.len(), MAX_CONCURRENT_STREAMS);
    assert_eq!(
        channel.streams_rejected_total, 0,
        "the cap is not reached yet"
    );

    // One past the cap, on a fresh id.
    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(MAX_CONCURRENT_STREAMS as u32, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("a refused stream_create is not an error");

    assert_eq!(
        channel.streams.len(),
        MAX_CONCURRENT_STREAMS,
        "the map must not grow past the cap"
    );
    assert_eq!(channel.streams_rejected_total, 1);
    assert_eq!(
        channel.streams_created_total, MAX_CONCURRENT_STREAMS as u64,
        "a refusal must not count as a creation"
    );
}

#[tokio::test]
async fn a_re_create_at_the_cap_is_not_refused() {
    // A re-CREATE replaces an entry rather than adding one, so it
    // cannot grow the map and must be exempt from the cap. Getting
    // this wrong is silent: the server's stream simply stops
    // updating once the cap is reached.
    let (mut channel, _peer) = test_display_channel().await;

    for stream_id in 0..MAX_CONCURRENT_STREAMS as u32 {
        channel
            .handle_message(
                display_server::STREAM_CREATE,
                &stream_create_payload(stream_id, SPICE_VIDEO_CODEC_TYPE_MJPEG),
            )
            .await
            .expect("stream_create must not error");
    }

    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(0, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("re-create must not error");

    assert_eq!(
        channel.streams_rejected_total, 0,
        "a re-create is not a refusal"
    );
    assert_eq!(channel.streams.len(), MAX_CONCURRENT_STREAMS);
    assert!(
        channel.streams.contains_key(&0),
        "the re-created id must be live"
    );
}

#[tokio::test]
async fn re_create_on_a_live_id_retires_the_previous_stream() {
    let (mut channel, _peer) = test_display_channel().await;

    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(7, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("stream_create must not error");
    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(7, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("re-create must not error");

    assert_eq!(
        channel.streams.len(),
        1,
        "the id must hold exactly one entry"
    );
    assert_eq!(
        channel.streams_created_total, 2,
        "both creates count; the replacement is a real stream"
    );
    assert_eq!(
        channel.streams_destroyed_total, 1,
        "destroyed_total must stay paired with created_total"
    );
    assert_eq!(
        channel.recently_destroyed_streams.len(),
        1,
        "the outgoing stream's counters must reach the recently-destroyed ring \
         rather than being dropped with its StreamState"
    );
}

#[tokio::test]
async fn re_create_with_an_unsupported_codec_leaves_the_live_stream_alone() {
    // The ordering defect this pins: if the teardown runs before
    // `video::for_stream`, a re-CREATE naming a codec this build
    // cannot decode retires the working stream and then declines
    // to install a replacement, blanking the promoted region for
    // the rest of the session. Ignoring the message is strictly
    // better.
    let (mut channel, _peer) = test_display_channel().await;

    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(3, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("stream_create must not error");

    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(3, CODEC_VP8_UNSUPPORTED),
        )
        .await
        .expect("an unsupported codec is not an error");

    let surviving = channel
        .streams
        .get(&3)
        .expect("the working stream must survive a re-create it cannot honour");
    assert_eq!(
        surviving.codec_type, SPICE_VIDEO_CODEC_TYPE_MJPEG,
        "the surviving stream must be the original, not a half-built replacement"
    );
    assert_eq!(
        channel.streams_destroyed_total, 0,
        "nothing was destroyed, so nothing may be counted as destroyed"
    );
    assert!(
        channel.recently_destroyed_streams.is_empty(),
        "an ignored re-create must not retire anything"
    );
}

#[tokio::test]
async fn an_unsupported_codec_on_a_fresh_id_creates_nothing() {
    let (mut channel, _peer) = test_display_channel().await;

    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(1, CODEC_VP8_UNSUPPORTED),
        )
        .await
        .expect("an unsupported codec is not an error");

    assert!(channel.streams.is_empty());
    assert_eq!(channel.streams_created_total, 0);
    assert_eq!(
        channel.streams_rejected_total, 0,
        "an unsupported codec is not a cap refusal; the counters mean different things"
    );
}

/// `count` 64x64 H.264 frames, each decodable on its own after the
/// first (an IDR), from the encoder a SPICE server would use.
#[cfg(all(feature = "h264-decode", feature = "encoder"))]
fn h264_frames(count: usize) -> Vec<Vec<u8>> {
    use shakenfist_spice_compression::{Bgrx, H264Config, H264Encoder};
    let mut config = H264Config::new(64, 64, 30);
    config.slices = 1;
    config.skip_frames = false;
    let mut encoder = H264Encoder::new(config).expect("an encoder");
    (0..count)
        .map(|i| {
            let pixels: Vec<u8> = (0..64 * 64 * 4).map(|b| (b * 7 + i * 13) as u8).collect();
            let image = Bgrx::new(&pixels, 64, 64, 64 * 4).expect("a valid image");
            encoder
                .encode(&image)
                .expect("encode")
                .expect("frame skipping is off")
                .data
        })
        .collect()
}

/// A `STREAM_DATA` body carrying `data` for stream `id`.
#[cfg(feature = "h264-decode")]
fn stream_data_payload(id: u32, data: &[u8]) -> Vec<u8> {
    use shakenfist_spice_protocol::messages::StreamData;
    let mut v = Vec::new();
    StreamData {
        base: StreamDataHeader {
            id,
            multi_media_time: 0,
        },
        data: data.to_vec(),
    }
    .write(&mut v);
    v
}

/// Send each of `frames` to stream `id`.
#[cfg(feature = "h264-decode")]
async fn send_stream_frames(channel: &mut DisplayChannel, id: u32, frames: &[Vec<u8>]) {
    for frame in frames {
        channel
            .handle_message(display_server::STREAM_DATA, &stream_data_payload(id, frame))
            .await
            .expect("stream_data must not error");
    }
}

// A streaming agent may pick H.264 although ryll asks for MJPEG
// first, and spice-server's H.264 does not decode in ryll (#398).
// Nothing shows on screen to say why, so ryll warns, once per
// stream, naming --no-h264. Needs the H.264 decoder: without it the
// stream is refused at STREAM_CREATE and there is nothing to warn
// about.
#[cfg(feature = "h264-decode")]
#[tokio::test]
async fn an_h264_stream_that_never_decodes_is_warned_about_once() {
    let (mut channel, _peers) = test_display_channel().await;
    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(7, SPICE_VIDEO_CODEC_TYPE_H264),
        )
        .await
        .expect("stream_create must not error");
    let junk = vec![vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xAA, 0x55, 0xAA]; 9];
    send_stream_frames(&mut channel, 7, &junk).await;
    assert!(
        !channel.streams[&7].warned_never_decodes,
        "warned before the threshold"
    );
    send_stream_frames(&mut channel, 7, &junk[..1]).await;
    let stream = &channel.streams[&7];
    assert_eq!(stream.frames_decoded_ok, 0);
    assert_eq!(stream.frames_received, H264_NO_PICTURE_WARN_FRAMES);
    assert!(stream.warned_never_decodes, "not warned at the threshold");
}

#[cfg(all(feature = "h264-decode", feature = "encoder"))]
#[tokio::test]
async fn streams_that_decode_or_are_mjpeg_are_not_warned_about() {
    let (mut channel, _peers) = test_display_channel().await;
    create_surface(&mut channel, 0, (64, 64)).await;
    for (id, codec) in [
        (7, SPICE_VIDEO_CODEC_TYPE_H264),
        (8, SPICE_VIDEO_CODEC_TYPE_MJPEG),
    ] {
        channel
            .handle_message(
                display_server::STREAM_CREATE,
                &stream_create_payload(id, codec),
            )
            .await
            .expect("stream_create must not error");
    }
    send_stream_frames(&mut channel, 7, &h264_frames(12)).await;
    send_stream_frames(&mut channel, 8, &vec![vec![0xFF, 0xD8, 0x00]; 12]).await;
    assert!(channel.streams[&7].frames_decoded_ok > 0);
    assert!(!channel.streams[&7].warned_never_decodes);
    assert_eq!(channel.streams[&8].frames_decoded_ok, 0);
    assert!(!channel.streams[&8].warned_never_decodes);
}

// A dest rect with right < left (or bottom < top) encloses no
// pixels. Such a frame used to be emitted as a 0-wide ImageReady
// and counted in `frames_decoded_ok`, which reads as "painted" in
// `stats`, in bug reports and in the stream counters.
#[cfg(all(feature = "h264-decode", feature = "encoder"))]
#[tokio::test]
async fn a_frame_with_an_inverted_dest_is_dropped_not_counted_as_decoded() {
    // Inverted horizontally, and inverted vertically: either one
    // leaves nothing to paint, and the two are separate edges of
    // the same guard.
    let inverted = [
        Rect {
            top: 0,
            left: 64,
            bottom: 64,
            right: 0,
        },
        Rect {
            top: 64,
            left: 0,
            bottom: 0,
            right: 64,
        },
    ];
    for dest in inverted {
        let (mut channel, mut peers) = test_display_channel().await;
        channel
            .handle_message(
                display_server::STREAM_CREATE,
                &stream_create_payload_with_dest(7, SPICE_VIDEO_CODEC_TYPE_H264, dest),
            )
            .await
            .expect("stream_create must not error");
        let frames = h264_frames(12);
        send_stream_frames(&mut channel, 7, &frames).await;

        let stream = &channel.streams[&7];
        assert_eq!(
            stream.frames_received,
            frames.len() as u64,
            "{dest:?}: every frame should still reach the decoder"
        );
        assert_eq!(
            stream.frames_decoded_ok, 0,
            "{dest:?}: a frame that paints nothing is not a decode"
        );
        assert!(
            stream.frames_dropped_empty_dest > 0,
            "{dest:?}: the dropped frames should be counted somewhere"
        );

        // Nothing should have been handed to the renderer: a 0-wide
        // or 0-high ImageReady is what the surface used to be
        // offered.
        let mut images = 0;
        while let Ok(event) = peers.events.try_recv() {
            if matches!(event, ChannelEvent::ImageReady { .. }) {
                images += 1;
            }
        }
        assert_eq!(
            images, 0,
            "{dest:?}: an unpaintable frame was still emitted"
        );

        // The decoder is working, so the stream must not be
        // accused of never decoding, and must not look stalled.
        // Both followed from the drop, not from anything the
        // server did wrong.
        assert!(
            !stream.warned_never_decodes,
            "{dest:?}: a decoder that decoded every frame was blamed"
        );
        assert!(
            stream.last_decode_ok_ts_secs.is_some(),
            "{dest:?}: a decode happened, so the stream is not stale"
        );
    }
}

// The control socket's `stats` reads what the channel publishes. Fill
// the snapshot through the channel itself, not by hand, so that a
// change to the opcode key or the publish path shows here. Drives a
// real H.264 stream, so it needs both the encoder and the decoder.
#[cfg(all(unix, feature = "h264-decode", feature = "encoder"))]
#[tokio::test]
async fn stats_reports_what_the_channel_publishes() {
    use crate::control::protocol::{CodecDecodeStats, DisplayStats};

    let (mut channel, _peers) = test_display_channel().await;
    create_surface(&mut channel, 0, (64, 64)).await;
    channel
        .handle_message(display_server::MARK, &[])
        .await
        .expect("mark must not error");
    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(7, SPICE_VIDEO_CODEC_TYPE_H264),
        )
        .await
        .expect("stream_create must not error");
    send_stream_frames(&mut channel, 7, &h264_frames(3)).await;
    channel.update_snapshot();

    let stats = DisplayStats::from(&*channel.snapshot.lock().expect("snapshot"));
    assert_eq!(stats.channel_id, 0);
    assert_eq!(stats.marks_received, 1);
    assert_eq!(stats.streams_active, 1);
    assert_eq!(stats.streams_created_total, 1);
    assert_eq!(
        stats.decodes.get("h264"),
        Some(&CodecDecodeStats {
            decodes_total: 3,
            decode_failures_total: 0,
        })
    );
    let stream = &stats.streams[0];
    assert_eq!(
        (stream.stream_id, stream.codec.as_str(), stream.codec_type),
        (7, "h264", SPICE_VIDEO_CODEC_TYPE_H264)
    );
    assert_eq!((stream.width, stream.height), (64, 64));
    assert_eq!(
        (
            stream.frames_received,
            stream.frames_decoded_ok,
            stream.frames_decode_failed
        ),
        (3, 3, 0)
    );
    assert_eq!(stream.destroyed_at_secs, None);
}

#[tokio::test]
async fn stream_create_without_its_clip_is_ignored() {
    let (mut channel, _peer) = test_display_channel().await;
    let mut create = stream_create_payload(7, SPICE_VIDEO_CODEC_TYPE_MJPEG);
    assert_eq!(create.len(), StreamCreate::MIN_SIZE);
    create.pop();
    channel
        .handle_message(display_server::STREAM_CREATE, &create)
        .await
        .expect("a STREAM_CREATE without its clip is ignored");

    // A RECTS clip claiming one rectangle, and no rectangle.
    create.push(clip_type::RECTS);
    create.extend_from_slice(&1u32.to_le_bytes());
    channel
        .handle_message(display_server::STREAM_CREATE, &create)
        .await
        .expect("a STREAM_CREATE with its clip rects cut short is ignored");
    assert!(channel.streams.is_empty());
    assert_eq!(channel.streams_created_total, 0);
    assert!(logging::warn_once_keys().contains(&"display:decode_failure:stream_create:malformed"));
}
