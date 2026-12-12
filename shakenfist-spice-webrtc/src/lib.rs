//! WebRTC bridge for the ryll SPICE client.
//!
//! Exposes [`WebrtcBridge`], which owns a
//! [`webrtc::peer_connection::PeerConnection`] together with a
//! video track, an audio track, and a control datachannel. It
//! owns the SDP-answer plumbing, the video pump, the Opus audio
//! pump, and the datachannel send/recv path.
//!
//! [`UdpBindPolicy`] chooses which local addresses to bind the
//! WebRTC UDP sockets to, and on which port (see its module docs for
//! why this needs its own reasoning, and for which of its filters an
//! operator may override). [`WebrtcBridge::new`] resolves it on every
//! call and fails construction if it comes back empty.
//! [`validate_offer_sdp`] is the part of accepting an offer that
//! needs nothing but the text, so a caller can refuse an unusable
//! offer before it retires the viewer it already has.
//!
//! [`PcmOpusEncoder`] converts the raw PCM a server may negotiate
//! instead of Opus into the packets the audio pump takes, so a
//! PCM-only server is audible rather than silent.
//!
//! [`host_udp_bind_addrs`] is the default policy as a function, for
//! external consumers of this crate with no configuration surface of
//! their own; nothing in this workspace calls it.

mod bind_addrs;
mod bitrate;
mod bridge;
mod gathering;
mod offer;
mod pcm_opus;
mod rtcp;
mod sticky;

#[cfg(any(test, feature = "test-support"))]
pub use bind_addrs::{bind_addrs_for_tests, bind_policy_for_tests};
pub use bind_addrs::{host_udp_bind_addrs, BindSelector, UdpBindPolicy};
pub use bridge::{
    IceServer, WebrtcBridge, WebrtcBridgeConfig, CONTROL_DC_LABEL, CONTROL_DC_STREAM_ID,
};
pub use gathering::{GatheringTimeout, GATHER_TIMEOUT};
pub use offer::validate_offer_sdp;
pub use pcm_opus::{
    PcmOpusEncoder, PcmOpusError, MAX_CHANNELS, MAX_SAMPLE_RATE_HZ, MIN_CHANNELS,
    MIN_SAMPLE_RATE_HZ,
};
pub use sticky::StickySignal;

/// Client-side peer connection for tests that drive the browser half
/// of a bridge exchange.
///
/// Available to this crate's own tests unconditionally, and to
/// external consumers that enable the `test-support` feature. Not
/// part of the production surface.
#[cfg(any(test, feature = "test-support"))]
pub mod test_client;
