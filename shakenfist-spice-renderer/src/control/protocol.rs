//! Wire types for the Ryll control-socket protocol (version 1.9).
//!
//! All types derive `serde::Serialize` / `serde::Deserialize` so they
//! can be round-tripped through NDJSON without any manual parsing.
//! The serialisation choices here are the binding contract: changing
//! them is a protocol-breaking change.
//!
//! v1.0 → v1.1 added the `surface_drawn` event (and, under the
//! `digest-decode` Cargo feature, `digest_updated`).  Hello
//! handshake compatibility is at the major-version level, so
//! v1.0 clients still hello successfully; they just never
//! subscribe to v1.1 events.
//!
//! v1.1 → v1.2 corrected `send_key`'s handling of 0xE0-prefixed
//! extended scancodes, which were transmitted with the prefix byte
//! second and the break bit on the wrong byte.  A minor bump rather
//! than a major one because the envelope, verbs and field types are
//! unchanged, and because no client could have depended on the old
//! behaviour and reached the guest correctly.  It is called out in
//! the version number so a client needing arrow keys has something
//! to require.
//!
//! v1.2 → v1.3 added the `clipboard_set`, `clipboard_get` and
//! `resize` verbs and the `clipboard_changed` event, so a session
//! with no host window can carry clipboard text both ways and ask
//! the guest for a display size.  Additive, so a minor bump.
//!
//! v1.3 → v1.4 added the `stats` verb, so a test can read the display
//! channel's byte, message, MARK and video-stream counters without a
//! bug report.  Additive, so a minor bump.
//!
//! v1.4 → v1.5 added the `input_rtt` event, a round trip measured on
//! the inputs channel, because `latency` is the interval between the
//! server's PINGs and says nothing about the path.  Additive, so a
//! minor bump.
//!
//! v1.5 → v1.6 added a `playback` object to the `stats` result, so a
//! test can see that audio arrives and decodes.  It is left out when no
//! playback channel has linked, which includes every build without the
//! `audio` feature.  Additive, so a minor bump.
//!
//! v1.6 → v1.7 added `frames_dropped_empty_dest` to each stream in the
//! `stats` result: frames a server sent with a dest rect enclosing no
//! pixels, which used to be counted as painted.  It also added the
//! `paste_not_enabled` error code, which `paste` now returns in a
//! session started without `--enable-paste-as-keystrokes`.  The field
//! and the code are additive, so a minor bump; the `paste` answer
//! changes on purpose, because v1.6's `ok` there was never true --
//! nothing was typed and no event followed.  It also added
//! `starts_refused` to the `playback` object, counting
//! `PLAYBACK_START` messages refused for a channel count or sample
//! rate no output could serve; `starts` now counts only the STARTs
//! acted on, so it can trail `stops`.
//!
//! v1.7 → v1.8 added `channel_id` to `screenshot`'s params.  A
//! multi-monitor SPICE session gives each monitor its own display
//! channel, each with its own surface 0, so before this the second
//! monitor could not be named: `surface_id` always resolved against
//! the primary's channel, however `status` listed the surfaces.
//! Additive, and omitting it keeps v1.7's behaviour exactly, so a
//! minor bump.
//!
//! v1.8 → v1.9 added a `clipboard` object to the `stats` result,
//! counting guest copies a client asked for and was answered an error
//! instead, because the text was longer than one clipboard message
//! carries. Additive, so a minor bump, and defaulted on the way in as
//! every field a minor version adds is, so a v1.8 client reads a v1.9
//! reply and a v1.9 client reads a v1.8 one.

use serde::{Deserialize, Serialize};
use shakenfist_spice_protocol::display_server;

pub use crate::channels::RequestId;
use crate::clipboard::MemoryClipboard;
use crate::snapshots::{DisplaySnapshot, PlaybackCodec, PlaybackSnapshot, StreamSnapshot};

/// Protocol version this server speaks.
pub const PROTOCOL_VERSION: &str = "1.9";

/// All v1 verb names the server recognises. Advertised in the `hello`
/// response so clients can adapt at runtime rather than hard-coding
/// assumptions about which verbs a given server supports.
pub const SUPPORTED_METHODS: &[&str] = &[
    "hello",
    "status",
    "send_key",
    "paste",
    "screenshot",
    "subscribe",
    "unsubscribe",
    "clipboard_set",
    "clipboard_get",
    "resize",
    "stats",
];

/// All event names the server can emit. Advertised in the `hello`
/// response alongside `SUPPORTED_METHODS`.  `surface_drawn` was
/// added in v1.1, `clipboard_changed` in v1.3 and `input_rtt` in v1.5;
/// `digest_updated`
/// lives behind the
/// `digest-decode` Cargo feature and is appended at runtime by
/// [`supported_events`].
const BASE_SUPPORTED_EVENTS: &[&str] = &[
    "latency",
    "agent_connected",
    "paste_completed",
    "paste_failed",
    "dropped",
    "surface_drawn",
    "clipboard_changed",
    "input_rtt",
];

/// Names of every event this server can emit, including any
/// feature-gated entries (currently `digest_updated`, gated by
/// `digest-decode`).  Returned as an owned `Vec` because the
/// list grows at compile time only — the runtime cost is a
/// trivial allocation per hello.
pub fn supported_events() -> Vec<String> {
    // `mut` is needed in the `digest-decode` configuration; allow
    // the unused-mut lint to fire silently on the slim build.
    #[allow(unused_mut)]
    let mut out: Vec<String> = BASE_SUPPORTED_EVENTS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    #[cfg(feature = "digest-decode")]
    out.push("digest_updated".to_string());
    out
}

/// Compile-time slice of base events.  Existing callers that
/// only need the always-on list (e.g. tests asserting on a
/// known set) can continue using this; new code that needs the
/// feature-aware list should call [`supported_events`] instead.
pub const SUPPORTED_EVENTS: &[&str] = BASE_SUPPORTED_EVENTS;

// ── Request envelope ─────────────────────────────────────────────

/// A single client-to-server request line.
#[derive(Debug, Deserialize)]
pub struct Request {
    pub id: RequestId,
    pub method: String,
    /// Raw params object.  Each verb handler deserialises this
    /// into its own param struct so the server does not need a
    /// giant tagged-union here.
    pub params: serde_json::Value,
}

// ── Response envelope ────────────────────────────────────────────

/// A single server-to-client response line.
///
/// The `busy` synthetic response (written when a second client
/// connects while one is active) has no `id` field — hence
/// `Option<RequestId>` with `skip_serializing_if`.
#[derive(Debug, Serialize)]
pub struct Response {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    /// Construct a success response.
    pub fn ok(id: RequestId, result: serde_json::Value) -> Self {
        Self {
            id: Some(id),
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    /// Construct an error response for a known request.
    pub fn err(id: RequestId, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            id: Some(id),
            ok: false,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }

    /// Construct the synthetic `busy` response written to a second
    /// client that connects while one is already active.  This
    /// response has no `id` field.
    pub fn busy() -> Self {
        Self {
            id: None,
            ok: false,
            result: None,
            error: Some(RpcError {
                code: ErrorCode::Busy,
                message: "another client is connected".into(),
            }),
        }
    }
}

// ── Error descriptor ─────────────────────────────────────────────

/// Error descriptor nested inside a failed `Response`.
#[derive(Debug, Serialize, Deserialize)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
}

// ── Error codes ──────────────────────────────────────────────────

/// Stable machine-readable error codes defined in protocol v1.0.
///
/// `rename_all = "snake_case"` makes the serde-derived name match
/// the wire representation (e.g. `NoHelloYet` → `"no_hello_yet"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NoHelloYet,
    ProtocolVersionMismatch,
    Busy,
    UnknownMethod,
    BadParams,
    BadState,
    AgentNotConnected,
    NoSuchSurface,
    UnsupportedFormat,
    /// A queue into the session was full; retry shortly.  Added in
    /// v1.3, returned by `resize`.
    QueueFull,
    /// The session was not started with `--enable-paste-as-keystrokes`,
    /// so `paste` cannot type anything.  Added in v1.7, returned by
    /// `paste`.
    PasteNotEnabled,
    NotImplemented,
    InternalError,
}

// ── Event envelope ───────────────────────────────────────────────

/// An unsolicited server-to-client event line.  Events have no `id`
/// and do not correspond to a request.
#[derive(Debug, Serialize)]
pub struct Event {
    pub event: String,
    pub data: serde_json::Value,
}

// ── Verb-specific params / results ───────────────────────────────

/// Params for the `hello` verb.
#[derive(Debug, Deserialize)]
pub struct HelloParams {
    pub client_name: String,
    pub protocol_version: String,
}

/// Result payload for a successful `hello` response.
#[derive(Debug, Serialize)]
pub struct HelloResult {
    pub server_name: String,
    pub protocol_version: String,
    pub supported_methods: Vec<String>,
    pub supported_events: Vec<String>,
}

/// Result payload for a successful `status` response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusResult {
    pub spice_connected: bool,
    pub agent_connected: bool,
    pub surfaces: Vec<SurfaceInfo>,
}

/// Per-surface entry within a `StatusResult`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurfaceInfo {
    pub channel_id: u8,
    pub surface_id: u32,
    pub width: u32,
    pub height: u32,
}

/// Data payload of the v1.1 `surface_drawn` event.
///
/// Emitted once per draw command on the display channel — the
/// granularity that gives consumers (the loadtest orchestrator's
/// keypress-to-screen latency probe) the earliest visible-pixel
/// signal.  Carries both the renderer-internal `produced_at_secs`
/// monotonic timestamp (lifted unchanged from the underlying
/// `ChannelEvent`) and a host wallclock timestamp in microseconds
/// so cross-process consumers can compute deltas against keypress
/// times recorded in wallclock without straddling clocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurfaceDrawnData {
    pub display_channel_id: u8,
    pub surface_id: u32,
    pub produced_at_secs: f64,
    pub wallclock_us: u64,
}

/// Params for the `subscribe` and `unsubscribe` verbs.
///
/// Both verbs share the same shape (`{"events": [...]}`); only the
/// result type differs.  Unknown event names are silently ignored
/// for forward compatibility — a client compiled against a future
/// version of the protocol can ask for `digest_updated` without
/// breaking the call.
#[derive(Debug, Deserialize)]
pub struct SubscribeParams {
    pub events: Vec<String>,
}

/// Result payload for `subscribe`: the subset of requested event
/// names the server actually agreed to deliver.
#[derive(Debug, Serialize, Deserialize)]
pub struct SubscribeResult {
    pub subscribed: Vec<String>,
}

/// Result payload for `unsubscribe`: the subset of requested event
/// names that were actually removed from the active subscription
/// set (i.e. were present beforehand).
#[derive(Debug, Serialize, Deserialize)]
pub struct UnsubscribeResult {
    pub unsubscribed: Vec<String>,
}

/// Params for the v1.3 `clipboard_set` verb.
#[derive(Debug, Serialize, Deserialize)]
pub struct ClipboardSetParams {
    pub text: String,
}

/// Result payload for the v1.3 `clipboard_get` verb.  `text` is
/// `null` when nothing has been copied on either side yet.
#[derive(Debug, Serialize, Deserialize)]
pub struct ClipboardText {
    pub text: Option<String>,
}

/// Data payload of the v1.3 `clipboard_changed` event: the length of
/// the guest's copy in bytes.  The text is not carried, because a copy
/// can be 100 MiB and the per-client queue is bounded by count, not
/// size; a client reads it with `clipboard_get`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ClipboardChanged {
    pub bytes: u64,
}

/// Params for the v1.3 `resize` verb, and its result: the result
/// carries the size actually asked of the guest, after rounding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResizeParams {
    pub width: u32,
    pub height: u32,
}

/// Result payload for the v1.4 `stats` verb.
///
/// Nested by channel so that later versions can add other channels'
/// counters beside `display` without reshaping it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsResult {
    pub display: DisplayStats,
    /// The playback channel's counters (v1.6). Absent, not zeroed, when
    /// no playback channel has linked: the server offered none, or ryll
    /// was built without the `audio` feature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback: Option<PlaybackStats>,
    /// The session clipboard's counters (v1.9). Always present: every
    /// session with a control socket has a clipboard, whether or not
    /// anything has been copied on it. Defaulted for the reason
    /// `PlaybackStats::starts_refused` is -- a reply from an older
    /// server carries no such object.
    #[serde(default)]
    pub clipboard: ClipboardStats,
}

/// The session clipboard's counters in a `stats` result, cumulative
/// since the session started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardStats {
    /// Guest copies a client asked for and was answered an error
    /// instead, because the text was longer once converted for that
    /// client than one clipboard message carries. Non-zero means a
    /// guest copy never reached the client that asked for it, and that
    /// the client was told so rather than given a short paste.
    #[serde(default)]
    pub guest_texts_refused: u64,
}

impl From<&MemoryClipboard> for ClipboardStats {
    fn from(clipboard: &MemoryClipboard) -> Self {
        ClipboardStats {
            guest_texts_refused: clipboard.guest_texts_refused(),
        }
    }
}

/// The playback channel's counters in a `stats` result (v1.6),
/// cumulative since the channel linked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackStats {
    /// `PLAYBACK_START` messages acted on. A START whose geometry
    /// no output could serve is refused and counted in
    /// `starts_refused` instead, so `starts` can trail `stops`.
    pub starts: u64,
    /// `PLAYBACK_START` messages refused because their channel count
    /// or sample rate was outside what any output could serve (v1.7).
    /// Non-zero means the server is malformed or adversarial.
    /// Defaulted for the reason `StreamStats::frames_dropped_empty_dest`
    /// is: an older server's reply has no such field.
    #[serde(default)]
    pub starts_refused: u64,
    /// `PLAYBACK_STOP` messages received.
    pub stops: u64,
    /// `PLAYBACK_DATA` messages received, decodable or not.
    pub packets_received: u64,
    /// `DATA` packets decoded, or passed through as raw PCM.
    pub packets_decoded: u64,
    /// `DATA` packets the decoder failed on.
    pub decode_failures: u64,
    /// Bytes of audio data received, before decoding.
    pub bytes_received: u64,
    /// The current stream's codec (see [`playback_codec_name`]), or
    /// `null` when no stream has started or the last one stopped.
    pub codec: Option<String>,
    /// The current stream's sample rate from `START`, in Hz, or `null`
    /// as for `codec`.
    pub sample_rate: Option<u32>,
    /// The current stream's channel count from `START`, saturating at
    /// 255, or `null` as for `codec`.
    pub channels: Option<u8>,
}

/// The name a `stats` result gives a playback codec: `"raw"`, `"opus"`,
/// or `"mode_N"` for any other SPICE `audio_data_mode` number N.
pub fn playback_codec_name(codec: &PlaybackCodec) -> String {
    match codec {
        PlaybackCodec::Raw => "raw".to_string(),
        PlaybackCodec::Opus => "opus".to_string(),
        PlaybackCodec::Other(mode) => format!("mode_{mode}"),
    }
}

impl PlaybackStats {
    /// The counters from a playback snapshot, or `None` when no
    /// playback channel has published it.
    pub fn from_snapshot(snap: &PlaybackSnapshot) -> Option<Self> {
        if !snap.channel_linked {
            return None;
        }
        let session = snap.current_session.as_ref();
        Some(PlaybackStats {
            starts: snap.start_count,
            starts_refused: snap.starts_refused,
            stops: snap.stop_count,
            packets_received: snap.data_packets_received,
            packets_decoded: snap.data_packets_decoded,
            decode_failures: snap.data_packets_decode_failed,
            bytes_received: snap.data_bytes_received,
            codec: session.map(|s| playback_codec_name(&s.codec)),
            sample_rate: session.map(|s| s.sample_rate_hz),
            channels: session.map(|s| s.channels),
        })
    }
}

/// The display channel's counters in a `stats` result, cumulative
/// since the session connected unless a field says otherwise.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DisplayStats {
    /// The display channel these counters are from. With several
    /// display channels they are whichever published last, so a
    /// client compares this between polls before taking differences.
    pub channel_id: u8,
    /// Bytes received on the display channel.
    pub bytes_in: u64,
    /// Messages received on the display channel.
    pub messages_received: u64,
    /// `DISPLAY_MARK` messages received. The GUI's frame rate is the
    /// rate of these, so the difference between two polls over the
    /// time between them is the same measure.
    pub marks_received: u64,
    /// Video streams open now: the length of `streams`.
    pub streams_active: u64,
    pub streams_created_total: u64,
    pub streams_destroyed_total: u64,
    /// `STREAM_DATA` messages naming no open stream.
    pub stream_data_orphan_count: u64,
    pub stream_reports_sent_total: u64,
    /// Stream frame decodes by codec name (`"mjpeg"`, `"h264"`),
    /// across every stream, open or destroyed. A codec appears once
    /// a frame of it has been decoded.
    pub decodes: std::collections::BTreeMap<String, CodecDecodeStats>,
    /// The open video streams.
    pub streams: Vec<StreamStats>,
    /// The most recently destroyed streams, oldest first, at most 16.
    pub streams_recently_destroyed: Vec<StreamStats>,
}

/// Stream frame decodes for one codec, in a `stats` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecDecodeStats {
    /// Frames handed to the decoder, including an H.264 packet that
    /// completed no frame.
    pub decodes_total: u64,
    /// Frames the decoder failed on.
    pub decode_failures_total: u64,
}

/// One video stream in a `stats` result.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamStats {
    pub stream_id: u32,
    pub surface_id: u32,
    /// The codec's name (see [`video_codec_name`]).
    pub codec: String,
    /// The codec's SPICE `video_codec_type` number.
    pub codec_type: u8,
    /// The stream's size, from `STREAM_CREATE`.
    pub width: u32,
    pub height: u32,
    /// `STREAM_DATA` messages received, decodable or not.
    pub frames_received: u64,
    pub frames_decoded_ok: u64,
    pub frames_decode_failed: u64,
    /// Frames decoded but not painted: the dest rect encloses no
    /// pixels or is larger than any surface could be, or the
    /// stream's clip leaves none of that dest visible or is too
    /// complex to merge. The server's log says which.
    ///
    /// `#[serde(default)]` because v1.6 and earlier do not send it:
    /// minor versions interoperate in both directions, so a client
    /// built against v1.7's types must still be able to read an older
    /// server's `stats` reply. Every field a future minor version adds
    /// needs the same, for the same reason; the fields above are in
    /// every version that has this struct at all, so they do not.
    #[serde(default)]
    pub frames_dropped_empty_dest: u64,
    /// Session-relative seconds, on the clock both fields share.
    pub created_at_secs: f64,
    /// `null` while the stream is open.
    pub destroyed_at_secs: Option<f64>,
}

/// The name a `stats` result gives a SPICE `video_codec_type`
/// (`SpiceVideoCodecType` in spice-protocol's `enums.h`), or
/// `"unknown"`.
pub fn video_codec_name(codec_type: u8) -> &'static str {
    use shakenfist_spice_protocol::video_codec_type as codec;

    match codec_type {
        codec::MJPEG => "mjpeg",
        codec::VP8 => "vp8",
        codec::H264 => "h264",
        codec::VP9 => "vp9",
        codec::H265 => "h265",
        _ => "unknown",
    }
}

impl From<&StreamSnapshot> for StreamStats {
    fn from(s: &StreamSnapshot) -> Self {
        StreamStats {
            stream_id: s.stream_id,
            surface_id: s.surface_id,
            codec: video_codec_name(s.codec_type).to_string(),
            codec_type: s.codec_type,
            width: s.stream_width,
            height: s.stream_height,
            frames_received: s.frames_received,
            frames_decoded_ok: s.frames_decoded_ok,
            frames_decode_failed: s.frames_decode_failed,
            frames_dropped_empty_dest: s.frames_dropped_empty_dest,
            created_at_secs: s.created_at_secs,
            destroyed_at_secs: s.destroyed_at_secs,
        }
    }
}

impl From<&DisplaySnapshot> for DisplayStats {
    fn from(snap: &DisplaySnapshot) -> Self {
        let mut decodes = std::collections::BTreeMap::new();
        for (codec, decodes_total, decode_failures_total) in [
            (
                "mjpeg",
                snap.mjpeg_decode_total_count,
                snap.mjpeg_decode_failed_count,
            ),
            (
                "h264",
                snap.h264_decode_total_count,
                snap.h264_decode_failed_count,
            ),
        ] {
            if decodes_total > 0 {
                decodes.insert(
                    codec.to_string(),
                    CodecDecodeStats {
                        decodes_total,
                        decode_failures_total,
                    },
                );
            }
        }
        DisplayStats {
            channel_id: snap.channel_id,
            bytes_in: snap.bytes_in,
            messages_received: snap.message_count,
            marks_received: snap
                .messages_recv_by_opcode
                .get(&display_server::MARK)
                .copied()
                .unwrap_or(0),
            streams_active: snap.streams_active.len() as u64,
            streams_created_total: snap.streams_created_total,
            streams_destroyed_total: snap.streams_destroyed_total,
            stream_data_orphan_count: snap.stream_data_orphan_count,
            stream_reports_sent_total: snap.stream_reports_sent_total,
            decodes,
            streams: snap.streams_active.iter().map(StreamStats::from).collect(),
            streams_recently_destroyed: snap
                .streams_recently_destroyed
                .iter()
                .map(StreamStats::from)
                .collect(),
        }
    }
}

// ── Version helpers ──────────────────────────────────────────────

/// Parse a `"major.minor"` protocol-version string and return the
/// two components as `(major, minor)`.
///
/// Returns an error if the string is not exactly two dot-separated
/// non-negative integers.
pub fn parse_protocol_version(s: &str) -> Result<(u32, u32), String> {
    let parts: Vec<&str> = s.splitn(2, '.').collect();
    if parts.len() != 2 {
        return Err(format!(
            "expected \"major.minor\" version string, got {:?}",
            s
        ));
    }
    let major = parts[0]
        .parse::<u32>()
        .map_err(|e| format!("invalid major component {:?}: {}", parts[0], e))?;
    let minor = parts[1]
        .parse::<u32>()
        .map_err(|e| format!("invalid minor component {:?}: {}", parts[1], e))?;
    Ok((major, minor))
}

/// Returns `true` when the client's major version matches the
/// server's major version (the only compatibility criterion for
/// v1).
pub fn major_version_matches(client_version: &str) -> Result<bool, String> {
    let (server_major, _) = parse_protocol_version(PROTOCOL_VERSION)?;
    let (client_major, _) = parse_protocol_version(client_version)?;
    Ok(client_major == server_major)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_ok() {
        assert_eq!(parse_protocol_version("1.0").unwrap(), (1, 0));
        assert_eq!(parse_protocol_version("2.3").unwrap(), (2, 3));
    }

    #[test]
    fn parse_version_bad_format() {
        assert!(parse_protocol_version("1").is_err());
        // splitn(2, '.') on "1.0.0" gives ["1", "0.0"];
        // "0.0".parse::<u32>() fails, so the whole call is Err.
        assert!(parse_protocol_version("1.0.0").is_err());
    }

    #[test]
    fn major_version_match_same() {
        assert!(major_version_matches("1.0").unwrap());
        assert!(major_version_matches("1.99").unwrap());
    }

    #[test]
    fn major_version_mismatch() {
        assert!(!major_version_matches("2.0").unwrap());
        assert!(!major_version_matches("0.9").unwrap());
    }

    #[test]
    fn response_busy_has_no_id() {
        let r = Response::busy();
        let json = serde_json::to_string(&r).unwrap();
        assert!(!json.contains("\"id\""));
        assert!(json.contains("\"busy\""));
    }

    #[test]
    fn response_ok_serialises() {
        let r = Response::ok(RequestId::Int(1), serde_json::json!({"foo": "bar"}));
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"ok\":true"));
        assert!(json.contains("\"id\":1"));
        assert!(!json.contains("\"error\""));
    }

    // A client built against v1.7's types still has to read a v1.6
    // server's reply: minor mismatches interoperate in both
    // directions, and only the fields a minor version added can be
    // missing. Without `#[serde(default)]` the whole `stats` result
    // fails to deserialise rather than one counter reading zero.
    #[test]
    fn a_stream_from_an_older_server_deserialises_without_the_v1_7_counter() {
        let v1_6 = serde_json::json!({
            "stream_id": 3,
            "surface_id": 0,
            "codec": "h264",
            "codec_type": 3,
            "width": 1024,
            "height": 768,
            "frames_received": 460,
            "frames_decoded_ok": 460,
            "frames_decode_failed": 0,
            "created_at_secs": 12.5,
            "destroyed_at_secs": null,
        });
        let stream: StreamStats =
            serde_json::from_value(v1_6).expect("a v1.6 stream should still parse");
        assert_eq!(stream.frames_received, 460);
        assert_eq!(stream.frames_dropped_empty_dest, 0);
    }

    #[test]
    fn playback_from_an_older_server_deserialises_without_starts_refused() {
        let v1_6 = serde_json::json!({
            "starts": 1,
            "stops": 0,
            "packets_received": 3120,
            "packets_decoded": 3120,
            "decode_failures": 0,
            "bytes_received": 411_840,
            "codec": "opus",
            "sample_rate": 48_000,
            "channels": 2,
        });
        let playback: PlaybackStats =
            serde_json::from_value(v1_6).expect("a v1.6 playback object should still parse");
        assert_eq!(playback.starts, 1);
        assert_eq!(playback.starts_refused, 0);
    }

    /// The clipboard's counter is read off the clipboard rather than a
    /// snapshot, so the conversion is the whole path from the refusal
    /// site's count to the wire -- and a reply written before the
    /// object existed still parses.
    #[test]
    fn clipboard_stats_carry_the_clipboards_count_and_default_without_it() {
        let clipboard = MemoryClipboard::new();
        clipboard.note_guest_text_refused();
        assert_eq!(
            serde_json::to_value(ClipboardStats::from(&clipboard)).unwrap(),
            serde_json::json!({ "guest_texts_refused": 1 })
        );
        let display = serde_json::to_value(DisplayStats::default()).unwrap();
        let stats: StatsResult = serde_json::from_value(serde_json::json!({ "display": display }))
            .expect("a reply with no clipboard object should still parse");
        assert_eq!(stats.clipboard.guest_texts_refused, 0);
    }

    #[test]
    fn error_code_snake_case() {
        let code = ErrorCode::NoHelloYet;
        let s = serde_json::to_string(&code).unwrap();
        assert_eq!(s, "\"no_hello_yet\"");
    }
}
