//! Opus encoding for SPICE servers that negotiated raw PCM.
//!
//! The bridge's audio track advertises `opus/48000/2`, and its
//! audio pump ([`crate::WebrtcBridge::spawn_audio_pump`]) takes
//! `(opus_packet, samples_in_packet)` tuples. A SPICE server that
//! negotiates Opus therefore needs no encoder: its packets are
//! forwarded verbatim. A server that negotiates raw PCM
//! (`SPICE_AUDIO_DATA_MODE_RAW`) delivers interleaved 16-bit
//! samples at a rate and channel count it chose, which have to be
//! converted before the browser can hear them.
//!
//! [`PcmOpusEncoder`] is that conversion, in the crate that owns
//! the pump's contract rather than in the caller: rate conversion
//! to 48 kHz, then one Opus packet per 20 ms frame.
//!
//! The rate conversion is linear interpolation between adjacent
//! source frames, which is what
//! `shakenfist-spice-renderer`'s playback channel already does for
//! the local audio device. That one is pull-based, driven by a
//! cpal callback asking for N frames; this one is push-based,
//! driven by whatever a `PLAYBACK_DATA` message happened to carry,
//! so the two do not share an implementation. The interpolation
//! itself is the same arithmetic.
//!
//! Everything the server chooses is treated as a value to check,
//! not a parameter to trust:
//!
//! * The channel count must be mono or stereo, the only layouts
//!   libopus encodes. A `PLAYBACK_START` is accepted by the
//!   renderer up to `PlaybackStart::MAX_CHANNELS` (8), so a count
//!   this cannot encode is refused here rather than handed to
//!   libopus.
//! * The sample rate must be in the renderer's playable range.
//!   Zero in particular reaches a sink when `PLAYBACK_DATA`
//!   arrives before any `PLAYBACK_START`, and would divide by
//!   zero.
//! * The backlog of source samples is capped, so a server that
//!   sends faster than the caller drains cannot grow it without
//!   bound.

use std::collections::VecDeque;
use std::fmt;

use crate::bridge::{AUDIO_OPUS_BUF_BYTES, AUDIO_SAMPLES_PER_FRAME, AUDIO_SAMPLE_RATE_HZ};

/// The fewest channels this can encode.
pub const MIN_CHANNELS: u8 = 1;

/// The most channels this can encode. libopus encodes mono and
/// stereo; a multistream encoder would be needed for more, and no
/// SPICE server in use sends more (spice-server sends 2).
pub const MAX_CHANNELS: u8 = 2;

/// The lowest source sample rate accepted, matching
/// `PlaybackStart::MIN_FREQUENCY` in `shakenfist-spice-protocol`:
/// a stream the renderer would refuse to play is not one worth
/// encoding.
pub const MIN_SAMPLE_RATE_HZ: u32 = 4_000;

/// The highest source sample rate accepted, matching
/// `PlaybackStart::MAX_FREQUENCY`.
pub const MAX_SAMPLE_RATE_HZ: u32 = 384_000;

/// Source frames held before the oldest are dropped: one second at
/// the source rate. The caller drains every packet it can after
/// each push, so in practice the backlog never exceeds the two
/// frames interpolation needs; this bounds the pathological case
/// where it does not.
const MAX_BACKLOG_SECONDS: u32 = 1;

/// Opus bitrate for a stereo stream. Desktop audio is mostly
/// music and notification sounds rather than speech, and 96 kbps
/// is transparent enough for both at 48 kHz while staying well
/// inside a 20 ms packet.
const STEREO_BITRATE_BPS: i32 = 96_000;

/// Opus bitrate for a mono stream, matching the synthetic audio
/// pump's choice.
const MONO_BITRATE_BPS: i32 = 64_000;

/// Why a PCM stream cannot be encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PcmOpusError {
    /// The stream's channel count is not one libopus encodes.
    Channels(u8),
    /// The stream's sample rate is outside the playable range, or
    /// zero because no `PLAYBACK_START` has been accepted.
    SampleRate(u32),
    /// libopus refused to construct an encoder for an otherwise
    /// acceptable geometry.
    Init(String),
    /// libopus refused to encode a correctly sized frame.
    Encode(String),
}

impl fmt::Display for PcmOpusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Channels(n) => write!(
                f,
                "{n} channels: only {MIN_CHANNELS} (mono) to {MAX_CHANNELS} (stereo) can be encoded"
            ),
            Self::SampleRate(hz) => write!(
                f,
                "{hz}Hz: only {MIN_SAMPLE_RATE_HZ}-{MAX_SAMPLE_RATE_HZ}Hz can be encoded"
            ),
            Self::Init(e) => write!(f, "Opus encoder init failed: {e}"),
            Self::Encode(e) => write!(f, "Opus encode failed: {e}"),
        }
    }
}

impl std::error::Error for PcmOpusError {}

/// Converts interleaved 16-bit PCM at a server-chosen geometry
/// into the 48 kHz Opus packets the bridge's audio pump takes.
///
/// One encoder serves one stream geometry: build it from a
/// `PLAYBACK_START`'s rate and channel count, and build a fresh
/// one when either changes, since both the resampler's step and
/// libopus's channel count are fixed at construction.
///
/// Usage is push-then-drain:
///
/// ```ignore
/// encoder.push(samples);
/// while let Some(packet) = encoder.next_packet() {
///     let (bytes, samples_in_packet) = packet?;
///     // hand to WebrtcBridge::spawn_audio_pump's sender
/// }
/// ```
pub struct PcmOpusEncoder {
    encoder: opus::Encoder,
    /// Channels in both the source and the encoded packets: 1 or 2.
    channels: usize,
    /// The source rate this encoder was built for.
    source_rate_hz: u32,
    /// Interleaved source samples the resampler has not consumed.
    source: VecDeque<i16>,
    /// Fractional read position within `source`, in source frames.
    pos: f64,
    /// Source frames consumed per 48 kHz output frame.
    step: f64,
    /// Resampled 48 kHz samples awaiting a full 20 ms frame.
    pending: Vec<i16>,
    /// Encoder output scratch, reused across packets.
    scratch: Vec<u8>,
    /// Source samples dropped because the backlog was full.
    dropped_samples: u64,
}

impl PcmOpusEncoder {
    /// Build an encoder for a stream of `channels` interleaved
    /// channels at `source_rate_hz`.
    ///
    /// # Errors
    ///
    /// [`PcmOpusError::Channels`] or [`PcmOpusError::SampleRate`]
    /// if the geometry is one this cannot encode, and
    /// [`PcmOpusError::Init`] if libopus refuses the encoder.
    pub fn new(source_rate_hz: u32, channels: u8) -> Result<Self, PcmOpusError> {
        let opus_channels = match channels {
            1 => opus::Channels::Mono,
            2 => opus::Channels::Stereo,
            n => return Err(PcmOpusError::Channels(n)),
        };
        if !(MIN_SAMPLE_RATE_HZ..=MAX_SAMPLE_RATE_HZ).contains(&source_rate_hz) {
            return Err(PcmOpusError::SampleRate(source_rate_hz));
        }

        let mut encoder = opus::Encoder::new(
            AUDIO_SAMPLE_RATE_HZ,
            opus_channels,
            opus::Application::Audio,
        )
        .map_err(|e| PcmOpusError::Init(e.to_string()))?;
        let bitrate = if channels == 2 {
            STEREO_BITRATE_BPS
        } else {
            MONO_BITRATE_BPS
        };
        encoder
            .set_bitrate(opus::Bitrate::Bits(bitrate))
            .map_err(|e| PcmOpusError::Init(e.to_string()))?;

        Ok(Self {
            encoder,
            channels: usize::from(channels),
            source_rate_hz,
            source: VecDeque::new(),
            pos: 0.0,
            // Source frames per output frame. At 48 kHz this is
            // exactly 1.0, so the interpolation below returns each
            // source sample unchanged rather than mixing two.
            step: f64::from(source_rate_hz) / f64::from(AUDIO_SAMPLE_RATE_HZ),
            pending: Vec::new(),
            scratch: vec![0u8; AUDIO_OPUS_BUF_BYTES],
            dropped_samples: 0,
        })
    }

    /// The source geometry this encoder was built for, as
    /// `(sample_rate_hz, channels)`. A caller holding one encoder
    /// across a session compares this with each batch's geometry
    /// to notice a stream it has to rebuild for.
    pub fn geometry(&self) -> (u32, u8) {
        // `channels` came from a u8 and is 1 or 2.
        (self.source_rate_hz, self.channels as u8)
    }

    /// How many source samples have been dropped because the
    /// backlog was full. Nonzero means the caller is not draining.
    pub fn dropped_samples(&self) -> u64 {
        self.dropped_samples
    }

    /// Accept one batch of interleaved source samples.
    ///
    /// A batch need not be a whole number of frames or of Opus
    /// packets: whatever cannot be used yet is carried to the next
    /// call.
    pub fn push(&mut self, samples: &[i16]) {
        self.source.extend(samples.iter().copied());
        let cap = self.backlog_cap();
        if self.source.len() > cap {
            let excess = self.source.len() - cap;
            // Drop whole frames, so the interleaving (and with it
            // which sample belongs to which channel) survives.
            let excess = excess.div_ceil(self.channels) * self.channels;
            let excess = excess.min(self.source.len());
            self.source.drain(..excess);
            self.dropped_samples = self.dropped_samples.saturating_add(excess as u64);
        }
    }

    /// Encode and return the next whole 20 ms packet, as
    /// `(packet_bytes, samples_in_packet)`, or `None` when fewer
    /// than 20 ms of audio have been pushed.
    ///
    /// `samples_in_packet` is the packet's duration in 48 kHz
    /// samples per channel (always [`AUDIO_SAMPLES_PER_FRAME`]),
    /// which is what the audio pump advances its RTP timestamp by.
    ///
    /// # Errors
    ///
    /// [`PcmOpusError::Encode`] if libopus refuses a frame. The
    /// frame is consumed either way, so a caller that logs and
    /// carries on resynchronises at the next one.
    pub fn next_packet(&mut self) -> Option<Result<(Vec<u8>, u32), PcmOpusError>> {
        let frame_samples = AUDIO_SAMPLES_PER_FRAME * self.channels;
        loop {
            self.fill_pending(frame_samples);
            if self.pending.len() < frame_samples {
                return None;
            }
            let frame: Vec<i16> = self.pending.drain(..frame_samples).collect();
            match self.encoder.encode(&frame, &mut self.scratch) {
                // A zero-length packet is libopus saying "nothing
                // to send for this frame" (DTX). We do not enable
                // DTX, so this should not happen; if it does, the
                // frame is simply not sent and the next one is
                // tried.
                Ok(0) => continue,
                Ok(n) => {
                    let packet = self.scratch[..n].to_vec();
                    return Some(Ok((packet, AUDIO_SAMPLES_PER_FRAME as u32)));
                }
                Err(e) => return Some(Err(PcmOpusError::Encode(e.to_string()))),
            }
        }
    }

    /// Resample up to `out_frames` output frames and return them,
    /// leaving them buffered.
    ///
    /// The resampling is otherwise observable only through a lossy
    /// codec, which cannot tell linear interpolation from picking
    /// the nearest earlier sample. Tests need to see the samples
    /// themselves.
    #[cfg(test)]
    fn resample_for_tests(&mut self, out_frames: usize) -> Vec<i16> {
        self.fill_pending(out_frames * self.channels);
        self.pending.clone()
    }

    /// Source samples held before the oldest are dropped.
    fn backlog_cap(&self) -> usize {
        (self.source_rate_hz as usize)
            .saturating_mul(self.channels)
            .saturating_mul(MAX_BACKLOG_SECONDS as usize)
    }

    /// Resample from `source` into `pending` until there is a whole
    /// output frame, or until fewer than the two source frames
    /// interpolation needs remain.
    fn fill_pending(&mut self, frame_samples: usize) {
        let ch = self.channels;
        while self.pending.len() < frame_samples {
            let idx = self.pos as usize;
            let frac = self.pos - idx as f64;
            // Interpolating the frame at `pos` reads the frames at
            // `idx` and `idx + 1`, except when `pos` lands exactly
            // on a source frame -- which is every frame at 48 kHz,
            // where the step is exactly 1.0. Reading the second
            // frame anyway would hold every packet back until the
            // sample after it arrived, and multiply it by zero.
            let frames_needed = if frac == 0.0 { idx + 1 } else { idx + 2 };
            if frames_needed.saturating_mul(ch) > self.source.len() {
                return;
            }
            for c in 0..ch {
                let a = f64::from(self.source[idx * ch + c]);
                let value = if frac == 0.0 {
                    a
                } else {
                    let b = f64::from(self.source[(idx + 1) * ch + c]);
                    a + (b - a) * frac
                };
                self.pending.push(value as i16);
            }

            // Advance, and consume the source frames now behind us.
            self.pos += self.step;
            let consumed_frames = self.pos as usize;
            for _ in 0..consumed_frames * ch {
                self.source.pop_front();
            }
            self.pos -= consumed_frames as f64;
        }
    }
}

impl fmt::Debug for PcmOpusEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PcmOpusEncoder")
            .field("source_rate_hz", &self.source_rate_hz)
            .field("channels", &self.channels)
            .field("backlog_samples", &self.source.len())
            .field("pending_samples", &self.pending.len())
            .field("dropped_samples", &self.dropped_samples)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One 20 ms frame of interleaved samples at `rate_hz`, as a
    /// `440 Hz` sine at half scale: the frame count a caller would
    /// have to push to get exactly one packet out.
    fn sine_frames(rate_hz: u32, channels: usize, frames: usize, phase: usize) -> Vec<i16> {
        let mut out = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let t = (phase + i) as f64 / f64::from(rate_hz);
            let v = (2.0 * std::f64::consts::PI * 440.0 * t).sin() * (f64::from(i16::MAX) * 0.5);
            for _ in 0..channels {
                out.push(v as i16);
            }
        }
        out
    }

    /// Root mean square of interleaved samples, as a rough measure
    /// of "is this audible, and at roughly the right level".
    fn rms(samples: &[i16]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum / samples.len() as f64).sqrt()
    }

    #[test]
    fn encoder_is_send_so_a_sink_can_hold_it() {
        fn assert_send<T: Send>() {}
        assert_send::<PcmOpusEncoder>();
    }

    #[test]
    fn accepts_mono_and_stereo_and_reports_its_geometry() {
        let mono = PcmOpusEncoder::new(44_100, 1).expect("mono at 44.1 kHz");
        assert_eq!(mono.geometry(), (44_100, 1));
        let stereo = PcmOpusEncoder::new(48_000, 2).expect("stereo at 48 kHz");
        assert_eq!(stereo.geometry(), (48_000, 2));
    }

    #[test]
    fn refuses_a_channel_count_libopus_cannot_encode() {
        // A PLAYBACK_START is accepted by the renderer up to 8
        // channels, so these are geometries a sink really sees.
        assert_eq!(
            PcmOpusEncoder::new(48_000, 8).err(),
            Some(PcmOpusError::Channels(8))
        );
        assert_eq!(
            PcmOpusEncoder::new(48_000, 3).err(),
            Some(PcmOpusError::Channels(3))
        );
        // Zero channels is what a sink is handed when PLAYBACK_DATA
        // arrives before any accepted PLAYBACK_START.
        assert_eq!(
            PcmOpusEncoder::new(48_000, 0).err(),
            Some(PcmOpusError::Channels(0))
        );
    }

    #[test]
    fn refuses_a_sample_rate_outside_the_playable_range() {
        // Zero would divide by zero in the resampler's step.
        assert_eq!(
            PcmOpusEncoder::new(0, 2).err(),
            Some(PcmOpusError::SampleRate(0))
        );
        assert_eq!(
            PcmOpusEncoder::new(MIN_SAMPLE_RATE_HZ - 1, 2).err(),
            Some(PcmOpusError::SampleRate(MIN_SAMPLE_RATE_HZ - 1))
        );
        assert_eq!(
            PcmOpusEncoder::new(MAX_SAMPLE_RATE_HZ + 1, 2).err(),
            Some(PcmOpusError::SampleRate(MAX_SAMPLE_RATE_HZ + 1))
        );
        assert!(PcmOpusEncoder::new(MIN_SAMPLE_RATE_HZ, 1).is_ok());
        assert!(PcmOpusEncoder::new(MAX_SAMPLE_RATE_HZ, 1).is_ok());
    }

    #[test]
    fn nothing_comes_out_of_an_empty_encoder() {
        let mut enc = PcmOpusEncoder::new(48_000, 2).expect("encoder");
        assert!(enc.next_packet().is_none());
        enc.push(&[]);
        assert!(enc.next_packet().is_none());
    }

    #[test]
    fn one_packet_per_twenty_milliseconds_at_the_opus_rate() {
        let mut enc = PcmOpusEncoder::new(48_000, 2).expect("encoder");
        // Exactly 20 ms of 48 kHz stereo: 960 frames.
        enc.push(&sine_frames(48_000, 2, AUDIO_SAMPLES_PER_FRAME, 0));

        let (packet, samples) = enc
            .next_packet()
            .expect("20 ms in should be one packet out")
            .expect("encode");
        assert!(!packet.is_empty(), "a packet of audio should have bytes");
        assert_eq!(
            samples, AUDIO_SAMPLES_PER_FRAME as u32,
            "the pump advances its RTP timestamp by this, so it must be the 48 kHz duration"
        );
        assert!(
            enc.next_packet().is_none(),
            "20 ms in should be exactly one packet out, not more"
        );
    }

    #[test]
    fn three_frames_in_three_packets_out() {
        let mut enc = PcmOpusEncoder::new(48_000, 2).expect("encoder");
        enc.push(&sine_frames(48_000, 2, AUDIO_SAMPLES_PER_FRAME * 3, 0));
        let mut packets = 0;
        while let Some(packet) = enc.next_packet() {
            packet.expect("encode");
            packets += 1;
        }
        assert_eq!(packets, 3);
    }

    #[test]
    fn a_partial_frame_is_carried_to_the_next_batch() {
        let mut enc = PcmOpusEncoder::new(48_000, 2).expect("encoder");
        // One frame short of 20 ms, in two uneven batches: neither
        // is a whole number of Opus frames, which is how
        // PLAYBACK_DATA arrives.
        enc.push(&sine_frames(48_000, 2, 500, 0));
        assert!(enc.next_packet().is_none(), "500 frames is not yet 20 ms");
        enc.push(&sine_frames(48_000, 2, 459, 500));
        assert!(enc.next_packet().is_none(), "959 frames is not yet 20 ms");

        enc.push(&sine_frames(48_000, 2, 1, 959));
        assert!(
            enc.next_packet().is_some(),
            "the 960th frame completes the packet the first two batches started"
        );
    }

    #[test]
    fn a_lower_rate_needs_proportionally_fewer_source_frames() {
        // 24 kHz is half the Opus rate, so one 20 ms packet is
        // built from about 480 source frames rather than 960.
        let mut enc = PcmOpusEncoder::new(24_000, 2).expect("encoder");
        enc.push(&sine_frames(24_000, 2, 100, 0));
        assert!(
            enc.next_packet().is_none(),
            "100 source frames is about 4 ms, not a packet"
        );

        enc.push(&sine_frames(24_000, 2, 400, 100));
        assert!(
            enc.next_packet().is_some(),
            "500 source frames at 24 kHz is more than one 20 ms packet"
        );
        assert!(
            enc.next_packet().is_none(),
            "and not two: 500 frames at 24 kHz is about 21 ms"
        );
    }

    #[test]
    fn a_higher_rate_needs_proportionally_more_source_frames() {
        // 96 kHz is twice the Opus rate: 1 920 source frames per
        // packet.
        let mut enc = PcmOpusEncoder::new(96_000, 1).expect("encoder");
        enc.push(&sine_frames(96_000, 1, 1_000, 0));
        assert!(
            enc.next_packet().is_none(),
            "1 000 source frames at 96 kHz is about 10 ms"
        );
        enc.push(&sine_frames(96_000, 1, 1_000, 1_000));
        assert!(
            enc.next_packet().is_some(),
            "2 000 source frames at 96 kHz is more than one 20 ms packet"
        );
    }

    #[test]
    fn resampled_audio_decodes_back_to_audible_samples() {
        // The whole point of the conversion: a 44.1 kHz stream (the
        // rate the issue's "other servers" send) comes back out of
        // a browser-side Opus decoder as 48 kHz audio at roughly
        // the level it went in at, not as silence.
        let source_rate = 44_100;
        let channels = 2;
        let mut enc = PcmOpusEncoder::new(source_rate, channels as u8).expect("encoder");

        // Four packets' worth, so the measurement can skip the
        // first: libopus has an encoder delay of about 6.5 ms, so
        // the first frame out is partly silence regardless of what
        // went in.
        let frames_per_packet = AUDIO_SAMPLES_PER_FRAME * source_rate as usize / 48_000;
        let input = sine_frames(source_rate, channels, frames_per_packet * 4 + 8, 0);
        let input_rms = rms(&input);
        enc.push(&input);

        let mut decoder =
            opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Stereo).expect("decoder");
        let mut decoded_packets = 0;
        let mut later_rms = Vec::new();
        while let Some(packet) = enc.next_packet() {
            let (bytes, samples) = packet.expect("encode");
            assert_eq!(samples, AUDIO_SAMPLES_PER_FRAME as u32);
            let mut pcm = vec![0i16; AUDIO_SAMPLES_PER_FRAME * channels];
            let frames = decoder.decode(&bytes, &mut pcm, false).expect("decode");
            assert_eq!(
                frames, AUDIO_SAMPLES_PER_FRAME,
                "a packet should decode to the 20 ms the pump timestamps it as"
            );
            decoded_packets += 1;
            if decoded_packets > 1 {
                later_rms.push(rms(&pcm));
            }
        }

        assert_eq!(decoded_packets, 4, "four packets in, four packets out");
        for (i, measured) in later_rms.iter().enumerate() {
            assert!(
                *measured > input_rms * 0.5 && *measured < input_rms * 1.5,
                "packet {} decoded to RMS {:.0}, which is not within half a stop of the \
                 input's {:.0}",
                i + 2,
                measured,
                input_rms
            );
        }
    }

    #[test]
    fn mono_round_trips_as_mono() {
        let mut enc = PcmOpusEncoder::new(48_000, 1).expect("encoder");
        enc.push(&sine_frames(48_000, 1, AUDIO_SAMPLES_PER_FRAME * 2, 0));
        let (bytes, _) = enc.next_packet().expect("a packet").expect("encode");

        let mut decoder =
            opus::Decoder::new(AUDIO_SAMPLE_RATE_HZ, opus::Channels::Mono).expect("decoder");
        let mut pcm = vec![0i16; AUDIO_SAMPLES_PER_FRAME];
        let frames = decoder.decode(&bytes, &mut pcm, false).expect("decode");
        assert_eq!(frames, AUDIO_SAMPLES_PER_FRAME);
    }

    #[test]
    fn a_resampled_frame_is_interpolated_between_its_neighbours() {
        // 24 kHz mono: one source frame per two output frames, so
        // every second output frame falls halfway between two
        // source samples and is their mean. Picking the nearer
        // earlier sample instead would repeat each input twice.
        let mut enc = PcmOpusEncoder::new(24_000, 1).expect("encoder");
        enc.push(&[0, 1_000, 2_000, 3_000]);
        assert_eq!(
            enc.resample_for_tests(6),
            vec![0, 500, 1_000, 1_500, 2_000, 2_500]
        );
    }

    #[test]
    fn the_backlog_is_capped_when_nothing_drains_it() {
        let mut enc = PcmOpusEncoder::new(48_000, 2).expect("encoder");
        assert_eq!(enc.dropped_samples(), 0);
        // Three seconds pushed without a single next_packet call.
        for second in 0..3 {
            enc.push(&sine_frames(48_000, 2, 48_000, second * 48_000));
        }
        assert!(
            enc.dropped_samples() >= 48_000 * 2,
            "a second's worth of cap means two of three seconds are dropped, got {}",
            enc.dropped_samples()
        );
        // A batch that is not a whole number of frames -- which
        // the wire format does not forbid -- still has to leave the
        // backlog frame-aligned: dropping an odd number of samples
        // would swap the channels of every later frame.
        let before = enc.dropped_samples();
        enc.push(&[0i16]);
        let dropped_now = enc.dropped_samples() - before;
        assert!(dropped_now > 0, "the backlog was already full");
        assert_eq!(
            dropped_now % 2,
            0,
            "dropped {dropped_now} samples from a stereo backlog"
        );
        // And it still works afterwards.
        assert!(enc.next_packet().is_some());
    }

    #[test]
    fn errors_say_what_was_refused() {
        assert_eq!(
            PcmOpusError::Channels(8).to_string(),
            "8 channels: only 1 (mono) to 2 (stereo) can be encoded"
        );
        assert_eq!(
            PcmOpusError::SampleRate(0).to_string(),
            "0Hz: only 4000-384000Hz can be encoded"
        );
    }
}
