//! Tests of what the display channel sends when the link comes up.

use super::*;

// -------------------------------------------------------------------------
// The bytes the display channel sends
//
// Pinned from what ryll sent before its client messages moved onto the
// protocol crate's writers, so that the move cannot change them.
// -------------------------------------------------------------------------

// The scheme asked for at link-up comes from configuration: AUTO_GLZ by
// default, and exactly LZ4 when asked, since spice-server only sends LZ4
// images to a client that requests that scheme.
#[tokio::test]
async fn link_up_sends_the_configured_compression() {
    for (scheme, wire) in [
        (image_compression::AUTO_GLZ, 2u8),
        (image_compression::LZ4, 7u8),
    ] {
        let (mut channel, mut peers) = test_display_channel().await;
        channel.preferred_compression = scheme;
        channel
            .send_link_up_preferences()
            .await
            .expect("send link-up preferences");
        assert_eq!(peers.read_sent(7).await, vec![103, 0, 1, 0, 0, 0, wire]);
        if cfg!(feature = "h264-decode") {
            // MJPEG (1) then H.264 (3); see preferred_video_codecs.
            assert_eq!(peers.read_sent(9).await, vec![105, 0, 3, 0, 0, 0, 2, 1, 3]);
        } else {
            // No decoder, so no H.264: MJPEG (1) only.
            assert_eq!(peers.read_sent(8).await, vec![105, 0, 2, 0, 0, 0, 1, 1]);
        }
    }
}

#[tokio::test]
async fn link_up_messages_are_unchanged() {
    let (mut channel, mut peers) = test_display_channel().await;

    channel.send_init().await.expect("send INIT");
    assert_eq!(
        peers.read_sent(6 + 14).await,
        vec![
            101, 0, 14, 0, 0, 0, // mini header: INIT, 14 bytes
            1, // pixmap_cache_id
            0x00, 0x00, 0x40, 0x01, 0, 0, 0, 0, // pixmap_cache_size: 20 MiB
            1, // glz_dictionary_id
            0x00, 0x00, 0x30, 0x00, // glz_dictionary_window_size: 3 MiB
        ]
    );

    channel
        .send_preferred_compression(image_compression::AUTO_GLZ)
        .await
        .expect("send PREFERRED_COMPRESSION");
    assert_eq!(peers.read_sent(7).await, vec![103, 0, 1, 0, 0, 0, 2]);

    // What run_loop sends at link-up by default: MJPEG (1) then
    // H.264 (3). See preferred_video_codecs.
    channel
        .send_preferred_video_codec_type(preferred_video_codecs(H264Offer::default()))
        .await
        .expect("send PREFERRED_VIDEO_CODEC_TYPE");
    assert_eq!(peers.read_sent(9).await, vec![105, 0, 3, 0, 0, 0, 2, 1, 3]);

    // With --experimental-h264: H.264 (3) then MJPEG (1), the
    // multi-codec list keeping its order on the wire.
    channel
        .send_preferred_video_codec_type(preferred_video_codecs(H264Offer::Preferred))
        .await
        .expect("send PREFERRED_VIDEO_CODEC_TYPE");
    assert_eq!(peers.read_sent(9).await, vec![105, 0, 3, 0, 0, 0, 2, 3, 1]);

    // With --no-h264: MJPEG (1) only.
    channel
        .send_preferred_video_codec_type(preferred_video_codecs(H264Offer::Off))
        .await
        .expect("send PREFERRED_VIDEO_CODEC_TYPE");
    assert_eq!(peers.read_sent(8).await, vec![105, 0, 2, 0, 0, 0, 1, 1]);

    // More codecs than the u8 count can say: the first 255 are sent.
    let codecs: Vec<u8> = (0..300).map(|i| (i % 7) as u8).collect();
    channel
        .send_preferred_video_codec_type(&codecs)
        .await
        .expect("send PREFERRED_VIDEO_CODEC_TYPE");
    let sent = peers.read_sent(6 + 256).await;
    assert_eq!(&sent[..7], &[105, 0, 0, 1, 0, 0, 255]);
    assert_eq!(&sent[7..], &codecs[..255]);
}

#[test]
fn the_h264_offer_is_off_without_a_decoder() {
    for requested in [H264Offer::Off, H264Offer::AfterMjpeg, H264Offer::Preferred] {
        let expected = if cfg!(feature = "h264-decode") {
            requested
        } else {
            H264Offer::Off
        };
        assert_eq!(supported_h264_offer(requested), expected);
    }
}

#[tokio::test]
async fn a_display_channel_only_offers_h264_it_can_decode() {
    // test_display_channel() asks for the default offer.
    let (channel, _peers) = test_display_channel().await;
    let expected = if cfg!(feature = "h264-decode") {
        H264Offer::default()
    } else {
        H264Offer::Off
    };
    assert_eq!(channel.h264, expected);
}

#[test]
fn preferred_video_codecs_follow_the_h264_offer() {
    // Default: MJPEG first, so spice-server keeps streaming MJPEG
    // (shakenfist/ryll#398), then H.264.
    assert_eq!(
        preferred_video_codecs(H264Offer::default()),
        &[SPICE_VIDEO_CODEC_TYPE_MJPEG, SPICE_VIDEO_CODEC_TYPE_H264]
    );
    // --experimental-h264: H.264 first, MJPEG as the fallback.
    assert_eq!(
        preferred_video_codecs(H264Offer::Preferred),
        &[SPICE_VIDEO_CODEC_TYPE_H264, SPICE_VIDEO_CODEC_TYPE_MJPEG]
    );
    // --no-h264: MJPEG only.
    assert_eq!(
        preferred_video_codecs(H264Offer::Off),
        &[SPICE_VIDEO_CODEC_TYPE_MJPEG]
    );
}

#[tokio::test]
async fn stream_report_bytes_are_unchanged() {
    let (mut channel, mut peers) = test_display_channel().await;

    // A 51-byte STREAM_CREATE (the clip type ends it) for MJPEG
    // stream 7, so that there is a stream to report on.
    let mut create = vec![0u8; 51];
    create[4..8].copy_from_slice(&7u32.to_le_bytes());
    create[9] = SPICE_VIDEO_CODEC_TYPE_MJPEG;
    channel
        .handle_message(display_server::STREAM_CREATE, &create)
        .await
        .expect("stream_create");

    let stream = channel.streams.get_mut(&7).expect("stream 7 exists");
    stream.report_unique_id = 0xdead_beef;
    stream.report_start_frame_mm_time = 100;
    stream.report_end_frame_mm_time = 0;
    stream.report_num_frames = 5;
    stream.report_num_drops = 1;

    channel
        .send_stream_report(7)
        .await
        .expect("send STREAM_REPORT");
    let sent = peers.read_sent(6 + 32).await;
    assert_eq!(
        &sent[..30],
        &[
            102, 0, 32, 0, 0, 0, // mini header: STREAM_REPORT, 32 bytes
            7, 0, 0, 0, // stream_id
            0xef, 0xbe, 0xad, 0xde, // unique_id
            100, 0, 0, 0, // start_frame_mm_time
            0, 0, 0, 0, // end_frame_mm_time
            5, 0, 0, 0, // num_frames
            1, 0, 0, 0, // num_drops
        ]
    );
    // last_frame_delay is end_frame_mm_time minus the clock's now,
    // which has advanced by however long the test took.
    let delay = i32::from_le_bytes([sent[30], sent[31], sent[32], sent[33]]);
    assert!((-60_000..=0).contains(&delay), "delay {delay}");
    assert_eq!(&sent[34..], &[0xff, 0xff, 0xff, 0xff]); // audio_delay
}
