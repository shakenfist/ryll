//! Turning a congestion controller's estimate into an encoder target.
//!
//! The bridge has always asked browsers for transport-wide congestion
//! control feedback — `configure_twcc_receiver_only`, which
//! `register_default_interceptors` calls, registers `transport-cc` on
//! the media engine and the TWCC header extension, so every answer
//! has carried both. Nothing stamped the extension on departing
//! packets and nothing read the feedback that came back, so the
//! encoder ran open-loop: on a constrained path it kept aiming at the
//! target it derived from the surface, and the browser saw loss
//! rather than a softer picture (#550).
//!
//! What closes the loop:
//!
//! * `Slot::TwccSender` stamps each departing RTP packet with the
//!   transport-wide sequence number the browser reports against.
//! * `Slot::CongestionControl` keeps the send history, ingests the
//!   returning feedback, and drives a [`Gcc`] estimator.
//! * [`ReportingEstimator`] wraps that estimator and offers each new
//!   estimate to the encoder as [`EncoderControl::SetTargetBitrate`].
//!
//! **No pacer.** `configure_congestion_control` would install one at
//! `Slot::Pacer`, releasing packets at the estimated rate. This
//! deliberately does not: a pacer answers congestion by holding
//! packets, which buys a queue of its own making, and the thing on
//! the far end of this link is a desktop a person is typing at. The
//! answer here is for the encoder to produce fewer bytes, not for the
//! transport to release the same bytes later. Without a pacer the
//! send history's departure instant is the moment the packet left
//! anyway, which is the property the slot contract asks of it.
//!
//! The estimate is read where it is produced rather than sniffed off
//! `Attribute::TargetBitrateChanged` going past on the read leg: the
//! estimator is ours, we hand it to the chain, and wrapping it is
//! both less code and exact.

use std::time::Instant;

use rtc::interceptor::{
    BandwidthEstimator, CongestionControlBuilder, EstimatorStats, Gcc, PacketReport, Slot,
    TwccSenderBuilder,
};
use shakenfist_spice_renderer::EncoderControl;
use tokio::sync::mpsc;
use webrtc::peer_connection::Registry;

/// What audio and packet overhead are assumed to take out of the
/// transport estimate, in bits a second.
///
/// The estimate covers everything this endpoint puts on the wire, and
/// the video track is not alone there: one Opus track at 48 kHz
/// stereo, the RTCP this endpoint generates, and the RTP and UDP
/// headers on every packet. 128 kbit/s is a deliberately generous
/// round number rather than a measurement — it is cheaper to leave a
/// little of a constrained path unused than to hand video a budget
/// the link cannot honour, which is the failure this whole loop
/// exists to avoid.
const NON_VIDEO_ALLOWANCE_BPS: f64 = 128_000.0;

/// How far an estimate has to move before the encoder is told, as a
/// fraction of what it was last told.
///
/// A delay-based estimator's target moves continuously. Forwarding
/// every movement would re-budget openh264 several times a second for
/// changes a viewer cannot see, so a change is only passed on once it
/// is worth the re-budget. 15% is about a quarter of a QP step's
/// worth of bitrate at these rates.
const MATERIAL_CHANGE: f64 = 0.15;

/// The floor an offer is held to, in bits a second.
///
/// Below this the picture is unreadable whatever the encoder does,
/// and the useful answer is a smaller surface rather than a smaller
/// bitrate. Offering less would spend the remaining link on frames
/// nobody can read.
const FLOOR_BPS: f64 = 200_000.0;

/// Where the estimator starts, in bits a second.
///
/// High on purpose: 20 Mbit/s is the ceiling the encoder's own
/// derived target is clamped to (`target_bitrate_bps` in
/// `shakenfist-spice-compression`), and this is that plus the
/// [`NON_VIDEO_ALLOWANCE_BPS`] an offer takes off the top, so an
/// estimate at or above it offers video the whole clamp and cannot
/// move the encoder: a connection on a fat path behaves exactly as it
/// did before this loop existed. Starting at a conservative rate
/// instead — GCC's own 300 kbit/s default — would throttle every
/// session on a LAN for the first few seconds while the estimator
/// ramped up to a limit that was never there.
const INITIAL_ESTIMATE_BPS: f64 = 20_000_000.0 + NON_VIDEO_ALLOWANCE_BPS;

/// GCC's floor for its own target. Deliberately below [`FLOOR_BPS`]:
/// the estimator should be free to say how bad the path really is,
/// and the clamping to something worth encoding at belongs in one
/// place, on the way out.
const ESTIMATOR_FLOOR_BPS: f64 = 100_000.0;

/// GCC's ceiling for its own target: where it starts, since nothing
/// above that can change the encoder.
const ESTIMATOR_CEILING_BPS: f64 = INITIAL_ESTIMATE_BPS;

/// Add send-side congestion control to `registry`, reporting its
/// estimate to the encoder behind `encoder_control`.
///
/// Two interceptors, and no third: `Slot::TwccSender` to number
/// departing packets, `Slot::CongestionControl` to keep their history
/// and drive the estimator, and deliberately no `Slot::Pacer` — see
/// this module's header for why a remote desktop would rather shrink
/// its picture than queue its packets.
///
/// `register_default_interceptors` must have run on the media engine
/// first: it registers the `transport-cc` feedback type and the TWCC
/// header extension, which is what makes a browser send the reports
/// these interceptors read.
pub(crate) fn configure_send_side_estimate(
    registry: Registry,
    encoder_control: mpsc::Sender<EncoderControl>,
) -> Registry {
    let estimator = ReportingEstimator::new(
        Gcc::new(
            INITIAL_ESTIMATE_BPS,
            ESTIMATOR_FLOOR_BPS,
            ESTIMATOR_CEILING_BPS,
        ),
        VideoBitrateOffers::new(encoder_control),
    );
    registry
        .with(Slot::TwccSender, TwccSenderBuilder::new().build())
        .with(
            Slot::CongestionControl,
            CongestionControlBuilder::new(estimator).build(),
        )
}

/// Offers an estimate to the encoder, when it is worth offering.
///
/// Separate from [`ReportingEstimator`] so the budgeting and the
/// hysteresis can be tested without an estimator or a chain.
pub(crate) struct VideoBitrateOffers {
    control: mpsc::Sender<EncoderControl>,
    /// The last value sent, so a change can be measured against what
    /// the encoder was actually told rather than against the previous
    /// estimate.
    last_offered_bps: Option<u32>,
    /// Count of offers dropped because the control channel was full.
    dropped: u64,
}

impl VideoBitrateOffers {
    /// Offers on `control`, with nothing offered yet.
    pub(crate) fn new(control: mpsc::Sender<EncoderControl>) -> Self {
        Self {
            control,
            last_offered_bps: None,
            dropped: 0,
        }
    }

    /// What video alone should aim at, given a transport estimate of
    /// `transport_bps` bits a second.
    ///
    /// Returns `None` for an estimate that is not a number, so a
    /// broken estimator cannot be mistaken for a reading of zero.
    fn video_budget_bps(transport_bps: f64) -> Option<u32> {
        if !transport_bps.is_finite() || transport_bps <= 0.0 {
            return None;
        }
        let video = (transport_bps - NON_VIDEO_ALLOWANCE_BPS).max(FLOOR_BPS);
        Some(video.min(f64::from(u32::MAX)) as u32)
    }

    /// Whether `candidate` is far enough from the last offer to be
    /// worth sending.
    fn worth_offering(&self, candidate: u32) -> bool {
        match self.last_offered_bps {
            None => true,
            Some(last) => {
                let moved = f64::from(candidate.abs_diff(last));
                moved >= f64::from(last) * MATERIAL_CHANGE
            }
        }
    }

    /// Offer `transport_bps` to the encoder, if it is a material
    /// change on what the encoder was last told.
    ///
    /// Returns what was offered, for tests and for the caller's
    /// logging; `None` when nothing was sent.
    pub(crate) fn offer(&mut self, transport_bps: f64) -> Option<u32> {
        let candidate = Self::video_budget_bps(transport_bps)?;
        if !self.worth_offering(candidate) {
            return None;
        }

        // `try_send`, not `send().await`: this runs inside the
        // interceptor chain, which is sans-IO and cannot await. An
        // offer is also the most droppable message in this crate —
        // another one follows on the next feedback report — so a full
        // channel is counted rather than waited on.
        match self
            .control
            .try_send(EncoderControl::SetTargetBitrate(candidate))
        {
            Ok(()) => {
                self.last_offered_bps = Some(candidate);
                Some(candidate)
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped = self.dropped.saturating_add(1);
                tracing::debug!(
                    dropped = self.dropped,
                    "webrtc: encoder control full, dropped a bitrate offer of {} bit/s",
                    candidate
                );
                None
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                // The encoder has gone. Nothing to do and nothing to
                // say repeatedly: this fires on every report for the
                // rest of the connection.
                None
            }
        }
    }
}

/// A [`BandwidthEstimator`] that offers `inner`'s estimate to the
/// encoder as well as to the chain.
///
/// Every trait method delegates. The estimate is read after
/// `on_reports` and after `handle_timeout`, which are the two places
/// the chain itself reads it, so an offer is made exactly when the
/// chain would have noticed a change.
///
/// Nothing is offered until a report has arrived. Before that the
/// estimator's value is [`INITIAL_ESTIMATE_BPS`], a constant chosen
/// so the encoder is left alone — offering it would be passing a
/// starting assumption off as a measurement of the path, and it would
/// also mean a viewer whose feedback never arrives looked exactly
/// like one whose path is wide open.
pub(crate) struct ReportingEstimator<E: BandwidthEstimator> {
    inner: E,
    offers: VideoBitrateOffers,
    /// Whether the remote has reported on anything yet.
    reported: bool,
}

impl<E: BandwidthEstimator> ReportingEstimator<E> {
    /// Wrap `inner`, offering its estimates through `offers`.
    pub(crate) fn new(inner: E, offers: VideoBitrateOffers) -> Self {
        Self {
            inner,
            offers,
            reported: false,
        }
    }

    /// Offer the current estimate, if the remote has reported.
    fn offer_if_measured(&mut self) {
        if self.reported {
            self.offers.offer(self.inner.target_bitrate());
        }
    }
}

impl<E: BandwidthEstimator> BandwidthEstimator for ReportingEstimator<E> {
    fn on_reports(&mut self, now: Instant, reports: &[PacketReport]) {
        self.inner.on_reports(now, reports);
        // `on_reports` may be called with an empty slice, which the
        // trait documents as "no news" — and no news is not a
        // measurement.
        if !reports.is_empty() {
            self.reported = true;
        }
        self.offer_if_measured();
    }

    fn target_bitrate(&self) -> f64 {
        self.inner.target_bitrate()
    }

    fn handle_timeout(&mut self, now: Instant) {
        self.inner.handle_timeout(now);
        self.offer_if_measured();
    }

    fn poll_timeout(&self) -> Option<Instant> {
        self.inner.poll_timeout()
    }

    fn stats(&self) -> EstimatorStats {
        self.inner.stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A channel wide enough that nothing is dropped for being full.
    fn offers() -> (VideoBitrateOffers, mpsc::Receiver<EncoderControl>) {
        let (tx, rx) = mpsc::channel(16);
        (VideoBitrateOffers::new(tx), rx)
    }

    fn offered(rx: &mut mpsc::Receiver<EncoderControl>) -> Vec<u32> {
        let mut seen = Vec::new();
        while let Ok(message) = rx.try_recv() {
            if let EncoderControl::SetTargetBitrate(bps) = message {
                seen.push(bps);
            }
        }
        seen
    }

    #[tokio::test]
    async fn the_audio_allowance_comes_off_the_top() {
        let (mut offers, mut rx) = offers();
        offers.offer(5_000_000.0);
        assert_eq!(
            offered(&mut rx),
            vec![5_000_000 - 128_000],
            "video is not alone on the link; the allowance is what keeps the \
             budget honourable"
        );
    }

    #[tokio::test]
    async fn an_estimate_at_the_ceiling_offers_video_the_whole_clamp() {
        // The ceiling is where the estimator starts and the most it
        // will say, so a perfect path reports it. Offering less than
        // the encoder's own 20 Mbit/s clamp would lower the largest
        // surfaces on a LAN, where nothing should change.
        let (mut offers, mut rx) = offers();
        offers.offer(ESTIMATOR_CEILING_BPS);
        assert_eq!(offered(&mut rx), vec![20_000_000]);
    }

    #[tokio::test]
    async fn a_small_movement_is_not_passed_on() {
        let (mut offers, mut rx) = offers();
        offers.offer(5_000_000.0);
        let first = offered(&mut rx);
        assert_eq!(first.len(), 1);

        // 5% down: real, and not worth re-budgeting openh264 for.
        offers.offer(4_750_000.0);
        assert!(
            offered(&mut rx).is_empty(),
            "a movement inside the hysteresis band must not reach the encoder"
        );
    }

    #[tokio::test]
    async fn a_material_drop_is_passed_on() {
        let (mut offers, mut rx) = offers();
        offers.offer(5_000_000.0);
        let _ = offered(&mut rx);

        offers.offer(2_000_000.0);
        assert_eq!(offered(&mut rx), vec![2_000_000 - 128_000]);
    }

    #[tokio::test]
    async fn a_material_rise_is_passed_on_too() {
        // The loop has to be able to give the bitrate back: a path
        // that recovered and is never told so leaves the viewer on
        // the throttled picture for the rest of the session.
        let (mut offers, mut rx) = offers();
        offers.offer(1_000_000.0);
        let _ = offered(&mut rx);

        offers.offer(8_000_000.0);
        assert_eq!(offered(&mut rx), vec![8_000_000 - 128_000]);
    }

    #[tokio::test]
    async fn an_unreadably_small_estimate_is_floored() {
        let (mut offers, mut rx) = offers();
        offers.offer(50_000.0);
        assert_eq!(
            offered(&mut rx),
            vec![200_000],
            "below the floor the answer is a smaller surface, not a smaller bitrate"
        );
    }

    #[tokio::test]
    async fn a_nonsense_estimate_offers_nothing() {
        let (mut offers, mut rx) = offers();
        offers.offer(f64::NAN);
        offers.offer(f64::INFINITY);
        offers.offer(0.0);
        offers.offer(-1.0);
        assert!(
            offered(&mut rx).is_empty(),
            "a broken estimator must not be read as a measurement of zero"
        );
        assert_eq!(offers.last_offered_bps, None);
    }

    /// An estimator with a fixed target, so the wrapper's gate can be
    /// tested without GCC's dynamics in the way.
    struct FixedEstimate(f64);

    impl BandwidthEstimator for FixedEstimate {
        fn on_reports(&mut self, _now: Instant, _reports: &[PacketReport]) {}

        fn target_bitrate(&self) -> f64 {
            self.0
        }
    }

    /// One arrived packet. The wrapper only looks at whether the
    /// slice is empty, so the values are arbitrary.
    fn a_report() -> PacketReport {
        PacketReport {
            ssrc: 1,
            id: 1,
            rtp_sequence_number: 1,
            is_twcc: true,
            twcc_sequence_number: 1,
            size: 1_200,
            arrived: true,
            departure: Instant::now(),
            arrival: Some(std::time::Duration::from_millis(1)),
            ecn: rtc::rtcp::transport_feedbacks::cc_feedback_report::Ecn::NotEct,
        }
    }

    #[tokio::test]
    async fn nothing_is_offered_before_the_remote_reports() {
        let (offers, mut rx) = offers();
        let mut estimator = ReportingEstimator::new(FixedEstimate(4_000_000.0), offers);

        estimator.handle_timeout(Instant::now());
        estimator.on_reports(Instant::now(), &[]);

        assert!(
            offered(&mut rx).is_empty(),
            "a starting constant is not a measurement of the path, and a viewer              whose feedback never arrives must not look like one with a wide path"
        );
    }

    #[tokio::test]
    async fn a_report_opens_the_gate_for_good() {
        let (offers, mut rx) = offers();
        let mut estimator = ReportingEstimator::new(FixedEstimate(4_000_000.0), offers);

        estimator.on_reports(Instant::now(), &[a_report()]);
        assert_eq!(offered(&mut rx), vec![4_000_000 - 128_000]);

        // A later timeout with no new report still offers: the
        // estimator's value can move on a timeout alone, and holding
        // the encoder high through that would be the open loop again.
        estimator.handle_timeout(Instant::now());
        assert!(
            offered(&mut rx).is_empty(),
            "the value did not move, so the hysteresis holds it back"
        );
    }

    #[tokio::test]
    async fn a_timeout_offers_a_moved_estimate() {
        // GCC's target moves on a timeout as well as on a report: a
        // silence where feedback was expected is itself information,
        // and an encoder not told about it stays high on a path that
        // has already stopped carrying it.
        let (offers, mut rx) = offers();
        let mut estimator = ReportingEstimator::new(FixedEstimate(4_000_000.0), offers);
        estimator.on_reports(Instant::now(), &[a_report()]);
        let _ = offered(&mut rx);

        estimator.inner.0 = 1_000_000.0;
        estimator.handle_timeout(Instant::now());
        assert_eq!(offered(&mut rx), vec![1_000_000 - 128_000]);
    }

    #[tokio::test]
    async fn a_full_channel_drops_the_offer_rather_than_remembering_it() {
        // The dropped offer must not be recorded as what the encoder
        // was told: the next report would then be measured against a
        // value the encoder never received, and a path that stayed
        // down would stop being mentioned.
        let (tx, mut rx) = mpsc::channel(1);
        let mut offers = VideoBitrateOffers::new(tx);
        assert!(offers.offer(8_000_000.0).is_some());
        assert!(
            offers.offer(1_000_000.0).is_none(),
            "the channel holds one message, so the second offer cannot fit"
        );
        assert_eq!(offers.last_offered_bps, Some(8_000_000 - 128_000));
        assert_eq!(offers.dropped, 1);
        assert_eq!(offered(&mut rx), vec![8_000_000 - 128_000]);
    }
}
