//! Checking a browser's offer before anything is staked on it.
//!
//! [`WebrtcBridge::accept_offer`](crate::WebrtcBridge::accept_offer) is
//! the sixth step of a signalling exchange that has already retired the
//! previous viewer and restarted the encoder by the time it runs, so an
//! offer that cannot be parsed costs a live session. This module is the
//! part of that work which needs nothing but the text: it can run
//! before the first live thing is touched.
//!
//! It is deliberately not a second opinion on anything
//! `set_remote_description` decides. An offer this accepts can still be
//! refused later -- no media section this bridge can answer, no codec
//! in common -- because those answers need a peer connection, and
//! building one needs the encoder that step 3 restarts.

use anyhow::{Context, Result};
use webrtc::peer_connection::RTCSessionDescription;

/// Whether `sdp` is a session description at all.
///
/// `RTCSessionDescription::offer` unmarshals the text, so this is the
/// SDP parser's own verdict rather than a reimplementation of it: what
/// it rejects is exactly what the later `accept_offer` would have
/// rejected at its first line. The parsed description is dropped —
/// `accept_offer` takes the SDP string and parses it again, which costs
/// one parse of a document the offer cooldown admits once a second, and
/// keeps the `rtc` types out of the caller's signature.
pub fn validate_offer_sdp(sdp: &str) -> Result<()> {
    RTCSessionDescription::offer(sdp.to_string())
        .map(|_| ())
        .context("the offer is not a usable session description")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session description needs more than its version line. This is
    /// the shape ryll's own tests use as "an offer that cannot work",
    /// and the one a client wanting to end someone else's session
    /// would reach for first.
    #[test]
    fn a_version_line_alone_is_not_a_session_description() {
        let err = validate_offer_sdp("v=0\r\n").expect_err("a lone v= line is not an offer");
        assert!(
            format!("{err:#}").contains("not a usable session description"),
            "the error should say what was wrong with it: {err:#}"
        );
    }

    #[test]
    fn an_empty_offer_is_refused() {
        assert!(validate_offer_sdp("").is_err());
    }

    /// The mandatory lines of RFC 8866 §5 and nothing else: no media
    /// sections, so nothing here can carry a video stream. It parses,
    /// and this function's whole contract is that it says so — the
    /// judgement that an offer is unusable belongs to
    /// `set_remote_description`, which needs a peer connection.
    #[test]
    fn a_media_less_session_description_parses() {
        let sdp = "v=0\r\n\
                   o=- 0 0 IN IP4 127.0.0.1\r\n\
                   s=-\r\n\
                   t=0 0\r\n";
        assert!(
            validate_offer_sdp(sdp).is_ok(),
            "a complete session description with no media sections is still a session \
             description"
        );
    }
}
