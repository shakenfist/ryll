//! SPICE protocol constants and enums

use serde::{Deserialize, Serialize};

// Protocol magic and version
pub const SPICE_MAGIC: &[u8; 4] = b"REDQ";
pub const SPICE_VERSION_MAJOR: u32 = 2;
pub const SPICE_VERSION_MINOR: u32 = 2;

/// Channel types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ChannelType {
    Main = 1,
    Display = 2,
    Inputs = 3,
    Cursor = 4,
    Playback = 5,
    Record = 6,
    Tunnel = 7,
    Smartcard = 8,
    Usbredir = 9,
    Port = 10,
    Webdav = 11,
}

impl ChannelType {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(ChannelType::Main),
            2 => Some(ChannelType::Display),
            3 => Some(ChannelType::Inputs),
            4 => Some(ChannelType::Cursor),
            5 => Some(ChannelType::Playback),
            6 => Some(ChannelType::Record),
            7 => Some(ChannelType::Tunnel),
            8 => Some(ChannelType::Smartcard),
            9 => Some(ChannelType::Usbredir),
            10 => Some(ChannelType::Port),
            11 => Some(ChannelType::Webdav),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            ChannelType::Main => "main",
            ChannelType::Display => "display",
            ChannelType::Inputs => "inputs",
            ChannelType::Cursor => "cursor",
            ChannelType::Playback => "playback",
            ChannelType::Record => "record",
            ChannelType::Tunnel => "tunnel",
            ChannelType::Smartcard => "smartcard",
            ChannelType::Usbredir => "usbredir",
            ChannelType::Port => "port",
            ChannelType::Webdav => "webdav",
        }
    }
}

/// Error codes from server
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SpiceError {
    Ok = 0,
    Error = 1,
    InvalidMagic = 2,
    InvalidData = 3,
    VersionMismatch = 4,
    NeedSecured = 5,
    NeedUnsecured = 6,
    PermissionDenied = 7,
    BadConnectionId = 8,
    ChannelUnavailable = 9,
}

impl SpiceError {
    pub fn from_u32(value: u32) -> Self {
        match value {
            0 => SpiceError::Ok,
            1 => SpiceError::Error,
            2 => SpiceError::InvalidMagic,
            3 => SpiceError::InvalidData,
            4 => SpiceError::VersionMismatch,
            5 => SpiceError::NeedSecured,
            6 => SpiceError::NeedUnsecured,
            7 => SpiceError::PermissionDenied,
            8 => SpiceError::BadConnectionId,
            9 => SpiceError::ChannelUnavailable,
            _ => SpiceError::Error,
        }
    }

    /// Wire value for this error code, the inverse of
    /// [`from_u32`](Self::from_u32). Needed by the server role to
    /// serialise a `SpiceLinkReply` error field.
    pub fn to_u32(self) -> u32 {
        self as u32
    }
}

/// Wire values of `SpiceMsgDisplayStreamCreate::codec_type`, the
/// `SPICE_VIDEO_CODEC_TYPE_*` enum in spice-protocol's `enums.h`.
///
/// Named here, in the protocol crate, because naming a wire value is
/// not the same as being able to decode it. A server-role consumer
/// that only encodes -- andris -- has to put a codec type on the
/// stream-create it sends, and previously the only copy of these
/// numbers in this workspace sat in `shakenfist-spice-compression`'s
/// `video` module, behind that crate's `jpeg` decoder feature. So a
/// consumer either built decoders it would never call, or wrote the
/// number down again itself, which is what andris did
/// (shakenfist/ryll#555).
///
/// The compression crate keeps its own copies rather than re-exporting
/// these, which is the one part of #555's suggested fix not taken: it
/// would make that crate depend on this one, and this one carries the
/// link handshake's TLS stack -- tokio-rustls, rsa, sha1,
/// webpki-roots, x509-parser. Pulling that into an encode-only codec
/// build is the very problem this crate's consumers are trying to
/// avoid. `shakenfist-spice-renderer`'s
/// `tests/codec_type_constants.rs`, in the one crate that depends on
/// both, is what keeps the two copies honest; a crate small enough for
/// both to share belongs to the crate-boundaries plan rather than
/// here.
pub mod video_codec_type {
    /// MJPEG (`SPICE_VIDEO_CODEC_TYPE_MJPEG`). ryll decodes this.
    pub const MJPEG: u8 = 1;
    /// VP8 (`SPICE_VIDEO_CODEC_TYPE_VP8`). Not decoded by ryll, and
    /// not advertised: no `DISPLAY_CODEC_VP8` cap is sent, so a
    /// server has no reason to stream it.
    pub const VP8: u8 = 2;
    /// H.264 (`SPICE_VIDEO_CODEC_TYPE_H264`). ryll decodes this when
    /// the compression crate's `h264-decode` feature is on, and
    /// advertises [`DISPLAY_CODEC_H264`](super::capabilities::DISPLAY_CODEC_H264) accordingly.
    pub const H264: u8 = 3;
    /// VP9 (`SPICE_VIDEO_CODEC_TYPE_VP9`). Not decoded, not
    /// advertised.
    pub const VP9: u8 = 4;
    /// H.265 (`SPICE_VIDEO_CODEC_TYPE_H265`). Not decoded, not
    /// advertised.
    pub const H265: u8 = 5;
}

/// Capability flags
#[allow(dead_code)]
pub mod capabilities {
    // Common capabilities
    pub const AUTH_SELECTION: u32 = 1 << 0;
    pub const AUTH_SPICE: u32 = 1 << 1;
    pub const AUTH_SASL: u32 = 1 << 2;
    pub const MINI_HEADER: u32 = 1 << 3;

    // Default common caps: AuthSelection | AuthSpice | MiniHeader
    pub const DEFAULT_COMMON: u32 = AUTH_SELECTION | AUTH_SPICE | MINI_HEADER;

    // Main channel capabilities
    pub const MAIN_SEMI_SEAMLESS_MIGRATE: u32 = 1 << 0;
    pub const MAIN_NAME_AND_UUID: u32 = 1 << 1;
    pub const MAIN_AGENT_CONNECTED_TOKENS: u32 = 1 << 2;
    pub const MAIN_SEAMLESS_MIGRATE: u32 = 1 << 3;

    // AGENT_CONNECTED_TOKENS makes the server announce a fresh agent token
    // window when the guest agent (re)connects. spice-server resets its
    // token accounting whenever the agent detaches (reds_reset_vdp), so a
    // client without it drifts out of step and can stall for good (#452).
    // spice-server also only tries seamless migration with clients that
    // have it.
    pub const DEFAULT_MAIN: u32 =
        MAIN_SEMI_SEAMLESS_MIGRATE | MAIN_AGENT_CONNECTED_TOKENS | MAIN_SEAMLESS_MIGRATE;

    // The word every channel without its own default advertises: the main
    // channel's caps as they were before AGENT_CONNECTED_TOKENS. Capability
    // bits are per channel type, so on those channels these bits mean
    // something else (INPUTS_KEY_SCANCODE is bit 0 on inputs) and are
    // kept unchanged here. Playback used to take this word too, which
    // offered CELT_0_5_1 and OPUS by accident; it has DEFAULT_PLAYBACK now.
    pub const DEFAULT_OTHER: u32 = MAIN_SEMI_SEAMLESS_MIGRATE | MAIN_SEAMLESS_MIGRATE;

    // Display channel capabilities (SPICE_DISPLAY_CAP_*)
    pub const DISPLAY_SIZED_STREAM: u32 = 1 << 0;
    pub const DISPLAY_MONITORS_CONFIG: u32 = 1 << 1;
    pub const DISPLAY_COMPOSITE: u32 = 1 << 2;
    pub const DISPLAY_A8_SURFACE: u32 = 1 << 3;
    // Bit 4: enables server to send STREAM_ACTIVATE_REPORT; we reply
    // with STREAM_REPORT (opcode 102).  spice-gtk advertises this
    // unconditionally (channel-display.c:976).
    pub const DISPLAY_STREAM_REPORT: u32 = 1 << 4;
    pub const DISPLAY_LZ4_COMPRESSION: u32 = 1 << 5;
    /// Client requests a specific image-compression scheme via
    /// `SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION` at link-up
    /// (SPICE_DISPLAY_CAP_PREF_COMPRESSION = bit 6).
    pub const DISPLAY_PREF_COMPRESSION: u32 = 1 << 6;
    /// Client supports multiple codecs in a single session;
    /// required alongside DISPLAY_CODEC_* to enable codec
    /// negotiation (SPICE_DISPLAY_CAP_MULTI_CODEC).
    pub const DISPLAY_MULTI_CODEC: u32 = 1 << 8;
    /// Client can decode MJPEG video streams
    /// (SPICE_DISPLAY_CAP_CODEC_MJPEG).
    pub const DISPLAY_CODEC_MJPEG: u32 = 1 << 9;
    /// Client can decode H.264 video streams via openh264
    /// (SPICE_DISPLAY_CAP_CODEC_H264). In [`DEFAULT_DISPLAY`];
    /// `--no-h264` leaves it out (see `link::display_channel_caps`).
    pub const DISPLAY_CODEC_H264: u32 = 1 << 11;
    /// Client sends a preferred video-codec list via
    /// `SPICE_MSGC_DISPLAY_PREFERRED_VIDEO_CODEC_TYPE` at link-up
    /// (SPICE_DISPLAY_CAP_PREF_VIDEO_CODEC_TYPE = bit 12).
    pub const DISPLAY_PREF_VIDEO_CODEC_TYPE: u32 = 1 << 12;

    // Advertise the caps that affect how the guest QXL driver
    // renders.  Without COMPOSITE the guest falls back to a
    // software path that produces far fewer display updates.
    // LZ4_COMPRESSION allows the server to choose LZ4 over Zlib
    // for static-UI regions, improving bandwidth efficiency.
    // MULTI_CODEC, CODEC_MJPEG and CODEC_H264 tell the server which
    // video codecs it may stream to us. PREF_COMPRESSION and PREF_VIDEO_CODEC_TYPE
    // let us actively steer the server's choice via the matching MSGC
    // opcodes at link-up.
    //
    // CODEC_H264 is advertised, but the display channel lists it after
    // MJPEG in its codec preference. spice-server sorts its own codec
    // list by that preference and takes the first codec the client has
    // the capability for, so a QEMU guest still streams MJPEG, avoiding
    // shakenfist/ryll#398 (its GStreamer H.264 does not decode in
    // ryll), while a server that only encodes H.264, such as andris,
    // can stream it. docs/spice-protocol.md covers the exceptions.
    pub const DEFAULT_DISPLAY: u32 = DISPLAY_SIZED_STREAM
        | DISPLAY_MONITORS_CONFIG
        | DISPLAY_COMPOSITE
        | DISPLAY_A8_SURFACE
        | DISPLAY_STREAM_REPORT
        | DISPLAY_LZ4_COMPRESSION
        | DISPLAY_PREF_COMPRESSION
        | DISPLAY_MULTI_CODEC
        | DISPLAY_CODEC_MJPEG
        | DISPLAY_CODEC_H264
        | DISPLAY_PREF_VIDEO_CODEC_TYPE;

    /// Single source of truth mapping each known display-channel
    /// capability bit *mask* to its symbolic name, for the traffic
    /// viewer (see `logging::message_names::display_cap_name`).
    ///
    /// This table, not a second hand-written match arm elsewhere, is
    /// what `display_cap_name` consumes. Entries reference the named
    /// `DISPLAY_*` constants above rather than repeating bit numbers,
    /// so a bit position can never drift out of sync between the two.
    /// A capability added above but forgotten here is caught by
    /// `logging::tests::display_cap_name_covers_default_display`,
    /// which fails if any bit set in `DEFAULT_DISPLAY` has no entry.
    pub const DISPLAY_CAP_NAMES: &[(u32, &str)] = &[
        (DISPLAY_SIZED_STREAM, "sized_stream"),
        (DISPLAY_MONITORS_CONFIG, "monitors_config"),
        (DISPLAY_COMPOSITE, "composite"),
        (DISPLAY_A8_SURFACE, "a8_surface"),
        (DISPLAY_STREAM_REPORT, "stream_report"),
        (DISPLAY_LZ4_COMPRESSION, "lz4_compression"),
        (DISPLAY_PREF_COMPRESSION, "pref_compression"),
        (DISPLAY_MULTI_CODEC, "multi_codec"),
        (DISPLAY_CODEC_MJPEG, "codec_mjpeg"),
        (DISPLAY_CODEC_H264, "codec_h264"),
        (DISPLAY_PREF_VIDEO_CODEC_TYPE, "pref_video_codec_type"),
    ];

    // Inputs channel capabilities (SPICE_INPUTS_CAP_*, protocol.h).
    /// The peer accepts
    /// [`inputs_client::KEY_SCANCODE`](super::inputs_client::KEY_SCANCODE),
    /// the raw-scancode key message, as well as
    /// [`KEY_DOWN`](super::inputs_client::KEY_DOWN) and
    /// [`KEY_UP`](super::inputs_client::KEY_UP)
    /// (`SPICE_INPUTS_CAP_KEY_SCANCODE`, the only inputs capability
    /// spice-protocol defines).
    ///
    /// This one belongs to the **server** role. spice-server sets it
    /// in its own inputs-channel word
    /// (`server/inputs-channel.cpp`, `InputsChannel::InputsChannel`)
    /// and handles the message; a client tests the *server's* word
    /// before sending a scancode (spice-gtk's
    /// `src/channel-inputs.c`, `send_key`), and spice-server never
    /// tests a client inputs capability. So a server that leaves it
    /// out tells every client to use `KEY_DOWN`/`KEY_UP` instead --
    /// which is what kerbside warns about, since it offers the
    /// capability to its own clients and needs a backend that honours
    /// it. A server-role consumer (andris) had to write the bit down
    /// itself for want of a name here (shakenfist/ryll#503).
    ///
    /// Ryll is a client and sends only `KEY_DOWN`/`KEY_UP`, so it
    /// neither needs the capability from a server nor means anything
    /// by the bit when [`DEFAULT_OTHER`] sets it on the inputs
    /// channel. That coincidence is pinned by
    /// `tests::inputs_word_still_carries_key_scancode` rather than
    /// relied on.
    pub const INPUTS_KEY_SCANCODE: u32 = 1 << 0;

    // Cursor channel capabilities: spice-protocol defines none.
    // protocol.h has an enum for every other channel's capabilities
    // and no SPICE_CURSOR_CAP_* at all, so there is nothing to name
    // here and a cursor channel's word is empty of meaning. Said
    // explicitly because the absence is otherwise indistinguishable
    // from an omission (#503).

    // Playback channel capabilities (SPICE_PLAYBACK_CAP_*,
    // protocol.h:117-122). Ryll advertises DEFAULT_PLAYBACK; a server
    // role advertises them to say what it sends.
    /// The deprecated CELT 0.5.1 codec (SPICE_PLAYBACK_CAP_CELT_0_5_1).
    pub const PLAYBACK_CELT_0_5_1: u32 = 1 << 0;
    /// `PLAYBACK_VOLUME` and `PLAYBACK_MUTE` are understood
    /// (SPICE_PLAYBACK_CAP_VOLUME). spice-server sends them only to a
    /// client with this cap.
    pub const PLAYBACK_VOLUME: u32 = 1 << 1;
    /// `PLAYBACK_LATENCY` is understood (SPICE_PLAYBACK_CAP_LATENCY).
    pub const PLAYBACK_LATENCY: u32 = 1 << 2;
    /// Opus data mode (SPICE_PLAYBACK_CAP_OPUS).
    pub const PLAYBACK_OPUS: u32 = 1 << 3;

    /// The playback word ryll advertises: Opus, which it decodes. Not
    /// CELT 0.5.1, which it cannot. A server offered neither codec
    /// falls back to raw PCM, which needs no cap. VOLUME and LATENCY
    /// are left out because ryll does not act on either message.
    pub const DEFAULT_PLAYBACK: u32 = PLAYBACK_OPUS;

    // SpiceVMC channel capabilities (SPICE_SPICEVMC_CAP_*)
    pub const SPICEVMC_LZ4: u32 = 1 << 0;

    pub const DEFAULT_SPICEVMC: u32 = SPICEVMC_LZ4;
}

/// Authentication mechanism
pub const AUTH_MECHANISM_SPICE: u32 = 1;

/// Main channel message types (server -> client)
pub mod main_server {
    pub const MIGRATE: u16 = 1;
    pub const MIGRATE_DATA: u16 = 2;
    pub const SET_ACK: u16 = 3;
    pub const PING: u16 = 4;
    pub const WAIT_FOR_CHANNELS: u16 = 5;
    pub const DISCONNECTING: u16 = 6;
    pub const NOTIFY: u16 = 7;
    // Channel-specific opcodes from enums.h SPICE_MSG_MAIN_* (101+).
    pub const MIGRATE_BEGIN: u16 = 101;
    pub const MIGRATE_CANCEL: u16 = 102;
    pub const INIT: u16 = 103;
    pub const CHANNELS_LIST: u16 = 104;
    pub const MOUSE_MODE: u16 = 105;
    pub const MULTI_MEDIA_TIME: u16 = 106;
    pub const AGENT_CONNECTED: u16 = 107;
    pub const AGENT_DISCONNECTED: u16 = 108;
    pub const AGENT_DATA: u16 = 109;
    pub const AGENT_TOKEN: u16 = 110;
    pub const MIGRATE_SWITCH_HOST: u16 = 111;
    pub const MIGRATE_END: u16 = 112;
    pub const NAME: u16 = 113;
    pub const UUID: u16 = 114;
    pub const AGENT_CONNECTED_TOKENS: u16 = 115;
    pub const MIGRATE_BEGIN_SEAMLESS: u16 = 116;
    pub const MIGRATE_DST_SEAMLESS_ACK: u16 = 117;
    pub const MIGRATE_DST_SEAMLESS_NACK: u16 = 118;
}

/// Main channel message types (client -> server)
pub mod main_client {
    pub const ACK_SYNC: u16 = 1;
    pub const ACK: u16 = 2;
    pub const PONG: u16 = 3;
    pub const MIGRATE_FLUSH_MARK: u16 = 4;
    pub const MIGRATE_DATA: u16 = 5;
    pub const DISCONNECTING: u16 = 6;
    // Channel-specific opcodes from enums.h SPICE_MSGC_MAIN_* (101+).
    pub const CLIENT_INFO: u16 = 101;
    pub const MIGRATE_CONNECTED: u16 = 102;
    pub const MIGRATE_CONNECT_ERROR: u16 = 103;
    pub const ATTACH_CHANNELS: u16 = 104;
    pub const MOUSE_MODE_REQUEST: u16 = 105;
    pub const AGENT_START: u16 = 106;
    pub const AGENT_DATA: u16 = 107;
    pub const AGENT_TOKEN: u16 = 108;
    pub const MIGRATE_END: u16 = 109;
    pub const MIGRATE_DST_DO_SEAMLESS: u16 = 110;
    pub const MIGRATE_CONNECTED_SEAMLESS: u16 = 111;
    pub const QUALITY_INDICATOR: u16 = 112;
}

/// Mouse mode constants
pub const MOUSE_MODE_SERVER: u32 = 1;
pub const MOUSE_MODE_CLIENT: u32 = 2;

/// Display channel message types (server -> client)
///
/// Values from spice-protocol/spice/enums.h SPICE_MSG_DISPLAY_*
pub mod display_server {
    pub const MODE: u16 = 101;
    pub const MARK: u16 = 102;
    pub const RESET: u16 = 103;
    pub const COPY_BITS: u16 = 104;
    pub const INVALIDATE_LIST: u16 = 105;
    pub const INVAL_ALL_PIXMAPS: u16 = 106;
    pub const INVAL_PALETTE: u16 = 107;
    pub const INVAL_ALL_PALETTES: u16 = 108;
    pub const STREAM_CREATE: u16 = 122;
    pub const STREAM_DATA: u16 = 123;
    pub const STREAM_CLIP: u16 = 124;
    pub const STREAM_DESTROY: u16 = 125;
    pub const STREAM_DESTROY_ALL: u16 = 126;

    // Draw operations (302+)
    pub const DRAW_FILL: u16 = 302;
    pub const DRAW_OPAQUE: u16 = 303;
    pub const DRAW_COPY: u16 = 304;
    pub const DRAW_BLEND: u16 = 305;
    pub const DRAW_BLACKNESS: u16 = 306;
    pub const DRAW_WHITENESS: u16 = 307;
    pub const DRAW_INVERS: u16 = 308;
    pub const DRAW_ROP3: u16 = 309;
    pub const DRAW_STROKE: u16 = 310;
    pub const DRAW_TEXT: u16 = 311;
    pub const DRAW_TRANSPARENT: u16 = 312;
    pub const DRAW_ALPHA_BLEND: u16 = 313;

    // Surface and extended display ops (314+)
    pub const SURFACE_CREATE: u16 = 314;
    pub const SURFACE_DESTROY: u16 = 315;
    pub const STREAM_DATA_SIZED: u16 = 316;
    pub const MONITORS_CONFIG: u16 = 317;
    pub const DRAW_COMPOSITE: u16 = 318;
    pub const STREAM_ACTIVATE_REPORT: u16 = 319;
    pub const GL_SCANOUT_UNIX: u16 = 320;
    pub const GL_DRAW: u16 = 321;
    pub const QUALITY_INDICATOR: u16 = 322;
    pub const GL_SCANOUT2_UNIX: u16 = 323;

    // Common
    pub const SET_ACK: u16 = 3;
    pub const PING: u16 = 4;
    pub const NOTIFY: u16 = 7;
}

/// Display channel message types (client -> server)
pub mod display_client {
    pub const INIT: u16 = 101;
    pub const STREAM_REPORT: u16 = 102;
    /// SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION (enums.h: INIT=101
    /// then STREAM_REPORT, PREFERRED_COMPRESSION, GL_DRAW_DONE,
    /// PREFERRED_VIDEO_CODEC_TYPE). Payload is a single
    /// `image_compression` u8.
    pub const PREFERRED_COMPRESSION: u16 = 103;
    /// SPICE_MSGC_DISPLAY_GL_DRAW_DONE. Not sent by ryll today
    /// (we don't advertise GL_SCANOUT); listed for opcode
    /// completeness so the gap to 105 is visible.
    pub const GL_DRAW_DONE: u16 = 104;
    /// SPICE_MSGC_DISPLAY_PREFERRED_VIDEO_CODEC_TYPE. Payload is
    /// a u8 length followed by that many `video_codec_type` u8s
    /// in preference order (spice.proto:1035-1037).
    pub const PREFERRED_VIDEO_CODEC_TYPE: u16 = 105;
    pub const ACK_SYNC: u16 = 1;
    pub const ACK: u16 = 2;
    pub const PONG: u16 = 3;
}

/// SPICE image-compression enum values
/// (`SPICE_IMAGE_COMPRESSION_*` in enums.h). Used as the payload
/// of `SPICE_MSGC_DISPLAY_PREFERRED_COMPRESSION`.
pub mod image_compression {
    pub const INVALID: u8 = 0;
    pub const OFF: u8 = 1;
    pub const AUTO_GLZ: u8 = 2;
    pub const AUTO_LZ: u8 = 3;
    pub const QUIC: u8 = 4;
    pub const GLZ: u8 = 5;
    pub const LZ: u8 = 6;
    pub const LZ4: u8 = 7;
}

/// Input channel message types (client -> server)
pub mod inputs_client {
    pub const KEY_DOWN: u16 = 101;
    pub const KEY_UP: u16 = 102;
    pub const KEY_MODIFIERS: u16 = 103;
    pub const KEY_SCANCODE: u16 = 104;
    pub const MOUSE_MOTION: u16 = 111;
    pub const MOUSE_POSITION: u16 = 112;
    pub const MOUSE_PRESS: u16 = 113;
    pub const MOUSE_RELEASE: u16 = 114;
    // Common-channel client messages, enums.h:436-438 (SPICE_MSGC_ACK_SYNC
    // onwards). These are the same on every channel.
    pub const ACK_SYNC: u16 = 1;
    pub const ACK: u16 = 2;
    pub const PONG: u16 = 3;
}

/// Input channel message types (server -> client)
pub mod inputs_server {
    pub const INIT: u16 = 101;
    pub const KEY_MODIFIERS: u16 = 102;
    pub const MOUSE_MOTION_ACK: u16 = 111;
    pub const SET_ACK: u16 = 3;
    pub const PING: u16 = 4;
    pub const NOTIFY: u16 = 7;
}

/// Cursor channel message types (server -> client)
pub mod cursor_server {
    pub const INIT: u16 = 101;
    pub const RESET: u16 = 102;
    pub const SET: u16 = 103;
    pub const MOVE: u16 = 104;
    pub const HIDE: u16 = 105;
    pub const TRAIL: u16 = 106;
    pub const INVALIDATE_ONE: u16 = 107;
    pub const INVALIDATE_ALL: u16 = 108;
    pub const SET_ACK: u16 = 3;
    pub const PING: u16 = 4;
    pub const NOTIFY: u16 = 7;
}

/// Cursor channel message types (client -> server)
pub mod cursor_client {
    pub const ACK_SYNC: u16 = 1;
    pub const ACK: u16 = 2;
    pub const PONG: u16 = 3;
}

pub mod playback_server {
    pub const DATA: u16 = 101;
    pub const MODE: u16 = 102;
    pub const START: u16 = 103;
    pub const STOP: u16 = 104;
    pub const VOLUME: u16 = 105;
    pub const MUTE: u16 = 106;
    pub const LATENCY: u16 = 107;
    pub const SET_ACK: u16 = 3;
    pub const PING: u16 = 4;
    pub const NOTIFY: u16 = 7;
}

/// Playback data mode, a `u16` in `PLAYBACK_MODE`
/// (SPICE_AUDIO_DATA_MODE_* in enums.h:377-384).
pub mod audio_data_mode {
    pub const INVALID: u16 = 0;
    /// Interleaved signed 16-bit little-endian PCM.
    pub const RAW: u16 = 1;
    /// CELT 0.5.1, deprecated in spice-protocol.
    pub const CELT_0_5_1: u16 = 2;
    pub const OPUS: u16 = 3;
}

/// Playback sample format, a `u16` in `PLAYBACK_START`
/// (SPICE_AUDIO_FMT_* in enums.h:386-391).
pub mod audio_fmt {
    pub const INVALID: u16 = 0;
    /// Signed 16-bit samples.
    pub const S16: u16 = 1;
}

/// SpiceVMC channel message types (server -> client)
///
/// Used by usbredir (type 9), port (type 10), and webdav (type 11) channels.
/// Values from spice-protocol/spice/enums.h SPICE_MSG_SPICEVMC_*
pub mod spicevmc_server {
    pub const DATA: u16 = 101;
    pub const COMPRESSED_DATA: u16 = 102;
    pub const SET_ACK: u16 = 3;
    pub const PING: u16 = 4;
    pub const NOTIFY: u16 = 7;
}

/// SpiceVMC channel message types (client -> server)
pub mod spicevmc_client {
    pub const DATA: u16 = 101;
    pub const COMPRESSED_DATA: u16 = 102;
    pub const ACK_SYNC: u16 = 1;
    pub const ACK: u16 = 2;
    pub const PONG: u16 = 3;
}

/// Port channel message types (server -> client)
///
/// Used by port (type 10) and webdav (type 11) channels, which carry
/// these on top of the SpiceVMC set; usbredir (type 9) does not. Values
/// from spice-protocol/spice/enums.h SPICE_MSG_PORT_*
pub mod port_server {
    /// Sent once as the channel connects: the port's name and whether
    /// the guest side is open.
    pub const INIT: u16 = 201;
    /// The guest opened or closed the port.
    pub const EVENT: u16 = 202;
}

/// Port channel message types (client -> server)
///
/// Values from spice-protocol/spice/enums.h SPICE_MSGC_PORT_*
pub mod port_client {
    pub const EVENT: u16 = 201;
}

/// Image compression types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ImageType {
    Pixmap = 0,
    Quic = 1,
    LzPalette = 100,
    LzRgb = 101,
    GlzRgb = 102,
    FromCache = 103,
    Surface = 104,
    Jpeg = 105,
    FromCacheLossless = 106,
    ZlibGlzRgb = 107,
    JpegAlpha = 108,
    Lz4 = 109,
}

#[allow(dead_code)]
pub const IMAGE_FLAGS_CACHE_ME: u8 = 1 << 0;

/// The image replaces a lossy entry already cached under its id with
/// this lossless copy. spice-server sets it instead of CACHE_ME when a
/// draw needs lossless pixels and the cached ones are lossy.
pub const IMAGE_FLAGS_CACHE_REPLACE_ME: u8 = 1 << 2;

impl ImageType {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(ImageType::Pixmap),
            1 => Some(ImageType::Quic),
            100 => Some(ImageType::LzPalette),
            101 => Some(ImageType::LzRgb),
            102 => Some(ImageType::GlzRgb),
            103 => Some(ImageType::FromCache),
            104 => Some(ImageType::Surface),
            105 => Some(ImageType::Jpeg),
            106 => Some(ImageType::FromCacheLossless),
            107 => Some(ImageType::ZlibGlzRgb),
            108 => Some(ImageType::JpegAlpha),
            109 => Some(ImageType::Lz4),
            _ => None,
        }
    }
}

/// Keyboard modifier flags
#[allow(dead_code)]
pub mod keyboard_modifiers {
    pub const SCROLL_LOCK: u16 = 1 << 0;
    pub const NUM_LOCK: u16 = 1 << 1;
    pub const CAPS_LOCK: u16 = 1 << 2;
}

/// Mouse button ids (SPICE_MOUSE_BUTTON_* in enums.h:332-343): the
/// `button` of `MOUSE_PRESS` and `MOUSE_RELEASE`. Not the masks in
/// [`mouse_buttons`], which the `buttons_state` fields carry.
pub mod mouse_button_id {
    pub const INVALID: u8 = 0;
    pub const LEFT: u8 = 1;
    pub const MIDDLE: u8 = 2;
    pub const RIGHT: u8 = 3;
    pub const UP: u8 = 4;
    pub const DOWN: u8 = 5;
    pub const SIDE: u8 = 6;
    pub const EXTRA: u8 = 7;
}

/// Mouse button flags
pub mod mouse_buttons {
    pub const LEFT: u32 = 1 << 0;
    pub const MIDDLE: u32 = 1 << 1;
    pub const RIGHT: u32 = 1 << 2;
    pub const UP: u32 = 1 << 3;
    pub const DOWN: u32 = 1 << 4;
}

/// Raster-operation descriptors (SPICE_ROPD_* in enums.h).
///
/// Draw ops carry a u16 bitfield describing how the source,
/// brush, and destination combine. Modern QXL almost always
/// emits OP_PUT (overwrite destination).
pub mod ropd {
    pub const INVERS_SRC: u16 = 1 << 0;
    pub const INVERS_BRUSH: u16 = 1 << 1;
    pub const INVERS_DEST: u16 = 1 << 2;
    pub const OP_PUT: u16 = 1 << 3;
    pub const OP_OR: u16 = 1 << 4;
    pub const OP_AND: u16 = 1 << 5;
    pub const OP_XOR: u16 = 1 << 6;
    pub const OP_BLACKNESS: u16 = 1 << 7;
    pub const OP_WHITENESS: u16 = 1 << 8;
    pub const OP_INVERS: u16 = 1 << 9;
    pub const INVERS_RES: u16 = 1 << 10;
}

/// Brush-type tag (SPICE_BRUSH_TYPE_* in enums.h).
pub mod brush {
    pub const NONE: u8 = 0;
    pub const SOLID: u8 = 1;
    pub const PATTERN: u8 = 2;
}

/// Clip type (SPICE_CLIP_TYPE_* in enums.h:130-136).
pub mod clip_type {
    pub const NONE: u8 = 0;
    pub const RECTS: u8 = 1;
}

/// Bitmap pixel format (SPICE_BITMAP_FMT_* in enums.h:216-229).
pub mod bitmap_fmt {
    pub const INVALID: u8 = 0;
    pub const BIT1_LE: u8 = 1;
    pub const BIT1_BE: u8 = 2;
    pub const BIT4_LE: u8 = 3;
    pub const BIT4_BE: u8 = 4;
    pub const BIT8: u8 = 5;
    pub const BIT16: u8 = 6;
    pub const BIT24: u8 = 7;
    pub const BIT32: u8 = 8;
    pub const RGBA: u8 = 9;
    pub const BIT8_A: u8 = 10;
}

/// Bitmap flags (SPICE_BITMAP_FLAGS_* in enums.h:232-237).
pub mod bitmap_flags {
    pub const PAL_CACHE_ME: u8 = 1 << 0;
    pub const PAL_FROM_CACHE: u8 = 1 << 1;
    pub const TOP_DOWN: u8 = 1 << 2;
    pub const MASK: u8 = 0x7;
}

/// JPEG_ALPHA image flags (SPICE_JPEG_ALPHA_FLAGS_* in enums.h).
pub mod jpeg_alpha_flags {
    /// The alpha rows are top-down. The JPEG's rows always are.
    pub const TOP_DOWN: u8 = 1 << 0;
}

/// Surface pixel format (SPICE_SURFACE_FMT_* in enums.h:292-301).
pub mod surface_fmt {
    pub const INVALID: u32 = 0;
    pub const FMT_1_A: u32 = 1;
    pub const FMT_8_A: u32 = 8;
    pub const FMT_16_555: u32 = 16;
    pub const FMT_32_XRGB: u32 = 32;
    pub const FMT_16_565: u32 = 80;
    pub const FMT_32_ARGB: u32 = 96;
}

/// Stream flags (SPICE_STREAM_FLAGS_* in enums.h:157-160).
pub mod stream_flags {
    pub const TOP_DOWN: u8 = 1 << 0;
    pub const MASK: u8 = 0x1;
}

/// Image scale mode (SPICE_IMAGE_SCALE_MODE_* in enums.h:246-251).
pub mod image_scale_mode {
    pub const INTERPOLATE: u8 = 0;
    pub const NEAREST: u8 = 1;
}

/// Mask flags (SPICE_MASK_FLAGS_* in enums.h:171-174).
pub mod mask_flags {
    pub const INVERS: u8 = 1 << 0;
    pub const MASK: u8 = 0x1;
}

/// Cursor type (SPICE_CURSOR_TYPE_* in enums.h:357-366).
pub mod cursor_type {
    pub const ALPHA: u8 = 0;
    pub const MONO: u8 = 1;
    pub const COLOR4: u8 = 2;
    pub const COLOR8: u8 = 3;
    pub const COLOR16: u8 = 4;
    pub const COLOR24: u8 = 5;
    pub const COLOR32: u8 = 6;
}

/// Cursor flags (SPICE_CURSOR_FLAGS_* in enums.h:369-375).
pub mod cursor_flags {
    /// There is no cursor shape; no `CursorHeader` follows.
    pub const NONE: u16 = 1 << 0;
    pub const CACHE_ME: u16 = 1 << 1;
    pub const FROM_CACHE: u16 = 1 << 2;
    pub const MASK: u16 = 0x7;
}

/// Guest agent (vdagent) protocol constants, from spice-protocol's
/// `spice/vd_agent.h`. Each value cites its line there.
///
/// These keep their C names: the header's message types, capability bits
/// and clipboard types share words (`CLIPBOARD` is a message, a capability
/// and a family of types), and the prefixes keep them apart.
pub mod vd_agent {
    /// `VDAgentMessage.protocol` (vd_agent.h:60).
    pub const VD_AGENT_PROTOCOL: u32 = 1;
    /// Largest agent data chunk (vd_agent.h:61).
    pub const VD_AGENT_MAX_DATA_SIZE: u32 = 2048;

    // `VDAgentMessage.type` (vd_agent.h:69-123).
    pub const VD_AGENT_MOUSE_STATE: u32 = 1; // vd_agent.h:73
    pub const VD_AGENT_MONITORS_CONFIG: u32 = 2; // vd_agent.h:78
    pub const VD_AGENT_REPLY: u32 = 3; // vd_agent.h:82
    pub const VD_AGENT_CLIPBOARD: u32 = 4; // vd_agent.h:87
    pub const VD_AGENT_DISPLAY_CONFIG: u32 = 5; // vd_agent.h:92
    pub const VD_AGENT_ANNOUNCE_CAPABILITIES: u32 = 6; // vd_agent.h:94
    pub const VD_AGENT_CLIPBOARD_GRAB: u32 = 7; // vd_agent.h:100
    pub const VD_AGENT_CLIPBOARD_REQUEST: u32 = 8; // vd_agent.h:105
    pub const VD_AGENT_CLIPBOARD_RELEASE: u32 = 9; // vd_agent.h:107
    pub const VD_AGENT_FILE_XFER_START: u32 = 10; // vd_agent.h:109
    pub const VD_AGENT_FILE_XFER_STATUS: u32 = 11; // vd_agent.h:111
    pub const VD_AGENT_FILE_XFER_DATA: u32 = 12; // vd_agent.h:113
    pub const VD_AGENT_CLIENT_DISCONNECTED: u32 = 13; // vd_agent.h:115
    pub const VD_AGENT_MAX_CLIPBOARD: u32 = 14; // vd_agent.h:117
    pub const VD_AGENT_AUDIO_VOLUME_SYNC: u32 = 15; // vd_agent.h:119
    pub const VD_AGENT_GRAPHICS_DEVICE_INFO: u32 = 16; // vd_agent.h:121

    // `VDAgentMonitorsConfig.flags` (vd_agent.h:206-209).
    pub const VD_AGENT_CONFIG_MONITORS_FLAG_USE_POS: u32 = 1 << 0; // vd_agent.h:207
    pub const VD_AGENT_CONFIG_MONITORS_FLAG_PHYSICAL_SIZE: u32 = 1 << 1; // vd_agent.h:208

    // `VDAgentReply.error` (vd_agent.h:266-269). Success is 1, not 0.
    pub const VD_AGENT_SUCCESS: u32 = 1; // vd_agent.h:267
    pub const VD_AGENT_ERROR: u32 = 2; // vd_agent.h:268

    // Clipboard data types (vd_agent.h:280-293).
    pub const VD_AGENT_CLIPBOARD_NONE: u32 = 0; // vd_agent.h:281
    pub const VD_AGENT_CLIPBOARD_UTF8_TEXT: u32 = 1; // vd_agent.h:282
    pub const VD_AGENT_CLIPBOARD_IMAGE_PNG: u32 = 2; // vd_agent.h:283
    pub const VD_AGENT_CLIPBOARD_IMAGE_BMP: u32 = 3; // vd_agent.h:284
    pub const VD_AGENT_CLIPBOARD_IMAGE_TIFF: u32 = 4; // vd_agent.h:285
    pub const VD_AGENT_CLIPBOARD_IMAGE_JPG: u32 = 5; // vd_agent.h:286
    pub const VD_AGENT_CLIPBOARD_FILE_LIST: u32 = 6; // vd_agent.h:292

    // Clipboard selections, a `uint8_t` on the wire (vd_agent.h:295-299).
    pub const VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD: u8 = 0; // vd_agent.h:296
    pub const VD_AGENT_CLIPBOARD_SELECTION_PRIMARY: u8 = 1; // vd_agent.h:297
    pub const VD_AGENT_CLIPBOARD_SELECTION_SECONDARY: u8 = 2; // vd_agent.h:298

    // Capability bit indices (vd_agent.h:367-397).
    pub const VD_AGENT_CAP_MOUSE_STATE: u32 = 0; // vd_agent.h:368
    pub const VD_AGENT_CAP_MONITORS_CONFIG: u32 = 1; // vd_agent.h:369
    pub const VD_AGENT_CAP_REPLY: u32 = 2; // vd_agent.h:370
    pub const VD_AGENT_CAP_CLIPBOARD: u32 = 3; // vd_agent.h:371
    pub const VD_AGENT_CAP_DISPLAY_CONFIG: u32 = 4; // vd_agent.h:372
    pub const VD_AGENT_CAP_CLIPBOARD_BY_DEMAND: u32 = 5; // vd_agent.h:373
    pub const VD_AGENT_CAP_CLIPBOARD_SELECTION: u32 = 6; // vd_agent.h:374
    pub const VD_AGENT_CAP_SPARSE_MONITORS_CONFIG: u32 = 7; // vd_agent.h:375
    pub const VD_AGENT_CAP_GUEST_LINEEND_LF: u32 = 8; // vd_agent.h:376
    pub const VD_AGENT_CAP_GUEST_LINEEND_CRLF: u32 = 9; // vd_agent.h:377
    pub const VD_AGENT_CAP_MAX_CLIPBOARD: u32 = 10; // vd_agent.h:378
    pub const VD_AGENT_CAP_AUDIO_VOLUME_SYNC: u32 = 11; // vd_agent.h:379
    pub const VD_AGENT_CAP_MONITORS_CONFIG_POSITION: u32 = 12; // vd_agent.h:380
    pub const VD_AGENT_CAP_FILE_XFER_DISABLED: u32 = 13; // vd_agent.h:381
    pub const VD_AGENT_CAP_FILE_XFER_DETAILED_ERRORS: u32 = 14; // vd_agent.h:382
    pub const VD_AGENT_CAP_GRAPHICS_DEVICE_INFO: u32 = 15; // vd_agent.h:383
    pub const VD_AGENT_CAP_CLIPBOARD_NO_RELEASE_ON_REGRAB: u32 = 16; // vd_agent.h:384
    pub const VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL: u32 = 17; // vd_agent.h:385
    pub const VD_AGENT_CAP_MONITORS_PHYSICAL_SIZE: u32 = 18; // vd_agent.h:395
}

/// Notify severity levels
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u32)]
pub enum NotifySeverity {
    Info = 0,
    Warn = 1,
    Error = 2,
}

impl NotifySeverity {
    pub fn from_u32(value: u32) -> Self {
        match value {
            0 => NotifySeverity::Info,
            1 => NotifySeverity::Warn,
            2 => NotifySeverity::Error,
            _ => NotifySeverity::Info,
        }
    }
}

/// SPICE notify-visibility levels
/// (`SPICE_NOTIFY_VISIBILITY_LOW/MEDIUM/HIGH` in protocol.h).
/// The wire format encodes this as a u32.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u32)]
pub enum SpiceVisibility {
    Low = 0,
    Medium = 1,
    High = 2,
}

impl SpiceVisibility {
    /// Return the variant for a wire value, or `None` for any
    /// value outside 0–2.
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            0 => Some(SpiceVisibility::Low),
            1 => Some(SpiceVisibility::Medium),
            2 => Some(SpiceVisibility::High),
            _ => None,
        }
    }

    /// Human-readable lowercase name used in log output and
    /// bug-report JSON.
    pub fn name(&self) -> &'static str {
        match self {
            SpiceVisibility::Low => "low",
            SpiceVisibility::Medium => "medium",
            SpiceVisibility::High => "high",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_fmt_values_match_enums_h() {
        // enums.h:225-226. Easy to misread: 8 is 32BIT and 9 is RGBA.
        assert_eq!(bitmap_fmt::BIT32, 8);
        assert_eq!(bitmap_fmt::RGBA, 9);
    }

    #[test]
    fn vd_agent_reply_values_match_vd_agent_h() {
        // vd_agent.h:266-269. Success is 1: ryll#473 treated 0 as success.
        assert_eq!(vd_agent::VD_AGENT_SUCCESS, 1);
        assert_eq!(vd_agent::VD_AGENT_ERROR, 2);
    }

    #[test]
    fn vd_agent_message_types_match_vd_agent_h() {
        use vd_agent::*;
        // vd_agent.h:69-123, numbered from VD_AGENT_MOUSE_STATE = 1.
        assert_eq!(VD_AGENT_MOUSE_STATE, 1);
        assert_eq!(VD_AGENT_MONITORS_CONFIG, 2);
        assert_eq!(VD_AGENT_REPLY, 3);
        assert_eq!(VD_AGENT_CLIPBOARD, 4);
        assert_eq!(VD_AGENT_DISPLAY_CONFIG, 5);
        assert_eq!(VD_AGENT_ANNOUNCE_CAPABILITIES, 6);
        assert_eq!(VD_AGENT_CLIPBOARD_GRAB, 7);
        assert_eq!(VD_AGENT_CLIPBOARD_REQUEST, 8);
        assert_eq!(VD_AGENT_CLIPBOARD_RELEASE, 9);

        // Regression for PR 31: ANNOUNCE_CAPABILITIES used to be 1,
        // which collided with VD_AGENT_MOUSE_STATE. The server would
        // dispatch our capabilities announcement to its mouse-state
        // handler.
        assert_ne!(
            VD_AGENT_ANNOUNCE_CAPABILITIES, VD_AGENT_MOUSE_STATE,
            "ANNOUNCE_CAPABILITIES (6) must not collide with MOUSE_STATE (1)"
        );
    }

    #[test]
    fn vd_agent_capability_bits_match_vd_agent_h() {
        // vd_agent.h:367-397, numbered from VD_AGENT_CAP_MOUSE_STATE = 0.
        assert_eq!(vd_agent::VD_AGENT_CAP_CLIPBOARD_BY_DEMAND, 5);
        assert_eq!(vd_agent::VD_AGENT_CAP_CLIPBOARD_SELECTION, 6);
        assert_eq!(vd_agent::VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL, 17);
        assert_eq!(vd_agent::VD_AGENT_CAP_MONITORS_PHYSICAL_SIZE, 18);
    }

    #[test]
    fn cursor_and_mouse_values_match_enums_h() {
        assert_eq!(cursor_type::ALPHA, 0);
        assert_eq!(cursor_type::COLOR24, 5);
        assert_eq!(cursor_type::COLOR32, 6);
        assert_eq!(cursor_flags::NONE, 1);
        assert_eq!(cursor_flags::CACHE_ME, 2);
        assert_eq!(cursor_flags::FROM_CACHE, 4);
        assert_eq!(mouse_button_id::LEFT, 1);
        assert_eq!(mouse_button_id::RIGHT, 3);
        assert_eq!(mouse_button_id::DOWN, 5);
    }

    #[test]
    fn playback_values_match_spice_protocol() {
        // protocol.h:117-122, bits numbered from CELT_0_5_1 = 0.
        assert_eq!(capabilities::PLAYBACK_CELT_0_5_1, 1 << 0);
        assert_eq!(capabilities::PLAYBACK_VOLUME, 1 << 1);
        assert_eq!(capabilities::PLAYBACK_LATENCY, 1 << 2);
        assert_eq!(capabilities::PLAYBACK_OPUS, 1 << 3);
        // enums.h:377-391, numbered from INVALID = 0.
        assert_eq!(audio_data_mode::INVALID, 0);
        assert_eq!(audio_data_mode::RAW, 1);
        assert_eq!(audio_data_mode::CELT_0_5_1, 2);
        assert_eq!(audio_data_mode::OPUS, 3);
        assert_eq!(audio_fmt::INVALID, 0);
        assert_eq!(audio_fmt::S16, 1);
    }

    #[test]
    fn inputs_word_still_carries_key_scancode() {
        // protocol.h's `SPICE_INPUTS_CAP_KEY_SCANCODE` is the first and
        // only member of its enum, so the capability is bit 0.
        assert_eq!(capabilities::INPUTS_KEY_SCANCODE, 1);
        // The word ryll sends on the inputs channel sets that bit.
        // Nothing reads it -- spice-server advertises the capability
        // rather than testing a client's copy, and ryll sends only
        // KEY_DOWN/KEY_UP -- so this pins a coincidence rather than a
        // requirement: DEFAULT_OTHER carries main's bit 0
        // (SEMI_SEAMLESS_MIGRATE) and the inputs channel reuses the
        // word. Asserted so that the coincidence is stated where a
        // change to DEFAULT_OTHER will see it, rather than left in a
        // comment for a reader to rediscover from two bit numbers
        // (#503).
        assert_ne!(
            crate::link::default_channel_caps(ChannelType::Inputs)
                & capabilities::INPUTS_KEY_SCANCODE,
            0,
            "DEFAULT_OTHER no longer sets inputs bit 0. Ryll means nothing by it, so that is \
             fine: delete this assertion and the note on INPUTS_KEY_SCANCODE"
        );
    }

    #[test]
    fn common_client_message_values_match_enums_h() {
        assert_eq!(inputs_client::ACK_SYNC, 1);
        assert_eq!(inputs_client::ACK, 2);
        assert_eq!(inputs_client::PONG, 3);
    }

    #[test]
    fn spice_error_to_u32_round_trips() {
        // Every defined code must survive to_u32 -> from_u32. The
        // unmapped-value fallback of from_u32 (-> Error) is deliberately
        // not part of this round-trip contract.
        for err in [
            SpiceError::Ok,
            SpiceError::Error,
            SpiceError::InvalidMagic,
            SpiceError::InvalidData,
            SpiceError::VersionMismatch,
            SpiceError::NeedSecured,
            SpiceError::NeedUnsecured,
            SpiceError::PermissionDenied,
            SpiceError::BadConnectionId,
            SpiceError::ChannelUnavailable,
        ] {
            assert_eq!(SpiceError::from_u32(err.to_u32()), err);
        }
    }

    #[test]
    fn spice_visibility_from_u32_round_trips() {
        assert_eq!(SpiceVisibility::from_u32(0), Some(SpiceVisibility::Low));
        assert_eq!(SpiceVisibility::from_u32(1), Some(SpiceVisibility::Medium));
        assert_eq!(SpiceVisibility::from_u32(2), Some(SpiceVisibility::High));
        assert_eq!(SpiceVisibility::from_u32(99), None);
    }

    #[test]
    fn display_stream_destroy_all_opcode_pinned() {
        // The opcode value is defined in spice-protocol/spice/enums.h:497
        // and any drift would silently break ryll's handler. The opcode
        // is also exercised end-to-end via display.rs's match arm — this
        // assertion is just the constant-value backstop.
        assert_eq!(display_server::STREAM_DESTROY_ALL, 126);
    }

    #[test]
    fn display_pref_message_opcodes_pinned() {
        // PREFERRED_COMPRESSION is the third entry in the
        // SPICE_MSGC_DISPLAY_* enum starting at INIT=101;
        // PREFERRED_VIDEO_CODEC_TYPE is the fifth. Counted from
        // spice-protocol/spice/enums.h:523-530: 101=INIT, 102=STREAM_REPORT,
        // 103=PREFERRED_COMPRESSION, 104=GL_DRAW_DONE,
        // 105=PREFERRED_VIDEO_CODEC_TYPE. Any drift here silently breaks
        // server-side preference handling — the server would reject the
        // message and we would log nothing client-side.
        assert_eq!(display_client::PREFERRED_COMPRESSION, 103);
        assert_eq!(display_client::GL_DRAW_DONE, 104);
        assert_eq!(display_client::PREFERRED_VIDEO_CODEC_TYPE, 105);
    }

    #[test]
    fn display_pref_capabilities_pinned() {
        // SPICE_DISPLAY_CAP_PREF_COMPRESSION is bit 6 and
        // SPICE_DISPLAY_CAP_PREF_VIDEO_CODEC_TYPE is bit 12 in
        // spice-protocol/spice/protocol.h:137-153 (zero-indexed list:
        // SIZED_STREAM=0 ... PREF_COMPRESSION=6 ... PREF_VIDEO_CODEC_TYPE=12).
        // Drift here would cause the server to silently ignore our preference
        // messages because the cap negotiation would have rejected them.
        assert_eq!(capabilities::DISPLAY_PREF_COMPRESSION, 1 << 6);
        assert_eq!(capabilities::DISPLAY_PREF_VIDEO_CODEC_TYPE, 1 << 12);
        assert_eq!(
            capabilities::DEFAULT_DISPLAY & capabilities::DISPLAY_PREF_COMPRESSION,
            capabilities::DISPLAY_PREF_COMPRESSION,
        );
        assert_eq!(
            capabilities::DEFAULT_DISPLAY & capabilities::DISPLAY_PREF_VIDEO_CODEC_TYPE,
            capabilities::DISPLAY_PREF_VIDEO_CODEC_TYPE,
        );
    }

    #[test]
    fn image_compression_auto_glz_value_pinned() {
        // AUTO_GLZ is the value the link-up PREFERRED_COMPRESSION message
        // sends (changed from AUTO_LZ after session 006 showed AUTO_LZ
        // disabled server-side GLZ entirely, costing 25% bandwidth on a
        // UI-heavy workload). If this drifts we'd be asking the server for
        // the wrong scheme without any wire-level error. Value from
        // spice-protocol/spice/enums.h:196-203 (INVALID=0, OFF=1,
        // AUTO_GLZ=2, AUTO_LZ=3, QUIC=4, GLZ=5, LZ=6, LZ4=7).
        assert_eq!(image_compression::AUTO_GLZ, 2);
    }
}
