//! The inbound RTCP only the application can answer.
//!
//! Most of the RTCP a browser sends back is for the interceptors: a
//! receiver report feeds the sender statistics, a NACK is answered
//! from the responder's own buffer, transport-wide feedback drives the
//! bandwidth estimate. None of it reaches this crate, and none of it
//! needs to.
//!
//! A keyframe request is the exception. A viewer that has lost the
//! IDR — a dropped packet the NACK could not recover, a tab that was
//! backgrounded, a decoder that was reset — asks for a new one with
//! RTCP, and the only thing that can produce one is the encoder this
//! bridge feeds. `configure_nack` registers `nack pli` as video
//! feedback on the media engine, so every answer ryll sends has
//! advertised PLI since the 0.21 port; nothing read it, so a viewer's
//! only recovery was to reconnect (#789).
//!
//! Inbound RTCP stops at the end of the interceptor chain unless
//! something on the chain vouches for a packet, which is what
//! [`KeyframeRequestForwarder`] is for: it marks the keyframe
//! requests with [`Attribute::DeliverToApplication`] so they reach
//! [`webrtc::media_stream::track_local::TrackLocalEvent::OnRtcpPacket`],
//! and drops everything else. Modelled on upstream's
//! `rtcp-processing` example, which is the documented way to reach
//! that event.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use rtc::interceptor::{Attribute, Interceptor, Packet, Slot, StreamInfo, TaggedPacket};
use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::sansio::Protocol;
use rtc::shared::error::Error;
use webrtc::peer_connection::Registry;

/// Where [`KeyframeRequestForwarder`] sits in the interceptor chain,
/// as a distance from the wire.
///
/// Application-most: past `Slot::JitterBuffer` (13_000), the highest
/// slot the interceptor crate names, so every interceptor that reads
/// inbound RTCP has already seen the whole of it before this one
/// narrows it down. Nothing else pins the position — this forwarder
/// observes and marks, and emits no packet of its own, so it is
/// subject to none of the ordering rules on `Slot` that apply to a
/// generator or an arrival recorder.
pub(crate) const KEYFRAME_FORWARDER_SLOT: usize = 14_000;

/// Put the keyframe-request forwarder on `registry`.
///
/// Inbound RTCP stops at the end of the chain unless something on the
/// chain vouches for a packet, so without this the keyframe requests
/// the answer advertises never reach the application — see this
/// module's header.
pub(crate) fn configure_keyframe_forwarding(registry: Registry) -> Registry {
    registry.with(
        Slot::from(KEYFRAME_FORWARDER_SLOT),
        KeyframeRequestForwarder::new(),
    )
}

/// Passes inbound keyframe requests to the application and drops
/// every other inbound RTCP packet.
///
/// Marking is per packet rather than per batch: a browser bundles a
/// PLI with the receiver report it was due to send anyway, and the
/// report is the interceptors' business. What this keeps, it narrows
/// the batch down to.
///
/// Re-emitting a copy would not work in place of marking. On the
/// interceptor belt a packet an interceptor emits rejoins the list
/// *behind* itself, so there is no position from which to forward
/// past the end of the chain; the mark instead lets the packet finish
/// the walk, and the stage that ends the inbound RTCP path reads it.
pub(crate) struct KeyframeRequestForwarder {
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl KeyframeRequestForwarder {
    /// A forwarder with empty queues.
    pub(crate) fn new() -> Self {
        Self {
            read_queue: VecDeque::new(),
            write_queue: VecDeque::new(),
        }
    }
}

/// Whether an RTCP packet asks for a keyframe.
///
/// PLI and FIR both mean "send me an IDR", and the answer to either
/// is the same. Only `nack pli` is advertised in ryll's answers, so a
/// conforming viewer sends PLI; FIR is honoured anyway because the
/// encoder cannot tell the two apart once the request has arrived,
/// and refusing one of them would be a distinction without a
/// behaviour.
fn is_keyframe_request(packet: &dyn rtc::rtcp::Packet) -> bool {
    let payload = packet.as_any();
    payload.is::<PictureLossIndication>() || payload.is::<FullIntraRequest>()
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for KeyframeRequestForwarder {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Self::Error> {
        if let Packet::Rtcp(packets) = &msg.message.packet {
            let requests: Vec<Box<dyn rtc::rtcp::Packet>> = packets
                .iter()
                .filter(|packet| is_keyframe_request(packet.as_ref()))
                .cloned()
                .collect();
            if requests.is_empty() {
                // Not the application's business, and the
                // interceptors below have already acted on it.
                return Ok(());
            }
            msg.message.packet = Packet::Rtcp(requests);
            msg.message.add(Attribute::DeliverToApplication);
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }
}

/// Nothing per-stream: the forwarder's judgement is per packet, and
/// it holds no state keyed on a stream.
impl Interceptor for KeyframeRequestForwarder {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

/// Whether a packet batch carries a keyframe request.
///
/// Used by the bridge's RTCP pump, through
/// [`KeyframeRequestThrottle::answer`], on the batch
/// `TrackLocalEvent::OnRtcpPacket` delivers. The forwarder has
/// already narrowed that batch to keyframe requests, so this is a
/// second check rather than the only one: a batch reaches the pump
/// because *something* vouched for it, and a later interceptor (or a
/// future one) could vouch for a packet of its own.
pub(crate) fn asks_for_keyframe(packets: &[Box<dyn rtc::rtcp::Packet>]) -> bool {
    packets
        .iter()
        .any(|packet| is_keyframe_request(packet.as_ref()))
}

/// The least time between two keyframes answered for a viewer's RTCP
/// requests.
///
/// A viewer waiting for a keyframe asks again every few hundred
/// milliseconds until one arrives, and a lossy or misbehaving one can
/// ask continuously. Each answered request makes the next frame an
/// IDR, several times the size of the frames around it, so answering
/// every one would multiply the bitrate on exactly the path the
/// congestion loop is trying to relieve. A request inside the interval
/// is already being answered by the keyframe the last one asked for.
pub(crate) const MIN_KEYFRAME_INTERVAL: Duration = Duration::from_millis(500);

/// Decides which of a viewer's keyframe requests to answer.
///
/// Only RTCP requests pass through here. The keyframe the bridge asks
/// for when a viewer connects does not, so a request that arrives just
/// after it is still answered.
#[derive(Default)]
pub(crate) struct KeyframeRequestThrottle {
    last_answered: Option<Instant>,
    /// Requests refused since the last one answered.
    suppressed: u64,
}

impl KeyframeRequestThrottle {
    /// Whether `packets`, arriving at `now`, ask for a keyframe that
    /// should be made.
    pub(crate) fn answer(&mut self, packets: &[Box<dyn rtc::rtcp::Packet>], now: Instant) -> bool {
        asks_for_keyframe(packets) && self.admit(now)
    }

    fn admit(&mut self, now: Instant) -> bool {
        if self
            .last_answered
            .is_some_and(|at| now.saturating_duration_since(at) < MIN_KEYFRAME_INTERVAL)
        {
            self.suppressed = self.suppressed.saturating_add(1);
            return false;
        }
        // Taken outside the macro, which evaluates nothing when debug
        // logging is off.
        let suppressed = std::mem::take(&mut self.suppressed);
        if suppressed > 0 {
            tracing::debug!(
                suppressed,
                "WebrtcBridge: keyframe requests inside the minimum interval went unanswered",
            );
        }
        self.last_answered = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use rtc::rtcp::receiver_report::ReceiverReport;
    use rtc::shared::TransportContext;

    /// One inbound RTCP batch, as the chain would hand it over.
    fn inbound(packets: Vec<Box<dyn rtc::rtcp::Packet>>) -> TaggedPacket {
        TaggedPacket {
            now: Instant::now(),
            transport: TransportContext::default(),
            message: rtc::interceptor::AttributedPacket::new(Packet::Rtcp(packets)),
        }
    }

    /// The SSRC in these fixtures is arbitrary: the forwarder judges a
    /// packet by its type, and the driver is what routes a marked
    /// packet to the track whose SSRC it names.
    const SOME_SSRC: u32 = 0x1234_5678;

    fn pli() -> Box<dyn rtc::rtcp::Packet> {
        Box::new(PictureLossIndication {
            sender_ssrc: 0,
            media_ssrc: SOME_SSRC,
        })
    }

    fn receiver_report() -> Box<dyn rtc::rtcp::Packet> {
        Box::new(ReceiverReport {
            ssrc: SOME_SSRC,
            reports: vec![],
            profile_extensions: Default::default(),
        })
    }

    #[test]
    fn a_pli_is_vouched_for() {
        let mut forwarder = KeyframeRequestForwarder::new();
        forwarder
            .handle_read(inbound(vec![pli()]))
            .expect("handle_read");

        let out = forwarder
            .poll_read()
            .expect("the PLI reaches the application");
        assert!(
            out.message.has(&Attribute::DeliverToApplication),
            "a PLI the application has to answer must be marked, or it stops \
             at the end of the chain"
        );
        let Packet::Rtcp(packets) = &out.message.packet else {
            panic!("an RTCP batch must stay an RTCP batch");
        };
        assert!(asks_for_keyframe(packets));
    }

    #[test]
    fn a_fir_is_vouched_for() {
        let mut forwarder = KeyframeRequestForwarder::new();
        let fir: Box<dyn rtc::rtcp::Packet> = Box::new(FullIntraRequest {
            sender_ssrc: 0,
            media_ssrc: SOME_SSRC,
            fir: vec![],
        });
        forwarder
            .handle_read(inbound(vec![fir]))
            .expect("handle_read");

        let out = forwarder
            .poll_read()
            .expect("the FIR reaches the application");
        assert!(out.message.has(&Attribute::DeliverToApplication));
    }

    #[test]
    fn a_receiver_report_stops_at_the_chain() {
        let mut forwarder = KeyframeRequestForwarder::new();
        forwarder
            .handle_read(inbound(vec![receiver_report()]))
            .expect("handle_read");

        assert!(
            forwarder.poll_read().is_none(),
            "a receiver report is the interceptors' business; handing it to the \
             application would be control traffic it cannot act on"
        );
    }

    #[test]
    fn a_bundled_batch_is_narrowed_to_the_request() {
        // What a browser actually sends: the PLI rides with the
        // receiver report that was due anyway.
        let mut forwarder = KeyframeRequestForwarder::new();
        forwarder
            .handle_read(inbound(vec![receiver_report(), pli(), receiver_report()]))
            .expect("handle_read");

        let out = forwarder.poll_read().expect("the batch carries a request");
        let Packet::Rtcp(packets) = &out.message.packet else {
            panic!("an RTCP batch must stay an RTCP batch");
        };
        assert_eq!(
            packets.len(),
            1,
            "only the keyframe request is vouched for, not the reports it arrived with"
        );
        assert!(asks_for_keyframe(packets));
    }

    #[test]
    fn rtp_is_passed_on_untouched() {
        // The forwarder judges RTCP. RTP has to reach the next stage
        // unchanged and unmarked -- marking it would deliver media
        // where the application expects control traffic.
        let mut forwarder = KeyframeRequestForwarder::new();
        let packet = TaggedPacket {
            now: Instant::now(),
            transport: TransportContext::default(),
            message: rtc::interceptor::AttributedPacket::new(Packet::Rtp(
                rtc::rtp::Packet::default(),
            )),
        };
        forwarder.handle_read(packet).expect("handle_read");

        let out = forwarder.poll_read().expect("RTP is not dropped");
        assert!(matches!(out.message.packet, Packet::Rtp(_)));
        assert!(!out.message.has(&Attribute::DeliverToApplication));
    }

    #[test]
    fn outbound_packets_pass_through_in_order() {
        // The write leg is not this interceptor's business: it holds
        // the queue the trait requires and nothing else. Asserted so
        // a future edit that starts filtering outbound RTCP has to
        // change a test that says what the contract was.
        let mut forwarder = KeyframeRequestForwarder::new();
        forwarder
            .handle_write(inbound(vec![receiver_report()]))
            .expect("handle_write");
        forwarder
            .handle_write(inbound(vec![pli()]))
            .expect("handle_write");

        let first = forwarder.poll_write().expect("first out");
        let Packet::Rtcp(packets) = &first.message.packet else {
            panic!("an RTCP batch must stay an RTCP batch");
        };
        assert!(
            !asks_for_keyframe(packets),
            "the first packet written must be the first out"
        );
        assert!(forwarder.poll_write().is_some(), "second out");
        assert!(forwarder.poll_write().is_none());
    }

    #[test]
    fn keyframe_requests_inside_the_interval_are_not_answered() {
        let mut throttle = KeyframeRequestThrottle::default();
        let start = Instant::now();
        assert!(
            throttle.answer(&[pli()], start),
            "the first request is answered"
        );
        assert!(
            !throttle.answer(&[receiver_report()], start + MIN_KEYFRAME_INTERVAL),
            "a batch that asks for nothing is not answered"
        );
        for ms in [1, 100, 499] {
            assert!(
                !throttle.answer(&[pli()], start + Duration::from_millis(ms)),
                "{ms} ms after an answered request"
            );
        }
        assert_eq!(throttle.suppressed, 3);
        assert!(
            throttle.answer(&[pli()], start + MIN_KEYFRAME_INTERVAL),
            "the next request after the interval is answered"
        );
        assert_eq!(throttle.suppressed, 0, "and the refusals were reported");
        assert!(
            !throttle.answer(
                &[pli()],
                start + MIN_KEYFRAME_INTERVAL + Duration::from_millis(1)
            ),
            "the interval runs from the last answered request, not the first"
        );
    }
}
