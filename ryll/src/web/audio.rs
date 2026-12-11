//! [`PlaybackSink`] implementation for `--web` mode.
//!
//! Plumbing summary:
//!
//! - `run_web` hands this sink to `run_connection` as
//!   `PlaybackOutput::Sink`, so the renderer's `PlaybackChannel`
//!   opens no audio device on the server: the guest's audio
//!   reaches the operator only through the browser. The channel
//!   calls into the sink from its async task on every Opus DATA
//!   packet, before it decodes the packet. (It still decodes, to
//!   keep the control socket's playback counters meaningful; this
//!   sink ignores the decoded PCM.)
//! - The sink holds an `Arc<Mutex<Option<mpsc::Sender<...>>>>`.
//!   The active `WebrtcBridge`'s audio pump owns the matching
//!   `Receiver`, which is plugged in at `/offer` time by the
//!   signalling handler.
//! - Each fresh `/offer` replaces the bridge and drops the old
//!   `Sender`; the old audio pump's `Receiver` then closes and
//!   the pump exits cleanly.
//!
//! For SPICE servers that negotiated raw PCM rather than Opus
//! (rare; xspice and QEMU default to Opus), the sink encodes the
//! samples itself with [`PcmOpusEncoder`], which resamples them to
//! 48 kHz and emits one Opus packet per 20 ms frame into the same
//! sender. The browser cannot tell the two paths apart: both
//! arrive as Opus on the one audio track.
//!
//! A geometry the encoder cannot take -- more than stereo, or a
//! rate outside the renderer's playable range, including the 0 Hz
//! a sink is handed when `PLAYBACK_DATA` arrives before any
//! accepted `PLAYBACK_START` -- is still warned about once and
//! discarded, because there is nothing else to do with it.

use std::sync::{Arc, Mutex};

use shakenfist_spice_protocol::warn_once;
use shakenfist_spice_renderer::{PlaybackFormat, PlaybackSink};
use shakenfist_spice_webrtc::{PcmOpusEncoder, PcmOpusError};
use tokio::sync::mpsc;

/// Type alias for the channel the active bridge plugs in.
/// The tuple is `(opus_packet_bytes, samples_in_packet_at_48k)`
/// — matches the signature of
/// `WebrtcBridge::spawn_audio_pump`.
pub type OpusSender = mpsc::Sender<(Vec<u8>, u32)>;

/// Shared slot holding the active bridge's audio sender. The
/// `signalling::post_offer` handler writes into the slot when a
/// new bridge replaces an old one; the playback channel reads
/// from the slot on every Opus packet.
///
/// We use `std::sync::Mutex` rather than `tokio::sync::Mutex`
/// because the playback channel calls into the sink from a
/// regular async tokio task — `tokio::sync::Mutex::blocking_lock`
/// would panic in that context. `std::sync::Mutex` is fine here:
/// the lock is held only for the duration of an `as_ref().clone()`
/// or `*= Some(...)` (microseconds), and contention is rare
/// (one writer per `/offer`, one reader per Opus packet).
pub type ActiveSenderSlot = Arc<Mutex<Option<OpusSender>>>;

/// `PlaybackSink` implementation that forwards Opus packets to
/// whichever bridge is currently active, encoding raw PCM to Opus
/// first when that is what the server negotiated.
pub struct WebPlaybackSink {
    inner: ActiveSenderSlot,
    /// The encoder for the current raw-PCM stream, if the server
    /// negotiated PCM and its geometry is one we can encode.
    ///
    /// `None` until the first PCM samples arrive, and again after
    /// every `PLAYBACK_START` or `PLAYBACK_STOP`: the resampler's
    /// step and libopus's channel count are both fixed at
    /// construction, so a stream whose geometry changed needs a
    /// fresh encoder rather than a reconfigured one. Opus streams
    /// never touch it.
    ///
    /// A `std::sync::Mutex` for the same reason as
    /// [`ActiveSenderSlot`]: the playback channel calls in from a
    /// plain async task.
    pcm: Mutex<Option<PcmOpusEncoder>>,
}

impl WebPlaybackSink {
    /// Build a new sink and return both the sink itself (for
    /// passing to `run_connection`) and the matching slot
    /// handle (for the signalling handler to plug each
    /// `/offer`'s sender into).
    pub fn new() -> (Arc<Self>, ActiveSenderSlot) {
        let inner: ActiveSenderSlot = Arc::new(Mutex::new(None));
        let sink = Arc::new(Self {
            inner: inner.clone(),
            pcm: Mutex::new(None),
        });
        (sink, inner)
    }
}

impl WebPlaybackSink {
    /// Hand one Opus packet to whichever bridge is active, or drop
    /// it if none is.
    ///
    /// `samples_in_packet` is the packet's duration in 48 kHz
    /// samples per channel; the bridge's pump advances its RTP
    /// timestamp by it.
    fn forward(&self, packet: Vec<u8>, samples_in_packet: u32) {
        // Snapshot the active sender out of the slot so we don't
        // hold the lock across the try_send (which is non-blocking
        // anyway, but principle of least surprise).
        let tx = match self.inner.lock() {
            Ok(guard) => guard.as_ref().cloned(),
            Err(poisoned) => {
                // A panic in another holder poisoned the mutex.
                // We can still recover the inner Option safely;
                // dropping the bad lock would lose state, so
                // recover and continue.
                poisoned.into_inner().as_ref().cloned()
            }
        };
        let Some(tx) = tx else {
            // No active bridge: silently drop. Audio is meaningful
            // only when a viewer is attached.
            return;
        };
        // try_send is non-blocking. On TrySendError::Full we
        // drop the packet (the receiver is slow); on Closed
        // we drop the packet (the bridge is being torn down,
        // the post_offer flow will install a fresh sender).
        match tx.try_send((packet, samples_in_packet)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::debug!("web audio: bridge audio pump full; dropping packet");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("web audio: bridge audio pump closed; dropping packet");
            }
        }
    }

    /// Drop the raw-PCM encoder, so the next PCM samples build one
    /// for the geometry they arrive with. Called on every START
    /// (which includes a mid-session MODE change) and on STOP, so
    /// no resampler state or part-filled frame crosses from one
    /// stream into the next.
    fn reset_pcm_encoder(&self) {
        let mut guard = match self.pcm.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = None;
    }
}

impl PlaybackSink for WebPlaybackSink {
    fn on_start(&self, _format: PlaybackFormat) {
        self.reset_pcm_encoder();
    }

    fn on_opus_packet(&self, packet: &[u8], samples_in_packet: u32) {
        self.forward(packet.to_vec(), samples_in_packet);
    }

    fn on_pcm_samples(&self, samples: &[i16], sample_rate_hz: u32, channels: u8) {
        if samples.is_empty() {
            return;
        }

        // Collect the packets under the encoder lock, then forward
        // them once it is released: `forward` takes the sender
        // slot's lock, and holding two is worth avoiding even when
        // the order is consistent.
        let mut packets: Vec<(Vec<u8>, u32)> = Vec::new();
        {
            let mut guard = match self.pcm.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };

            // Build an encoder for this geometry if we do not have
            // one. A stream that changes geometry without a START
            // is not something spice-server does, but the check is
            // what makes the encoder's fixed step and channel count
            // safe to rely on.
            if guard.as_ref().map(PcmOpusEncoder::geometry) != Some((sample_rate_hz, channels)) {
                match PcmOpusEncoder::new(sample_rate_hz, channels) {
                    Ok(encoder) => *guard = Some(encoder),
                    Err(e) => {
                        *guard = None;
                        warn_pcm_geometry(&e);
                        return;
                    }
                }
            }
            let Some(encoder) = guard.as_mut() else {
                return;
            };

            encoder.push(samples);
            while let Some(packet) = encoder.next_packet() {
                match packet {
                    Ok(packet) => packets.push(packet),
                    Err(e) => {
                        warn_once!(
                            "web-audio:pcm:encode",
                            "web audio: encoding the server's raw PCM to Opus failed, so this \
                             audio is not played: {}",
                            e
                        );
                        break;
                    }
                }
            }
        }

        for (packet, samples_in_packet) in packets {
            self.forward(packet, samples_in_packet);
        }
    }

    fn on_stop(&self) {
        self.reset_pcm_encoder();
    }
}

/// Warn once about a raw-PCM stream whose geometry cannot be
/// encoded. Separate keys, because the two cases call for
/// different reading: an unencodable channel count is a server
/// configuration we do not support, while an unencodable rate at
/// this point is almost always 0 Hz, which means `PLAYBACK_DATA`
/// arrived before any `PLAYBACK_START` the renderer accepted.
fn warn_pcm_geometry(error: &PcmOpusError) {
    match error {
        PcmOpusError::Channels(_) => warn_once!(
            "web-audio:pcm:channels",
            "web audio: the SPICE server sends raw PCM that cannot be encoded for the browser, \
             so it is not played: {}",
            error
        ),
        PcmOpusError::SampleRate(_) => warn_once!(
            "web-audio:pcm:rate",
            "web audio: the SPICE server sends raw PCM that cannot be encoded for the browser, \
             so it is not played: {} (0Hz means audio data arrived before a playable START)",
            error
        ),
        PcmOpusError::Init(_) | PcmOpusError::Encode(_) => warn_once!(
            "web-audio:pcm:encoder",
            "web audio: no Opus encoder for the server's raw PCM, so it is not played: {}",
            error
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forwards_opus_packet_when_sender_registered() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        sink.on_opus_packet(b"hello-opus", 960);

        let (bytes, samples) = next_packet(&mut rx).await.expect("packet should arrive");
        assert_eq!(bytes, b"hello-opus");
        assert_eq!(samples, 960);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drops_silently_when_no_sender_registered() {
        let (sink, _slot) = WebPlaybackSink::new();
        // No panic, no error, just a no-op.
        sink.on_opus_packet(b"orphan", 960);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drops_silently_when_sender_full() {
        let (sink, slot) = WebPlaybackSink::new();
        // Capacity 1 + an unconsumed message means the next
        // try_send fails Full; the sink must not panic.
        let (tx, _rx) = mpsc::channel::<(Vec<u8>, u32)>(1);
        tx.try_send((vec![0xaa], 960)).expect("first send");
        *slot.lock().unwrap() = Some(tx);

        // Second send hits Full and is dropped silently.
        sink.on_opus_packet(b"second", 960);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drops_silently_when_sender_closed() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);
        drop(rx); // receiver gone -> any send fails Closed.

        sink.on_opus_packet(b"posthumous", 960);
    }

    /// Wait briefly for a packet to reach the bridge.
    ///
    /// Bounded, because every regression these tests catch means no
    /// packet ever arrives: an unbounded `recv().await` would hang
    /// the run for its whole timeout instead of failing it, which is
    /// what four mutants did before this existed.
    async fn next_packet(rx: &mut mpsc::Receiver<(Vec<u8>, u32)>) -> Option<(Vec<u8>, u32)> {
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .ok()
            .flatten()
    }

    /// 20 ms of 48 kHz stereo PCM: the amount that makes exactly
    /// one Opus packet.
    fn one_frame_of_pcm() -> Vec<i16> {
        pcm_frames(960)
    }

    /// `frames` frames of 48 kHz stereo PCM, as a quiet sawtooth so
    /// the samples are not all equal (Opus encodes silence to a
    /// very short packet, which would still pass these tests but
    /// would prove less).
    fn pcm_frames(frames: usize) -> Vec<i16> {
        (0..frames)
            .flat_map(|i| {
                let v = ((i % 400) as i16 - 200) * 50;
                [v, v]
            })
            .collect()
    }

    fn format(sample_rate_hz: u32, channels: u8) -> PlaybackFormat {
        PlaybackFormat {
            mode: 1,
            sample_rate_hz,
            channels,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raw_pcm_reaches_the_bridge_as_opus() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        sink.on_start(format(48_000, 2));
        sink.on_pcm_samples(&one_frame_of_pcm(), 48_000, 2);

        let (bytes, samples) = next_packet(&mut rx)
            .await
            .expect("20 ms of raw PCM should arrive as one Opus packet");
        assert!(!bytes.is_empty(), "the packet should carry Opus bytes");
        assert_eq!(samples, 960, "20 ms at the Opus 48 kHz clock");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raw_pcm_is_resampled_from_the_server_rate() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        // 24 kHz: 480 source frames are 20 ms, so they make one
        // packet even though they are half of 960.
        sink.on_start(format(24_000, 2));
        sink.on_pcm_samples(&pcm_frames(600), 24_000, 2);

        let (_bytes, samples) = next_packet(&mut rx)
            .await
            .expect("one packet from 25 ms at 24 kHz");
        assert_eq!(samples, 960, "the packet's duration is in 48 kHz samples");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_partial_frame_waits_for_the_rest() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        sink.on_start(format(48_000, 2));
        sink.on_pcm_samples(&pcm_frames(500), 48_000, 2);
        assert!(
            rx.try_recv().is_err(),
            "500 frames is 10 ms; nothing should be sent yet"
        );

        sink.on_pcm_samples(&pcm_frames(460), 48_000, 2);
        assert!(
            rx.try_recv().is_ok(),
            "the second batch completes the first's 20 ms frame"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_discards_a_part_filled_frame() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        sink.on_start(format(48_000, 2));
        sink.on_pcm_samples(&pcm_frames(500), 48_000, 2);
        // A fresh START means a new stream: the 10 ms already held
        // belongs to the old one and must not be glued to the new
        // one's first samples.
        sink.on_start(format(48_000, 2));
        sink.on_pcm_samples(&pcm_frames(460), 48_000, 2);

        assert!(
            rx.try_recv().is_err(),
            "the samples from before the START should have been dropped, not completed"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_discards_a_part_filled_frame() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        sink.on_start(format(48_000, 2));
        sink.on_pcm_samples(&pcm_frames(500), 48_000, 2);
        sink.on_stop();
        sink.on_pcm_samples(&pcm_frames(460), 48_000, 2);

        assert!(
            rx.try_recv().is_err(),
            "the samples from before the STOP should have been dropped"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rate_change_starts_a_new_encoder() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        sink.on_pcm_samples(&pcm_frames(500), 48_000, 2);
        // Same stream, different geometry, no START between: the
        // held samples cannot be reinterpreted at the new rate.
        sink.on_pcm_samples(&pcm_frames(460), 24_000, 2);
        assert!(
            rx.try_recv().is_err(),
            "the 48 kHz samples must not be completed by 24 kHz ones"
        );

        sink.on_pcm_samples(&pcm_frames(500), 24_000, 2);
        assert!(
            rx.try_recv().is_ok(),
            "and the new geometry's own samples should encode"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn data_before_a_playable_start_is_dropped() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        // What a sink is handed when PLAYBACK_DATA arrives before
        // any START the renderer accepted: 0 channels at 0 Hz.
        sink.on_pcm_samples(&[0i16, 0i16], 0, 0);
        // And again, to exercise the path that has no encoder.
        sink.on_pcm_samples(&[0i16, 0i16], 0, 0);

        assert!(rx.try_recv().is_err(), "nothing should be sent");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_geometry_beyond_stereo_is_dropped() {
        let (sink, slot) = WebPlaybackSink::new();
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, u32)>(8);
        *slot.lock().unwrap() = Some(tx);

        // The renderer accepts a START up to 8 channels, and
        // libopus encodes at most 2.
        let samples: Vec<i16> = vec![0; 960 * 8];
        sink.on_start(format(48_000, 8));
        sink.on_pcm_samples(&samples, 48_000, 8);

        assert!(rx.try_recv().is_err(), "nothing should be sent");
    }

    #[test]
    fn pcm_without_a_viewer_does_not_panic() {
        // No bridge attached: the packets are encoded and dropped.
        let (sink, _slot) = WebPlaybackSink::new();
        sink.on_start(format(48_000, 2));
        sink.on_pcm_samples(&one_frame_of_pcm(), 48_000, 2);
        sink.on_pcm_samples(&one_frame_of_pcm(), 48_000, 2);
    }

    #[test]
    fn empty_pcm_is_a_no_op() {
        let (sink, _slot) = WebPlaybackSink::new();
        sink.on_pcm_samples(&[], 48_000, 2);
    }
}
