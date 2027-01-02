//! Tests of what `handle_message` answers itself: surfaces, palette
//! invalidation, short messages.

use super::*;

// The main channel judges a resize it asked the guest for by
// whether a new primary surface appears, so the display channel
// has to publish that surface and only that surface (#485).
#[tokio::test]
async fn a_surface_id_the_mirror_would_refuse_is_not_held() {
    // The ids are the server's to choose, so holding every one it
    // sent would let it grow the map without limit.
    let (mut channel, _peers) = test_display_channel().await;
    create_surface(&mut channel, MAX_SURFACE_ID - 1, (8, 8)).await;
    create_surface(&mut channel, MAX_SURFACE_ID, (8, 8)).await;
    assert_eq!(
        channel.surface_sizes.keys().copied().collect::<Vec<_>>(),
        vec![MAX_SURFACE_ID - 1]
    );
}

#[tokio::test]
async fn a_primary_surface_create_is_published() {
    let (mut channel, _peers, primary) = test_display_channel_full().await;
    assert_eq!(primary.get(), None, "nothing is published before a surface");

    channel
        .handle_message(
            display_server::SURFACE_CREATE,
            &surface_create_payload(0, 1992, 1256),
        )
        .await
        .expect("surface_create must not error");
    let published = primary.get().expect("the primary surface is published");
    assert_eq!((published.width, published.height), (1992, 1256));
    assert_eq!(published.generation, 1, "the session's first surface");

    channel
        .handle_message(
            display_server::SURFACE_CREATE,
            &surface_create_payload(4, 640, 480),
        )
        .await
        .expect("surface_create must not error");
    assert_eq!(
        primary.get(),
        Some(published),
        "an off-screen surface is not the primary one, not even a generation"
    );
}

// spice-server sends INVAL_ALL_PALETTES on every connect (#446). With
// no palette cache it is a no-op, and must not be treated as an
// unknown message, which raised a Gap warning.
#[tokio::test]
async fn palette_invalidations_are_handled_not_unknown() {
    let (mut channel, _peer) = test_display_channel().await;

    channel
        .handle_message(display_server::INVAL_ALL_PALETTES, &[])
        .await
        .expect("inval_all_palettes must not error");
    channel
        .handle_message(display_server::INVAL_PALETTE, &0u64.to_le_bytes())
        .await
        .expect("inval_palette must not error");

    assert_eq!(channel.opcodes.unknown_count(), 0);
    let keys = logging::warn_once_keys();
    assert!(!keys.contains(&"display:hexdump:107"));
    assert!(!keys.contains(&"display:hexdump:108"));
}

// -------------------------------------------------------------------------
// Failure policy for malformed messages. Some end the channel (Err),
// the rest are skipped; these pin which is which, so that a change
// in either direction is deliberate.
// -------------------------------------------------------------------------

#[tokio::test]
async fn short_messages_that_end_the_channel() {
    let (mut channel, _peer) = test_display_channel().await;
    for (msg_type, len) in [
        (display_server::SURFACE_CREATE, SurfaceCreate::SIZE - 1),
        (display_server::SET_ACK, SetAck::SIZE - 1),
        (display_server::PING, Ping::SIZE - 1),
        (display_server::NOTIFY, NotifyMessage::MIN_SIZE - 1),
    ] {
        assert!(
            channel
                .handle_message(msg_type, &vec![0; len])
                .await
                .is_err(),
            "a short message {} must end the channel",
            msg_type
        );
    }
}

#[tokio::test]
async fn short_surface_destroy_and_stream_clip_are_ignored() {
    let (mut channel, mut peers) = test_display_channel().await;
    channel
        .handle_message(display_server::SURFACE_DESTROY, &[1, 0, 0])
        .await
        .expect("a short SURFACE_DESTROY is ignored");
    channel
        .handle_message(display_server::STREAM_CLIP, &[1, 0, 0])
        .await
        .expect("a short STREAM_CLIP is ignored");
    assert!(
        peers.events.try_recv().is_err(),
        "an ignored message emits nothing"
    );
}

#[tokio::test]
async fn short_stream_messages_are_ignored() {
    let (mut channel, _peer) = test_display_channel().await;
    channel
        .handle_message(
            display_server::STREAM_CREATE,
            &stream_create_payload(7, SPICE_VIDEO_CODEC_TYPE_MJPEG),
        )
        .await
        .expect("stream_create must not error");

    // A frame whose data_size runs past the body.
    let mut frame = Vec::new();
    for v in [7u32, 0, 10] {
        frame.extend_from_slice(&v.to_le_bytes());
    }
    frame.extend_from_slice(&[0xff, 0xd8]);
    channel
        .handle_message(display_server::STREAM_DATA, &frame)
        .await
        .expect("a short STREAM_DATA is ignored");
    channel
        .handle_message(display_server::STREAM_DATA_SIZED, &frame)
        .await
        .expect("a short STREAM_DATA_SIZED is ignored");
    assert_eq!(
        channel.streams[&7].frames_received, 0,
        "an ignored frame is not counted"
    );
    assert!(logging::warn_once_keys().contains(&"display:decode_failure:stream_data:malformed"));

    channel
        .handle_message(display_server::STREAM_DESTROY, &[7, 0, 0])
        .await
        .expect("a short STREAM_DESTROY is ignored");
    assert!(channel.streams.contains_key(&7));
    assert_eq!(channel.streams_destroyed_total, 0);
}
