//! What the display channel sends: link-up messages, ACKs, and the raw send.

use anyhow::Result;

use super::telemetry::push_ack_interval;
use super::DisplayChannel;
use shakenfist_spice_compression::{SPICE_VIDEO_CODEC_TYPE_H264, SPICE_VIDEO_CODEC_TYPE_MJPEG};
use shakenfist_spice_protocol::display_client;
use shakenfist_spice_protocol::link::H264Offer;
use shakenfist_spice_protocol::logging::{self, message_names};
use shakenfist_spice_protocol::messages::{
    make_message, DisplayInit, PreferredCompression, PreferredVideoCodecType, WireType,
};

/// The video codecs ryll asks the server to stream, most preferred
/// first, sent once at link-up in `PREFERRED_VIDEO_CODEC_TYPE`.
///
/// MJPEG then H.264 by default. spice-server tries its codecs in this
/// order, so it streams MJPEG, avoiding its GStreamer H.264, which does
/// not decode in ryll (shakenfist/ryll#398), while a server that only
/// encodes H.264 can still stream that. The capability bit, not this
/// list, is what makes H.264 eligible at all (`link::display_channel_caps`).
/// `--experimental-h264` puts H.264 first, and `--no-h264` drops it.
pub(super) fn preferred_video_codecs(h264: H264Offer) -> &'static [u8] {
    match h264 {
        H264Offer::Off => &[SPICE_VIDEO_CODEC_TYPE_MJPEG],
        H264Offer::AfterMjpeg => &[SPICE_VIDEO_CODEC_TYPE_MJPEG, SPICE_VIDEO_CODEC_TYPE_H264],
        H264Offer::Preferred => &[SPICE_VIDEO_CODEC_TYPE_H264, SPICE_VIDEO_CODEC_TYPE_MJPEG],
    }
}

/// The H.264 offer this build can honour: `requested` when the
/// renderer has an H.264 decoder (the `h264-decode` feature), and
/// [`H264Offer::Off`] when it does not.
///
/// Without a decoder, every H.264 stream the server chose would be
/// refused at `STREAM_CREATE` and its frames dropped, leaving that
/// part of the screen blank. `Off` withholds both the capability bit
/// (`link::display_channel_caps`) and the codec preference
/// ([`preferred_video_codecs`]), so the server streams MJPEG or sends
/// plain draw commands instead. The session applies this before it
/// builds the display channel's link caps, and
/// [`DisplayChannel::new`] applies it again so a channel built any
/// other way cannot ask for what it cannot decode.
pub(crate) fn supported_h264_offer(requested: H264Offer) -> H264Offer {
    if cfg!(feature = "h264-decode") {
        requested
    } else {
        H264Offer::Off
    }
}

impl DisplayChannel {
    /// Send the one-shot link-up preference messages: image compression
    /// then video codec types.
    pub(super) async fn send_link_up_preferences(&mut self) -> Result<()> {
        // One-shot link-up preference messages. spice-gtk fires both right
        // after the channel reaches STATE_LINKED (channel-display.c:984-995).
        // In ryll the channel is already linked by the time run_loop starts
        // (link/auth happened during session connect), so just after INIT is
        // the equivalent point. Failures here are not fatal — the server
        // falls back to its default codec / compression choice if the
        // messages never arrive — but we propagate any IO error since it
        // indicates the socket is unhealthy and the read loop is about to
        // fail anyway. The compression scheme is whatever the session was
        // configured with (`--preferred-compression`); why the default is
        // `auto-glz` is in docs/configuration.md.
        self.send_preferred_compression(self.preferred_compression)
            .await?;
        self.send_preferred_video_codec_type(preferred_video_codecs(self.h264))
            .await?;
        Ok(())
    }

    pub(super) async fn send_init(&mut self) -> Result<()> {
        let init = DisplayInit {
            cache_id: 1,
            cache_size: 20 * 1024 * 1024, // 20MB
            glz_dict_id: 1,
            glz_dict_window: 3 * 1024 * 1024, // 3MB
        };

        let mut payload = Vec::new();
        init.write(&mut payload);
        let msg = make_message(display_client::INIT, &payload);

        if self.log_config.verbose {
            logging::log_detail(&format!(
                "cache_id={}, cache_size={}, glz_dict_id={}, glz_dict_window={}",
                init.cache_id, init.cache_size, init.glz_dict_id, init.glz_dict_window
            ));
        }

        self.send_with_log(display_client::INIT, &msg).await
    }

    /// Send `SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION` (opcode
    /// 103). Payload is a single u8 from the
    /// `SPICE_IMAGE_COMPRESSION_*` enum (spice.proto:1028-1030).
    /// Called once at link-up from `run_loop`. The server uses
    /// this to pick how it encodes server-driven image fills
    /// (LZ vs GLZ vs QUIC etc).
    pub(super) async fn send_preferred_compression(&mut self, scheme: u8) -> Result<()> {
        let mut payload = Vec::new();
        PreferredCompression {
            image_compression: scheme,
        }
        .write(&mut payload);
        let msg = make_message(display_client::PREFERRED_COMPRESSION, &payload);
        if self.log_config.verbose {
            logging::log_detail(&format!("image_compression={}", scheme));
        }
        self.send_with_log(display_client::PREFERRED_COMPRESSION, &msg)
            .await?;
        self.pref_compression_sent = true;
        Ok(())
    }

    /// Send `SPICE_MSGC_DISPLAY_PREFERRED_VIDEO_CODEC_TYPE`
    /// (opcode 105). Payload is `u8 num_of_codecs` followed by
    /// that many `video_codec_type` u8s in preference order
    /// (spice.proto:1035-1037). spice-gtk's
    /// `spice_display_send_client_preferred_video_codecs`
    /// (channel-display.c:621-642) is the reference encoder.
    /// Called once at link-up from `run_loop`.
    pub(super) async fn send_preferred_video_codec_type(&mut self, codecs: &[u8]) -> Result<()> {
        // The count is a u8, so at most the first 255 codecs are sent.
        let num = u8::try_from(codecs.len()).unwrap_or(u8::MAX);
        let mut payload = Vec::with_capacity(1 + num as usize);
        PreferredVideoCodecType {
            codecs: codecs[..num as usize].to_vec(),
        }
        .write(&mut payload);
        let msg = make_message(display_client::PREFERRED_VIDEO_CODEC_TYPE, &payload);
        if self.log_config.verbose {
            logging::log_detail(&format!(
                "num_of_codecs={}, codecs={:?}",
                num,
                &codecs[..num as usize]
            ));
        }
        self.send_with_log(display_client::PREFERRED_VIDEO_CODEC_TYPE, &msg)
            .await?;
        self.pref_video_codec_type_sent = true;
        Ok(())
    }

    pub(super) async fn send_ack(&mut self) -> Result<()> {
        let msg = make_message(display_client::ACK, &[]);
        self.send_with_log(display_client::ACK, &msg).await?;
        self.last_ack = self.message_count;

        // Record ACK cadence so a bug report can show whether ACK sends
        // stalled. See `docs/diagnostics.md` ("Diagnosing video not keeping up").
        let now = self.traffic.elapsed().as_secs_f64();
        if let Some(prev) = self.last_ack_send_ts_secs {
            push_ack_interval(&mut self.recent_ack_intervals_secs, now - prev);
        }
        self.last_ack_send_ts_secs = Some(now);
        self.ack_send_count = self.ack_send_count.saturating_add(1);
        Ok(())
    }

    pub(super) async fn send_with_log(&mut self, msg_type: u16, data: &[u8]) -> Result<()> {
        let msg_name = message_names::display_client(msg_type);
        if self.log_config.verbose {
            let payload_size = data.len().saturating_sub(6) as u32;
            logging::log_message("sent", "display", msg_type, msg_name, payload_size);
        }
        self.traffic
            .record_sent("display", msg_type, msg_name, data);
        self.opcodes.record_send(msg_type);
        let result = self.send(data).await;
        self.update_snapshot_throttled();
        result
    }

    async fn send(&mut self, data: &[u8]) -> Result<()> {
        if let Some(ref c) = self.capture {
            if !c.packet_sent("display", data) {
                self.capture_dropped_count = self.capture_dropped_count.saturating_add(1);
            }
        }
        self.stream.write_all(data).await?;
        self.stream.flush().await?;
        self.bytes_out += data.len() as u64;
        self.last_send_ts_secs = Some(self.traffic.elapsed().as_secs_f64());
        Ok(())
    }
}
