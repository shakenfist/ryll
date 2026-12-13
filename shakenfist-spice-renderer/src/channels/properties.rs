//! Generated-input properties over every channel's message dispatch.
//!
//! A channel handler is handed a `(msg_type, payload)` pair the server
//! chose, and the only thing standing between a malformed body and the
//! rest of the client is that handler's own refusals. The per-fix unit
//! tests beside each refusal prove the fix; these properties are the
//! guard that notices the *next* one, on an arm nobody has written a
//! test for yet.
//!
//! Three properties per channel -- the first of them asserted twice,
//! once over the real opcode list and once over an arbitrary `u16` --
//! plus two pieces of evidence that they are not vacuous:
//!
//! * **No panic.** Any `(msg_type, payload)` through the handler
//!   returns. `Err` is fine -- several arms end the channel on a
//!   malformed body, and that is the designed behaviour -- but an
//!   unwind is not.
//! * **Liveness.** After a sequence of arbitrary messages that the
//!   channel accepted, it still answers a well-formed `PING` with the
//!   matching `PONG` bytes. A handler that accepted junk and then
//!   wedged its own state fails here rather than silently.
//! * **Framing.** The same arbitrary messages, written as *framed*
//!   bytes to the channel's socket and read back by the channel's own
//!   read loop, so `ReceiveBuffer`'s header parsing and body
//!   accumulation are covered rather than bypassed.
//!
//! The evidence that the strategies reach real arms rather than the
//! catch-all is two tests per channel. The first asserts that the
//! opcode list this module sweeps is exactly the set the protocol crate
//! has a name for, so the opcodes driven are the opcodes dispatched.
//! The second drives every one of them against a fixed corpus of
//! bodies and counts how many *refuse* at least one body: every
//! channel's catch-all logs the opcode and returns `Ok`, so an `Err`
//! can only have come from a named arm. That count is a lower bound on
//! arm coverage measured by construction, not by luck.
//!
//! The allocation property lives in `tests/handler_allocation.rs`, not
//! here: it needs a counting `#[global_allocator]`, which replaces the
//! allocator for a whole test binary, and this crate's unit-test binary
//! holds every other test in the crate.
//!
//! The last section of this file is narrower than the rest: five
//! properties the inventory wrote out by hand, each about one channel
//! and one resource rather than about every channel's dispatch. They
//! are here rather than beside their fixes because the fixes' own unit
//! tests prove the fix and these assert the bound, generically, over
//! inputs nobody chose. Each names its inventory item number.

use std::io::Write as _;
use std::sync::{Arc, Mutex};

use proptest::prelude::*;
use shakenfist_spice_protocol::constants::{
    cursor_server, display_client, display_server, inputs_server, main_client, main_server,
    playback_server, stream_flags,
};
use shakenfist_spice_protocol::logging::message_names;
use shakenfist_spice_protocol::messages::{
    make_message, ChannelsList, Clip, DrawBase, DrawCopyBuilder, ImageDescriptor, ImagePayload,
    Ping, Pong, ReceiveBuffer, Rect, SpiceImage, StreamActivateReport, StreamCreate, StreamData,
    StreamDataHeader, WireType,
};
use shakenfist_spice_protocol::ImageType;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::test_support::{loopback, HarnessDispatch, NullTraffic, TestChannelPeers};
use super::{ChannelEvent, MAX_MESSAGE_BODY};

/// Cases per generated-input property.
///
/// The budget is set by what a case costs rather than by how much
/// search it buys: every case builds a channel, and building one binds
/// a `127.0.0.1` listener, connects and accepts. At 64 cases the four
/// generated properties on seven channels come to roughly 1 800 socket
/// pairs, which measures as a couple of seconds against a suite that
/// already runs for minutes. The arms themselves are reached by the
/// deterministic sweep and by `select`-ing from the real opcode list,
/// not by case count, so buying more cases here would mostly re-test
/// the unknown-opcode arm. More inputs are bought in the nightly fuzz
/// lane instead, where a case does not cost a socket pair.
const PROPTEST_CASES: u32 = 64;

/// How long any single handler call, or a whole read loop, is allowed.
///
/// Generously above anything a handler should take, so a hang is a
/// failure with a name rather than a suite that never finishes.
const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long the liveness property waits for the channel's peer to go
/// quiet before deciding the reply it wanted never came.
///
/// A reply is already in the socket's buffer by the time the handler
/// returns -- a loopback write completes into the reader's buffer -- so
/// this is only ever paid by a case that is about to fail.
const PEER_QUIET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long [`peer_drain`] waits for more before calling a socket
/// drained.
///
/// Every byte it collects was written by a call that has already
/// returned, so this waits on the IO driver and never on the channel.
/// Far below [`PEER_QUIET_TIMEOUT`] because a drain has no needle to
/// return early on: it is added to every call.
const PEER_DRAIN_QUIET: std::time::Duration = std::time::Duration::from_secs(1);

/// The name every `message_names::*` function returns for an opcode it
/// has no name for. The same string `OpcodeCounters` keys on.
const UNKNOWN_OPCODE_NAME: &str = "unknown";

/// The seven base server opcodes every SPICE channel carries
/// (`SPICE_MSG_BASE_LAST` is 7 and channel-specific opcodes start at
/// 101), so every channel's sweep includes them.
const COMMON_SERVER_OPCODES: &[u16] = &[
    main_server::MIGRATE,
    main_server::MIGRATE_DATA,
    main_server::SET_ACK,
    main_server::PING,
    main_server::WAIT_FOR_CHANNELS,
    main_server::DISCONNECTING,
    main_server::NOTIFY,
];

/// The main channel's own server opcodes, from `main_server`.
const MAIN_SERVER_OPCODES: &[u16] = &[
    main_server::MIGRATE_BEGIN,
    main_server::MIGRATE_CANCEL,
    main_server::INIT,
    main_server::CHANNELS_LIST,
    main_server::MOUSE_MODE,
    main_server::MULTI_MEDIA_TIME,
    main_server::AGENT_CONNECTED,
    main_server::AGENT_DISCONNECTED,
    main_server::AGENT_DATA,
    main_server::AGENT_TOKEN,
    main_server::MIGRATE_SWITCH_HOST,
    main_server::MIGRATE_END,
    main_server::NAME,
    main_server::UUID,
    main_server::AGENT_CONNECTED_TOKENS,
    main_server::MIGRATE_BEGIN_SEAMLESS,
    main_server::MIGRATE_DST_SEAMLESS_ACK,
    main_server::MIGRATE_DST_SEAMLESS_NACK,
];

/// The display channel's own server opcodes, from `display_server`.
const DISPLAY_SERVER_OPCODES: &[u16] = &[
    display_server::MODE,
    display_server::MARK,
    display_server::RESET,
    display_server::COPY_BITS,
    display_server::INVALIDATE_LIST,
    display_server::INVAL_ALL_PIXMAPS,
    display_server::INVAL_PALETTE,
    display_server::INVAL_ALL_PALETTES,
    display_server::STREAM_CREATE,
    display_server::STREAM_DATA,
    display_server::STREAM_CLIP,
    display_server::STREAM_DESTROY,
    display_server::STREAM_DESTROY_ALL,
    display_server::DRAW_FILL,
    display_server::DRAW_OPAQUE,
    display_server::DRAW_COPY,
    display_server::DRAW_BLEND,
    display_server::DRAW_BLACKNESS,
    display_server::DRAW_WHITENESS,
    display_server::DRAW_INVERS,
    display_server::DRAW_ROP3,
    display_server::DRAW_STROKE,
    display_server::DRAW_TEXT,
    display_server::DRAW_TRANSPARENT,
    display_server::DRAW_ALPHA_BLEND,
    display_server::SURFACE_CREATE,
    display_server::SURFACE_DESTROY,
    display_server::STREAM_DATA_SIZED,
    display_server::MONITORS_CONFIG,
    display_server::DRAW_COMPOSITE,
    display_server::STREAM_ACTIVATE_REPORT,
    display_server::GL_SCANOUT_UNIX,
    display_server::GL_DRAW,
    display_server::QUALITY_INDICATOR,
    display_server::GL_SCANOUT2_UNIX,
];

/// The cursor channel's own server opcodes, from `cursor_server`.
const CURSOR_SERVER_OPCODES: &[u16] = &[
    cursor_server::INIT,
    cursor_server::RESET,
    cursor_server::SET,
    cursor_server::MOVE,
    cursor_server::HIDE,
    cursor_server::TRAIL,
    cursor_server::INVALIDATE_ONE,
    cursor_server::INVALIDATE_ALL,
];

/// The playback channel's own server opcodes, from `playback_server`.
const PLAYBACK_SERVER_OPCODES: &[u16] = &[
    playback_server::DATA,
    playback_server::MODE,
    playback_server::START,
    playback_server::STOP,
    playback_server::VOLUME,
    playback_server::MUTE,
    playback_server::LATENCY,
];

/// The inputs channel's own server opcodes, from `inputs_server`.
const INPUTS_SERVER_OPCODES: &[u16] = &[
    inputs_server::INIT,
    inputs_server::KEY_MODIFIERS,
    inputs_server::MOUSE_MOTION_ACK,
];

/// The usbredir channel's own server opcodes. Usbredir is a SpiceVMC
/// channel with no port messages, so this is `spicevmc_server`.
#[cfg(feature = "usbredir")]
const USBREDIR_SERVER_OPCODES: &[u16] = &[
    shakenfist_spice_protocol::constants::spicevmc_server::DATA,
    shakenfist_spice_protocol::constants::spicevmc_server::COMPRESSED_DATA,
];

/// The webdav channel's own server opcodes: the SpiceVMC set plus the
/// two port messages it carries on top.
#[cfg(feature = "webdav")]
const WEBDAV_SERVER_OPCODES: &[u16] = &[
    shakenfist_spice_protocol::constants::spicevmc_server::DATA,
    shakenfist_spice_protocol::constants::spicevmc_server::COMPRESSED_DATA,
    shakenfist_spice_protocol::constants::port_server::INIT,
    shakenfist_spice_protocol::constants::port_server::EVENT,
];

/// Every opcode a channel dispatches: the shared base set plus its own.
fn sweep_opcodes(channel_specific: &[u16]) -> Vec<u16> {
    COMMON_SERVER_OPCODES
        .iter()
        .chain(channel_specific)
        .copied()
        .collect()
}

/// Every opcode `namer` has a protocol name for.
///
/// The name tables are the source of truth for "this build knows this
/// opcode" -- `OpcodeCounters` keys its bounded map on exactly this
/// test -- so comparing a channel's sweep list against this is how the
/// list stays complete when the protocol crate grows an opcode.
fn named_server_opcodes(namer: fn(u16) -> &'static str) -> Vec<u16> {
    (0..=u16::MAX)
        .filter(|&op| namer(op) != UNKNOWN_OPCODE_NAME)
        .collect()
}

/// Bodies the deterministic sweep drives through every opcode.
///
/// Lengths `0..=34` straddle every body `SIZE` the protocol crate
/// declares for a server-to-client message (the largest fixed head is
/// 32 bytes), so each arm sees a body one byte short of what it needs,
/// exactly what it needs, and one byte more. The two longer lengths
/// give the arms whose body is a head plus a variable tail something to
/// read into that tail. The fills are the shapes this guard exists for:
/// an all-`0xFF` body reads as `u32::MAX` in every length and count
/// field, an all-zero body as the degenerate 0, and the ramp as
/// something that is neither.
fn sweep_payloads() -> Vec<Vec<u8>> {
    const FILLS: &[u8] = &[0x00, 0xFF, 0x80, 0x01];
    let mut out = Vec::new();
    for len in (0usize..=34).chain([64, 257]) {
        for &fill in FILLS {
            out.push(vec![fill; len]);
        }
        out.push((0..len).map(|byte| byte as u8).collect());
    }
    out
}

/// What the liveness property says when the channel turns down a
/// `PING` it has no reason to turn down.
///
/// A constant rather than an inline literal: the property body is
/// generated by a macro, and `rustfmt` cannot settle on an indentation
/// for a wrapped string literal inside one.
const PING_REFUSED: &str =
    "the channel refused a well-formed PING after accepting every message before it";

/// What it says when the `PING` was accepted but no `PONG` came back.
const PONG_MISSING: &str = "the channel accepted the PING but never sent the PONG";

/// Byte values a length or count field is most likely to break on.
const BIASED_BYTES: &[u8] = &[0x00, 0xFF, 0x01, 0x7F, 0x80];

/// Arbitrary message bodies, weighted towards the shapes that reach a
/// refusal rather than a decode error.
///
/// Uniform random bytes are the least interesting input here: a body
/// of them is almost always too short or too incoherent for an arm to
/// act on. The run arms (`vec![fill; len]`) are what make a `u32` field
/// read as `0xFFFFFFFF`, which is the shape a length or dimension field
/// has when a server has chosen it badly, and the short lengths are
/// what make a body end mid-header.
fn arbitrary_payload() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        1 => Just(Vec::new()),
        3 => (0usize..40, prop::sample::select(BIASED_BYTES))
            .prop_map(|(len, fill)| vec![fill; len]),
        3 => prop::collection::vec(prop::sample::select(BIASED_BYTES), 0..40),
        2 => prop::collection::vec(any::<u8>(), 0..40),
        1 => prop::collection::vec(any::<u8>(), 0..600),
    ]
}

/// A current-thread runtime for one property case.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime")
}

/// A well-formed `PING` body carrying `id`, and the exact framed
/// `PONG` bytes the channel owes in reply.
///
/// Every channel answers a `PING` with a `PONG` echoing the id and
/// timestamp (`main_client::PONG` is 3 on every channel), so one pair
/// of helpers serves all seven and the liveness property asserts the
/// reply's bytes rather than only that the call returned `Ok`.
fn ping_body(id: u32) -> Vec<u8> {
    let mut body = Vec::new();
    Ping {
        id,
        timestamp: u64::from(id) * 1_000,
        padding_len: 0,
    }
    .write(&mut body);
    body
}

fn expected_pong(id: u32) -> Vec<u8> {
    let mut body = Vec::new();
    Pong {
        id,
        timestamp: u64::from(id) * 1_000,
    }
    .write(&mut body);
    make_message(main_client::PONG, &body)
}

/// Read from the channel's peer until `needle` has appeared, or until
/// the channel has been quiet for [`PEER_QUIET_TIMEOUT`].
///
/// The accumulator holds everything the channel has written since it
/// was built -- its own handshake included -- so the needle is searched
/// for rather than expected at an offset.
async fn peer_wrote(peer: &mut tokio::net::TcpStream, needle: &[u8]) -> bool {
    let mut seen = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        if seen.windows(needle.len()).any(|window| window == needle) {
            return true;
        }
        match tokio::time::timeout(PEER_QUIET_TIMEOUT, peer.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
            Ok(Ok(read)) => seen.extend_from_slice(&chunk[..read]),
        }
    }
}

/// Drive one handler call under a timeout, returning whether it was
/// accepted. A timeout is a failure: a handler that never returns has
/// taken the channel's task with it.
async fn drive_one(
    channel: &mut impl HarnessDispatch,
    msg_type: u16,
    payload: &[u8],
) -> Result<bool, String> {
    match tokio::time::timeout(
        TEST_TIMEOUT,
        channel.harness_handle_message(msg_type, payload),
    )
    .await
    {
        Ok(result) => Ok(result.is_ok()),
        Err(_) => Err(format!(
            "handler for opcode {msg_type} never returned on a {}-byte body",
            payload.len()
        )),
    }
}

/// Write `messages` to the channel's peer as framed SPICE messages and
/// close the write half, so the channel's own read loop frames and
/// dispatches them and then sees EOF.
async fn write_framed(peers: &mut TestChannelPeers, messages: &[(u16, Vec<u8>)]) {
    let mut bytes = Vec::new();
    for (msg_type, payload) in messages {
        bytes.extend_from_slice(&make_message(*msg_type, payload));
    }
    // A write the channel never reads would block once the socket
    // buffer filled, so the bodies the framing property generates are
    // kept well inside one buffer's worth.
    debug_assert!(
        bytes.len() < 32 * 1024,
        "framed bytes fit one socket buffer"
    );
    peers
        .peer
        .write_all(&bytes)
        .await
        .expect("the peer writes the framed bytes");
    peers
        .peer
        .shutdown()
        .await
        .expect("the peer closes its write half");
}

/// The properties, written once and named per channel.
///
/// One shared body rather than seven copies: a guard written seven
/// times is a guard maintained once. `$channel` names the channel in
/// every assertion message, `$build` is its harness constructor,
/// `$namer` its protocol name table, `$own` the opcodes it dispatches
/// on top of the shared base set, and `$min_refusing` the floor on how
/// many of those opcodes must refuse a swept body.
///
/// The floors are the figures the sweep measures today -- main 5 of
/// 25, display 14 of 42, cursor 5 of 15, playback 3 of 14, inputs 3 of
/// 10, usbredir 5 of 9, webdav 4 of 11 -- so each is a ratchet rather
/// than a guess. The corpus is fixed and each opcode gets a fresh
/// channel, so the figures are deterministic. A new opcode only ever
/// raises them; a *fall* means an arm that used to refuse something has
/// stopped, which is the change worth stopping a build for.
macro_rules! channel_properties {
    (
        $module:ident,
        $channel:literal,
        $build:path,
        $namer:path,
        $own:expr,
        $min_refusing:expr
    ) => {
        mod $module {
            use super::*;

            const CHANNEL: &str = $channel;

            fn opcodes() -> Vec<u16> {
                sweep_opcodes($own)
            }

            /// The sweep list is exactly the set this build has a
            /// protocol name for.
            ///
            /// Not a formality: it is what stops the generated
            /// properties below silently testing the unknown-opcode arm
            /// after the protocol crate grows an opcode. A new
            /// `*_server` constant fails here until it is listed.
            #[test]
            fn opcode_list_is_every_named_server_opcode() {
                let mut listed = opcodes();
                listed.sort_unstable();
                assert_eq!(
                    listed,
                    named_server_opcodes($namer),
                    "{CHANNEL}: the swept opcode list and the protocol crate's name table \
                     have diverged"
                );
            }

            /// Every opcode, against every body in the sweep corpus:
            /// nothing panics, nothing hangs, and enough opcodes refuse
            /// a body that the sweep is demonstrably reaching arms
            /// rather than the catch-all.
            ///
            /// The catch-all on every channel logs the opcode and
            /// returns `Ok`, so an `Err` is proof that a named arm ran
            /// its own decode or its own refusal. The floor is a lower
            /// bound and sits under the measured figure: arms that
            /// accept every body (there is nothing in an
            /// `INVAL_ALL_PIXMAPS` to reject) are reached without being
            /// counted, so this is not an exact coverage number and is
            /// not meant to be pinned to one.
            #[tokio::test]
            async fn every_opcode_survives_the_sweep_and_arms_are_reached() {
                let payloads = sweep_payloads();
                let all = opcodes();
                let mut refusing = Vec::new();
                let mut accepting = Vec::new();
                for &msg_type in &all {
                    // A fresh channel per opcode, so one arm's state
                    // cannot decide another arm's outcome.
                    let (mut channel, _peers) = $build().await;
                    let mut saw_refusal = false;
                    let mut saw_acceptance = false;
                    for payload in &payloads {
                        match drive_one(&mut channel, msg_type, payload).await {
                            Ok(true) => saw_acceptance = true,
                            Ok(false) => saw_refusal = true,
                            Err(why) => panic!("{CHANNEL}: {why}"),
                        }
                    }
                    if saw_refusal {
                        refusing.push(msg_type);
                    }
                    if saw_acceptance {
                        accepting.push(msg_type);
                    }
                }
                assert!(
                    refusing.len() >= $min_refusing,
                    "{CHANNEL}: only {} of {} swept opcodes refused any body, under the \
                     floor of {}; refusing={:?}, accepting={:?}",
                    refusing.len(),
                    all.len(),
                    $min_refusing,
                    refusing,
                    accepting,
                );
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(PROPTEST_CASES))]

                /// A known opcode with an arbitrary body never panics.
                ///
                /// The opcode is drawn from the real list rather than
                /// from `any::<u16>()`, so an arm is reached by
                /// construction: a uniform `u16` lands on the
                /// unknown-opcode arm in all but about one case in a
                /// thousand.
                #[test]
                fn a_known_opcode_with_an_arbitrary_body_never_panics(
                    index in 0usize..opcodes().len(),
                    payload in arbitrary_payload(),
                ) {
                    let msg_type = opcodes()[index];
                    let outcome = runtime().block_on(async {
                        let (mut channel, _peers) = $build().await;
                        drive_one(&mut channel, msg_type, &payload).await
                    });
                    prop_assert!(outcome.is_ok(), "{}: {}", CHANNEL, outcome.unwrap_err());
                }

                /// An arbitrary opcode with an arbitrary body never
                /// panics. This is the unknown-opcode and boundary
                /// half: opcodes between the named ranges, and the
                /// `u16` extremes.
                #[test]
                fn an_arbitrary_opcode_with_an_arbitrary_body_never_panics(
                    msg_type in any::<u16>(),
                    payload in arbitrary_payload(),
                ) {
                    let outcome = runtime().block_on(async {
                        let (mut channel, _peers) = $build().await;
                        drive_one(&mut channel, msg_type, &payload).await
                    });
                    prop_assert!(outcome.is_ok(), "{}: {}", CHANNEL, outcome.unwrap_err());
                }

                /// After a sequence of arbitrary messages the channel
                /// accepted, it still answers a well-formed `PING`.
                ///
                /// The sequence stops at the first message the channel
                /// refused, because a refusal is the channel declaring
                /// the session over -- its read loop returns the error
                /// and the task ends -- so what it does afterwards is
                /// not a property of anything.
                #[test]
                fn an_accepted_sequence_leaves_the_channel_answering_a_ping(
                    sequence in prop::collection::vec(
                        (0usize..64, arbitrary_payload()),
                        0..8,
                    ),
                ) {
                    let failure = runtime().block_on(async {
                        let (mut channel, mut peers) = $build().await;
                        let known = opcodes();
                        for (index, payload) in &sequence {
                            let msg_type = known[index % known.len()];
                            match drive_one(&mut channel, msg_type, payload).await {
                                Ok(true) => {}
                                Ok(false) => return None,
                                Err(why) => return Some(why),
                            }
                        }
                        let id = 0x5157_u32;
                        match drive_one(&mut channel, main_server::PING, &ping_body(id)).await {
                            Ok(true) => {}
                            Ok(false) => return Some(PING_REFUSED.to_owned()),
                            Err(why) => return Some(why),
                        }
                        if peer_wrote(&mut peers.peer, &expected_pong(id)).await {
                            None
                        } else {
                            Some(PONG_MISSING.to_owned())
                        }
                    });
                    prop_assert!(failure.is_none(), "{}: {}", CHANNEL, failure.unwrap_or_default());
                }

                /// The same messages, framed and read back by the
                /// channel's own read loop.
                ///
                /// Coarser than driving the handler directly -- a
                /// failure here cannot be attributed between the framer
                /// and the handler -- and kept for exactly what the
                /// direct entry point cannot reach: `ReceiveBuffer`'s
                /// header parsing, its declared-size handling and the
                /// per-message preamble the read loop runs around each
                /// dispatch. The loop is expected to end, on EOF or on
                /// a refusal; an unwind or a hang is the failure.
                #[test]
                fn framed_bytes_through_the_read_loop_never_panic(
                    sequence in prop::collection::vec(
                        (0usize..64, prop::collection::vec(
                            prop::sample::select(BIASED_BYTES), 0..40)),
                        0..8,
                    ),
                ) {
                    let timed_out = runtime().block_on(async {
                        let (mut channel, mut peers) = $build().await;
                        let known = opcodes();
                        let messages: Vec<(u16, Vec<u8>)> = sequence
                            .iter()
                            .map(|(index, payload)| {
                                (known[index % known.len()], payload.clone())
                            })
                            .collect();
                        write_framed(&mut peers, &messages).await;
                        tokio::time::timeout(TEST_TIMEOUT, channel.run()).await.is_err()
                    });
                    prop_assert!(
                        !timed_out,
                        "{}: the read loop never ended after its peer closed",
                        CHANNEL
                    );
                }
            }
        }
    };
}

channel_properties!(
    main,
    "main",
    crate::channels::test_support::harness_main_channel,
    message_names::main_server,
    MAIN_SERVER_OPCODES,
    5
);

channel_properties!(
    display,
    "display",
    crate::channels::test_support::harness_display_channel,
    message_names::display_server,
    DISPLAY_SERVER_OPCODES,
    14
);

channel_properties!(
    cursor,
    "cursor",
    crate::channels::test_support::harness_cursor_channel,
    message_names::cursor_server,
    CURSOR_SERVER_OPCODES,
    5
);

channel_properties!(
    playback,
    "playback",
    crate::channels::test_support::harness_playback_channel,
    message_names::playback_server,
    PLAYBACK_SERVER_OPCODES,
    3
);

channel_properties!(
    inputs,
    "inputs",
    crate::channels::test_support::harness_inputs_channel,
    message_names::inputs_server,
    INPUTS_SERVER_OPCODES,
    3
);

#[cfg(feature = "usbredir")]
channel_properties!(
    usbredir,
    "usbredir",
    crate::channels::test_support::harness_usbredir_channel,
    message_names::spicevmc_server,
    USBREDIR_SERVER_OPCODES,
    5
);

#[cfg(feature = "webdav")]
channel_properties!(
    webdav,
    "webdav",
    crate::channels::test_support::harness_webdav_channel,
    message_names::port_server,
    WEBDAV_SERVER_OPCODES,
    4
);

// ─────────────────────────────────────────────────────────────────────
// The inventory's hand-written properties, items 1 to 5.
//
// Each of these was closed by a per-fix unit test that drives one
// chosen payload. What follows asserts the same bound over generated
// inputs, so the next value of the same shape is caught by the bound
// rather than by somebody remembering to write a second unit test.
// ─────────────────────────────────────────────────────────────────────

/// Cases per property whose case costs more than a handful of handler
/// calls.
///
/// Items 2, 4 and 5 each build a channel and then drive tens of
/// messages, a temporary file or a real HTTP server through it, so a
/// case is one to two orders of magnitude dearer than a case of the
/// universal properties above. Sixteen keeps the whole section inside
/// a couple of seconds; the bounds they assert are structural rather
/// than needing search to find a counterexample.
const HEAVY_PROPTEST_CASES: u32 = 16;

/// A current-thread runtime whose clock starts frozen, as
/// `#[tokio::test(start_paused = true)]` builds one.
///
/// Time then advances only when nothing is ready to run, and it
/// advances to the next timer's deadline, so a handler's `elapsed`
/// measures what it waited for rather than how fast this machine is.
fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("paused current-thread runtime")
}

/// Everything the channel has written to its peer and not yet had read
/// back, up to [`PEER_DRAIN_QUIET`] of silence.
///
/// Reads rather than polls: `try_read` answers from the readiness flag
/// tokio's IO driver sets and returns `WouldBlock` without making the
/// syscall while that flag is unset, so a drain built on it calls a
/// socket empty whenever the driver has not yet seen the write. The
/// bytes being in the receive queue is no defence -- `try_read` never
/// looks. Costs a quiet window on every call, unlike [`peer_wrote`],
/// which has a needle to return early on.
async fn peer_drain(peer: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        match tokio::time::timeout(PEER_DRAIN_QUIET, peer.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return out,
            Ok(Ok(read)) => out.extend_from_slice(&chunk[..read]),
        }
    }
}

/// [`peer_drain`] sees a write that no await has been reached since.
///
/// The guard on the guards: every property that counts what a channel
/// sent reads an empty drain as an empty socket, so a drain that can
/// miss a completed write makes those counts too low and the bounds
/// they feed pass on nothing. Written against a bare socket because
/// the race is with the IO driver and no channel is needed to reach
/// it -- which is also what makes it fail on every platform rather
/// than on whichever runner is unlucky.
#[test]
fn peer_drain_sees_a_write_with_no_intervening_await() {
    runtime().block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a listening socket");
        let addr = listener.local_addr().expect("its address");
        let mut peer = tokio::net::TcpStream::connect(addr)
            .await
            .expect("a connected peer");
        let (mut channel_side, _) = listener.accept().await.expect("the accepted end");

        channel_side
            .write_all(b"what the channel sent")
            .await
            .expect("the write lands in the peer's receive queue");
        channel_side.flush().await.expect("and is flushed");

        // Nothing awaits between the flush and the drain, which is the
        // shape every caller has: a handler call or a read loop returns
        // and the drain follows it.
        assert_eq!(
            peer_drain(&mut peer).await,
            b"what the channel sent",
            "a drain that misses a completed write makes every count it feeds too low"
        );

        // And the other half of the contract, or the assertion above
        // would be satisfied by a drain that blocked until something
        // arrived: an empty socket still drains empty.
        assert!(
            peer_drain(&mut peer).await.is_empty(),
            "a socket with nothing in it has to drain empty"
        );
    });
}

/// How many messages of type `msg_type` `bytes` frames.
///
/// Framed rather than searched for: a `STREAM_REPORT` body can hold
/// any byte sequence, this one included, so counting header patterns
/// would over-count on exactly the input a property is looking for.
fn count_sent(bytes: &[u8], msg_type: u16) -> usize {
    let mut buffer = ReceiveBuffer::new();
    buffer.extend_from_slice(bytes);
    let mut count = 0;
    while let Ok(Some(message)) = buffer.take_message(MAX_MESSAGE_BODY) {
        if message.header.message_type == msg_type {
            count += 1;
        }
    }
    count
}

// ── Inventory item 1: one image's GLZ decode ─────────────────────────

/// The longest a single image's decode may hold its display channel's
/// task waiting for cross-image references that never arrive.
///
/// A copy of `CROSS_REF_TIMEOUT_MS`, which is private to
/// `shakenfist-spice-compression`'s `glz` module, and deliberately a
/// copy rather than an export: if that budget is ever raised, this
/// property fails and says the bound moved instead of silently
/// tracking it.
const GLZ_CROSS_REF_BUDGET: std::time::Duration = std::time::Duration::from_millis(100);

/// Deflate `data`, as the wire carries a `ZLIB_GLZ_RGB` image's GLZ
/// stream.
fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder
        .write_all(data)
        .expect("deflating into a Vec cannot fail");
    encoder.finish().expect("deflate finishes")
}

/// A GLZ stream of `refs` cross-image references, every one reaching
/// `image_dist` images back from this stream's own id of 1.
///
/// The header is the shape the decoder's own unit tests use -- GLZ 1.1,
/// top-down RGB32, two pixels per reference so the references cover the
/// image. What is generated is how many references the stream carries
/// and how far back each reaches: with `pixel_flag` 0 the third byte of
/// a reference is the image distance, so `image_dist` of 1 names id 0
/// and anything larger names an id that `wrapping_sub` puts near
/// `u64::MAX`. None of them is ever in the dictionary, which is the
/// point: every reference is a miss, and a budget charged per reference
/// rather than per image would pay the timeout `refs` times.
fn glz_cross_ref_stream(refs: u32, image_dist: u8) -> Vec<u8> {
    let mut stream = Vec::new();
    stream.extend_from_slice(b"  ZL");
    stream.extend_from_slice(&[0, 1, 0, 1, 0x18]);
    for value in [refs * 2, 1, refs * 8] {
        stream.extend_from_slice(&value.to_be_bytes());
    }
    stream.extend_from_slice(&1u64.to_be_bytes()); // image id
    stream.extend_from_slice(&1u32.to_be_bytes()); // window head dist
    for _ in 0..refs {
        stream.extend_from_slice(&[0x40, 0x00, image_dist]);
    }
    stream
}

/// A `DRAW_COPY` body drawing `image` from `(0, 0)` to its full size.
fn draw_copy_payload(width: u32, height: u32, image: &SpiceImage) -> Vec<u8> {
    let base = DrawBase {
        surface_id: 0,
        bbox: Rect {
            top: 0,
            left: 0,
            bottom: 1,
            right: 1,
        },
        clip: Clip::none(),
    };
    let src_area = Rect {
        top: 0,
        left: 0,
        bottom: height as i32,
        right: width as i32,
    };
    DrawCopyBuilder::new(&base, image, src_area).build()
}

/// A `DRAW_COPY` carrying a `ZLIB_GLZ_RGB` image whose GLZ stream is
/// `refs` unsatisfiable cross-image references.
fn glz_cross_ref_draw_copy(refs: u32, image_dist: u8) -> Vec<u8> {
    let stream = glz_cross_ref_stream(refs, image_dist);
    let zlib = deflate(&stream);
    let mut data = Vec::new();
    data.extend_from_slice(&(stream.len() as u32).to_le_bytes());
    data.extend_from_slice(&(zlib.len() as u32).to_le_bytes());
    data.extend_from_slice(&zlib);
    let image = SpiceImage {
        descriptor: ImageDescriptor {
            image_id: 9,
            image_type: ImageType::ZlibGlzRgb as u8,
            flags: 0,
            width: refs * 2,
            height: 1,
        },
        payload: ImagePayload::Other(data),
    };
    draw_copy_payload(refs * 2, 1, &image)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(HEAVY_PROPTEST_CASES))]

    /// Inventory item 1: no sequence of messages makes one image's
    /// decode hold its display channel's task for longer than a single
    /// cross-reference timeout, whatever ids its GLZ stream
    /// references.
    ///
    /// Asserted on the runtime's clock rather than on a counter, which
    /// is what the item is about: the decode awaits each unsatisfied
    /// reference inline on the channel's own task, so the time that
    /// one `handle_message` consumes *is* how long the task was held.
    /// Under a paused clock that time is exactly what the decode asked
    /// to wait for, with nothing of this machine's speed in it, and
    /// the whole generated space -- however many references, however
    /// far back each reaches, after whatever the channel accepted
    /// before it -- has to fit inside one budget.
    #[test]
    fn one_images_glz_decode_holds_its_task_for_one_cross_reference_timeout(
        refs in 1u32..24,
        image_dist in 1u8..=0x3F,
        prefix in prop::collection::vec((0usize..64, arbitrary_payload()), 0..4),
    ) {
        let outcome = paused_runtime().block_on(async {
            let (mut channel, _peers) =
                crate::channels::test_support::harness_display_channel().await;
            let known = sweep_opcodes(DISPLAY_SERVER_OPCODES);
            for (index, payload) in &prefix {
                match drive_one(&mut channel, known[index % known.len()], payload).await {
                    Ok(true) => {}
                    // A refusal ends the session, so there is no later
                    // decode to time.
                    Ok(false) => return Ok(None),
                    Err(why) => return Err(why),
                }
            }
            let payload = glz_cross_ref_draw_copy(refs, image_dist);
            let started = tokio::time::Instant::now();
            drive_one(&mut channel, display_server::DRAW_COPY, &payload)
                .await
                .map(|_| Some(started.elapsed()))
        });
        let held = match outcome {
            Ok(held) => held,
            Err(why) => return Err(TestCaseError::fail(format!("display: {why}"))),
        };
        if let Some(held) = held {
            prop_assert!(
                held <= GLZ_CROSS_REF_BUDGET,
                "display: a {refs}-reference GLZ image at distance {image_dist} held the \
                 channel's task for {held:?}, past the single {GLZ_CROSS_REF_BUDGET:?} \
                 cross-reference budget",
            );
        }
    }
}

/// The image above has to actually reach the waiting path, or the
/// property times a decode that never waited for anything.
///
/// One reference is enough to make the point and two are enough to make
/// it twice: the budget is charged once to the image, so the second
/// reference waits for nothing. Asserted as a non-zero wait rather than
/// an exact one because what is being checked is that the generated
/// image reaches the cross-reference wait at all.
#[test]
fn the_cross_reference_image_really_waits() {
    let held = paused_runtime().block_on(async {
        let (mut channel, _peers) = crate::channels::test_support::harness_display_channel().await;
        let payload = glz_cross_ref_draw_copy(4, 1);
        let started = tokio::time::Instant::now();
        channel
            .harness_handle_message(display_server::DRAW_COPY, &payload)
            .await
            .expect("an image with unsatisfiable references is not an error");
        started.elapsed()
    });
    assert_eq!(
        held, GLZ_CROSS_REF_BUDGET,
        "the generated image has to reach the cross-reference wait and spend exactly one budget"
    );
}

// ── Inventory item 2: the STREAM_REPORT send rate ────────────────────

/// The fewest inbound stream frames that can pass between two
/// `STREAM_REPORT`s, counting only the frame-driven triggers.
///
/// A copy of `STREAM_REPORT_DROP_SEQ_LEN_LIMIT`, which is private to
/// `display`: the window-size floor is 5, the consecutive-drop limit is
/// 3, and the smaller of the two is the rate a server can actually
/// drive. Both counters reset on a send, so a report costs at least
/// this many frames.
const STREAM_REPORT_FRAME_FLOOR: usize = 3;

/// The shortest window a `STREAM_ACTIVATE_REPORT` `timeout_ms` can be
/// clamped to, a copy of `display`'s private
/// `STREAM_REPORT_MIN_TIMEOUT_MS`.
///
/// The timeout trigger is measured on the mm_time clock, which runs on
/// `std::time::Instant` rather than the runtime's, so it is the one
/// trigger a test cannot freeze. It is accounted for instead: a window
/// closed by the timeout costs at least this much wall time, and the
/// property measures how much wall time it spent.
const STREAM_REPORT_TIMEOUT_FLOOR_MS: u128 = 100;

/// Inbound frames each case drives. Ten times the frame floor, so the
/// bound and a regression to one-report-per-frame are an order of
/// magnitude apart rather than a rounding apart.
const STREAM_REPORT_PROBE_FRAMES: usize = 30;

/// A `STREAM_CREATE` for `stream_id`, 64x64 MJPEG at the origin.
fn stream_create_payload(stream_id: u32) -> Vec<u8> {
    let mut out = Vec::new();
    StreamCreate {
        surface_id: 0,
        id: stream_id,
        flags: stream_flags::TOP_DOWN,
        codec_type: shakenfist_spice_compression::SPICE_VIDEO_CODEC_TYPE_MJPEG,
        stamp: 0,
        stream_width: 64,
        stream_height: 64,
        src_width: 0,
        src_height: 0,
        dest: Rect {
            top: 0,
            left: 0,
            bottom: 64,
            right: 64,
        },
        clip: Clip::none(),
    }
    .write(&mut out);
    out
}

/// A `STREAM_DATA` frame for `stream_id` stamped `multi_media_time`.
///
/// The frame itself is empty: the report bookkeeping runs before the
/// MJPEG dispatch and counts every frame whatever the decode makes of
/// it, so a frame with no pixels exercises the trigger at a fraction of
/// the cost.
fn stream_data_payload(stream_id: u32, multi_media_time: u32) -> Vec<u8> {
    let mut out = Vec::new();
    StreamData {
        base: StreamDataHeader {
            id: stream_id,
            multi_media_time,
        },
        data: Vec::new(),
    }
    .write(&mut out);
    out
}

/// A `STREAM_ACTIVATE_REPORT` for stream 0 asking for `max_window_size`
/// frames and `timeout_ms` milliseconds between reports.
fn stream_activate_report_payload(
    unique_id: u32,
    max_window_size: u32,
    timeout_ms: u32,
) -> Vec<u8> {
    let mut out = Vec::new();
    StreamActivateReport {
        stream_id: 0,
        unique_id,
        max_window_size,
        timeout_ms,
    }
    .write(&mut out);
    out
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(HEAVY_PROPTEST_CASES))]

    /// Inventory item 2: no `STREAM_ACTIVATE_REPORT` makes ryll send
    /// more than one `STREAM_REPORT` per *N* inbound stream frames,
    /// for *N* of [`STREAM_REPORT_FRAME_FLOOR`].
    ///
    /// The quantifier is the item's: over every trigger pair a server
    /// can ask for, including the `0` and `1` windows that make the
    /// frame-count branch unconditionally true and the `timeout_ms`
    /// values that cast to a negative `i32`. The frames are then a
    /// fixed shape so that what varies is the thing the item is about.
    ///
    /// The bound has two terms because the triggers do. Three frames is
    /// the floor between two frame-driven reports, both of whose
    /// counters reset on a send. The timeout trigger is the other, and
    /// it runs on wall time this test cannot freeze, so the wall time
    /// the loop really spent is measured and divided by the clamped
    /// timeout floor: a window closed by the timeout cannot be shorter
    /// than that, and the windows do not overlap. The `+ 1` is the
    /// window in flight when the loop ends.
    #[test]
    fn no_activate_report_buys_more_than_one_report_per_three_frames(
        unique_id in any::<u32>(),
        max_window_size in prop_oneof![
            Just(0u32), Just(1), Just(2), Just(4), Just(5), Just(u32::MAX), any::<u32>(),
        ],
        timeout_ms in prop_oneof![
            Just(0u32), Just(1), Just(100), Just(0x8000_0000), Just(u32::MAX), any::<u32>(),
        ],
        stamps in prop::collection::vec(
            prop::sample::select(&[0u32, 1, 500, u32::MAX][..]),
            STREAM_REPORT_PROBE_FRAMES,
        ),
    ) {
        let outcome = runtime().block_on(async {
            let (mut channel, mut peers) =
                crate::channels::test_support::harness_display_channel().await;
            drive_one(&mut channel, display_server::STREAM_CREATE, &stream_create_payload(0))
                .await?;
            drive_one(
                &mut channel,
                display_server::STREAM_ACTIVATE_REPORT,
                &stream_activate_report_payload(unique_id, max_window_size, timeout_ms),
            )
            .await?;
            let started = std::time::Instant::now();
            for stamp in &stamps {
                drive_one(&mut channel, display_server::STREAM_DATA, &stream_data_payload(0, *stamp))
                    .await?;
            }
            let wall_ms = started.elapsed().as_millis();
            let sent = count_sent(
                &peer_drain(&mut peers.peer).await,
                display_client::STREAM_REPORT,
            );
            Ok::<_, String>((sent, wall_ms))
        });
        let (sent, wall_ms) = match outcome {
            Ok(measured) => measured,
            Err(why) => return Err(TestCaseError::fail(format!("display: {why}"))),
        };
        let timeout_windows = (wall_ms / STREAM_REPORT_TIMEOUT_FLOOR_MS + 1) as usize;
        let bound = stamps.len() / STREAM_REPORT_FRAME_FLOOR + timeout_windows;
        prop_assert!(
            sent <= bound,
            "display: a window of {max_window_size} and a timeout of {timeout_ms}ms bought \
             {sent} STREAM_REPORTs over {} frames in {wall_ms}ms, past the bound of {bound}",
            stamps.len(),
        );
    }
}

/// And the trigger is reached at all: an activated report over the same
/// number of frames does send reports.
///
/// Without this the bound above would hold for a channel that answered
/// a `STREAM_ACTIVATE_REPORT` by doing nothing.
#[tokio::test]
async fn an_activated_report_does_send_reports() {
    let (mut channel, mut peers) = crate::channels::test_support::harness_display_channel().await;
    channel
        .harness_handle_message(display_server::STREAM_CREATE, &stream_create_payload(0))
        .await
        .expect("stream_create must not error");
    channel
        .harness_handle_message(
            display_server::STREAM_ACTIVATE_REPORT,
            &stream_activate_report_payload(7, 5, 1_000),
        )
        .await
        .expect("stream_activate_report must not error");
    for _ in 0..STREAM_REPORT_PROBE_FRAMES {
        channel
            .harness_handle_message(
                display_server::STREAM_DATA,
                &stream_data_payload(0, u32::MAX),
            )
            .await
            .expect("stream_data must not error");
    }
    let sent = count_sent(
        &peer_drain(&mut peers.peer).await,
        display_client::STREAM_REPORT,
    );
    assert!(
        sent >= 1,
        "an activated stream report has to produce reports, or the rate bound guards nothing"
    );
    assert!(
        sent <= STREAM_REPORT_PROBE_FRAMES / STREAM_REPORT_FRAME_FLOOR + 1,
        "and no more than the clamped window allows: {sent}"
    );
}

// ── Inventory item 3: what one message may commit ────────────────────

/// The image-cache budget the item-3 property gives a display channel.
///
/// Four 16x16 images' worth of decoded pixels, so a sequence of a dozen
/// cacheable images overruns it several times over and the cap has to
/// do something. Small on purpose: a cap a test cannot reach is a cap a
/// test does not check.
const SMALL_IMAGE_CACHE_CAP: usize = 4 * 16 * 16 * 4;

/// The side of the cacheable images item 3's property sends.
const CACHEABLE_IMAGE_SIDE: u32 = 16;

/// A `DisplayChannel` whose image cache is capped at `cap_bytes`, with
/// the snapshot handle that cap is published through.
///
/// `test_support`'s constructor hands the channel a snapshot and drops
/// the handle, and `update_snapshot` is private to the display module,
/// so keeping the handle and letting the channel's own read loop
/// publish into it is the only way to read what the cache holds from
/// out here.
async fn display_channel_with_cache_cap(
    cap_bytes: usize,
) -> (
    super::DisplayChannel,
    Arc<Mutex<crate::snapshots::DisplaySnapshot>>,
    TestChannelPeers,
) {
    let (stream, events, peers) = loopback().await;
    let primary = crate::session_state::SessionState::new().primary_surface_size();
    let snapshot = Arc::new(Mutex::new(crate::snapshots::DisplaySnapshot::default()));
    let channel = super::DisplayChannel::new(
        0,
        stream,
        events,
        primary,
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::clone(&snapshot),
        super::DisplayChannel::new_shared_glz_dictionary(1024 * 1024),
        crate::LogConfig::default(),
        Arc::new(crate::MmClock::new()),
        shakenfist_spice_protocol::link::H264Offer::default(),
        cap_bytes,
        shakenfist_spice_protocol::constants::image_compression::AUTO_GLZ,
    );
    (channel, snapshot, peers)
}

/// A `DRAW_COPY` carrying a top-down 32-bit pixmap the server asks to
/// be cached.
fn cacheable_image_draw_copy(image_id: u64, fill: u8) -> Vec<u8> {
    let side = CACHEABLE_IMAGE_SIDE;
    let stride = side * 4;
    let image = SpiceImage {
        descriptor: ImageDescriptor {
            image_id,
            image_type: ImageType::Pixmap as u8,
            flags: shakenfist_spice_protocol::IMAGE_FLAGS_CACHE_ME,
            width: side,
            height: side,
        },
        payload: ImagePayload::Bitmap(shakenfist_spice_protocol::messages::BitmapPayload {
            header: shakenfist_spice_protocol::messages::BitmapHeader {
                format: shakenfist_spice_protocol::constants::bitmap_fmt::BIT32,
                flags: shakenfist_spice_protocol::constants::bitmap_flags::TOP_DOWN,
                x: side,
                y: side,
                stride,
                palette: shakenfist_spice_protocol::messages::BitmapPalette::None,
            },
            data: vec![fill; (stride * side) as usize],
        }),
    };
    draw_copy_payload(side, side, &image)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(HEAVY_PROPTEST_CASES))]

    /// Inventory item 3, the socket-and-task half, in the only form
    /// this entry point can state it: no `CHANNELS_LIST` hands more
    /// than [`ChannelsList::MAX_CHANNEL_ENTRIES`] channels onward, and
    /// a list declaring more hands none onward at all.
    ///
    /// Each entry handed onward becomes one TCP connection, one task
    /// and one per-channel budget, and `ChannelsAvailable` is the hand
    /// that opens them -- but the sockets themselves are opened by the
    /// orchestrator, which is not in this harness, so what is counted
    /// is the handoff and not the sockets: a task count and a socket
    /// count are not observable from inside a test, so that part of
    /// inventory item 3 is not asserted here at all.
    ///
    /// The entry count is drawn from the cap's own neighbourhood rather
    /// than uniformly: at this case budget a uniform count over a wide
    /// range lands past 64 too seldom to be relied on, and a property
    /// about a cap that rarely reaches the cap is a property that
    /// passes. Checked by mutation -- with `linkable` returning `true`,
    /// the uniform version let the mutant live and this one does not.
    #[test]
    fn no_channels_list_hands_more_channels_onward_than_a_session_can_link(
        count in prop_oneof![
            Just(0usize), Just(1), Just(63), Just(64), Just(65), Just(100), Just(200),
            0usize..200,
        ],
        entries in prop::collection::vec(
            (prop_oneof![0u8..12, any::<u8>()], any::<u8>()),
            200,
        ),
        declared_extra in prop_oneof![Just(0u32), Just(1), Just(1000), any::<u32>()],
    ) {
        let entries = &entries[..count];
        let mut payload = Vec::new();
        // The count is the server's to choose and need not match what
        // follows it: a count past the body is refused by the parser,
        // and one that matches is the list this property is about.
        let declared = (entries.len() as u32).saturating_add(declared_extra);
        payload.extend_from_slice(&declared.to_le_bytes());
        for (channel_type, channel_id) in entries {
            payload.push(*channel_type);
            payload.push(*channel_id);
        }

        let handed = runtime().block_on(async {
            let (mut channel, mut peers) =
                crate::channels::test_support::harness_main_channel().await;
            drive_one(&mut channel, main_server::CHANNELS_LIST, &payload).await?;
            let mut handed = None;
            while let Ok(event) = peers.events.try_recv() {
                if let ChannelEvent::ChannelsAvailable(channels) = event {
                    handed = Some(channels.len());
                }
            }
            Ok::<_, String>(handed)
        });
        let handed = match handed {
            Ok(handed) => handed,
            Err(why) => return Err(TestCaseError::fail(format!("main: {why}"))),
        };

        if let Some(handed) = handed {
            prop_assert!(
                handed <= ChannelsList::MAX_CHANNEL_ENTRIES,
                "main: a list declaring {declared} channels handed {handed} onward, past the \
                 {} a session can link",
                ChannelsList::MAX_CHANNEL_ENTRIES,
            );
        }
        // A list the parser accepted and the channel refused must have
        // handed nothing onward, which is the refusal rather than a
        // truncation.
        if declared as usize > ChannelsList::MAX_CHANNEL_ENTRIES
            && declared as usize == entries.len()
        {
            prop_assert!(
                handed.is_none(),
                "main: a list of {declared} channels was not refused; it handed {handed:?} onward",
            );
        }
    }

    /// Inventory item 3, the image-cache-budget half: no sequence of
    /// messages leaves the display channel's image cache holding more
    /// than the budget it was built with.
    ///
    /// Driven through the framed read loop rather than the handler,
    /// because the cache's size is published by the read loop and
    /// nothing else reads it from outside the display module. Stated as
    /// an absolute cap rather than as a per-message fraction: the
    /// per-message bound is `tests/handler_allocation.rs`'s business.
    #[test]
    fn no_sequence_of_cacheable_images_overruns_the_image_cache_budget(
        images in prop::collection::vec(
            (prop::sample::select(&[0u64, 1, 2, 7, u64::MAX][..]), any::<u8>()),
            1..12,
        ),
    ) {
        let published = runtime().block_on(async {
            let (mut channel, snapshot, mut peers) =
                display_channel_with_cache_cap(SMALL_IMAGE_CACHE_CAP).await;
            let messages: Vec<(u16, Vec<u8>)> = images
                .iter()
                .map(|(image_id, fill)| {
                    (display_server::DRAW_COPY, cacheable_image_draw_copy(*image_id, *fill))
                })
                .collect();
            write_framed(&mut peers, &messages).await;
            if tokio::time::timeout(TEST_TIMEOUT, channel.run()).await.is_err() {
                return None;
            }
            let snap = snapshot.lock().expect("lock poisoned");
            Some((snap.image_cache_bytes, snap.image_cache_cap_bytes, snap.image_cache_entries))
        });
        let Some((bytes, cap, entries)) = published else {
            return Err(TestCaseError::fail(
                "display: the read loop never ended after its peer closed".to_owned(),
            ));
        };
        prop_assert!(
            bytes as u64 <= cap,
            "display: {} cacheable images left {bytes} bytes in a cache capped at {cap}",
            images.len(),
        );
        // Non-vacuity: the images have to reach the cache, or the cap
        // above is checked against an empty one.
        prop_assert!(
            entries >= 1,
            "display: none of {} cacheable images reached the cache",
            images.len(),
        );
    }
}

// ── Inventory item 4: writes to a virtual disk image ─────────────────

/// Blocks in the image item 4's property attaches. Small, so a
/// generated LBA lands inside it often enough to matter and past it
/// often enough to check the other half of the bound.
#[cfg(feature = "usbredir")]
const MSC_DISK_BLOCKS: u64 = 8;

/// The block size the mass-storage device works in, a copy of
/// `virtual_msc`'s private `BLOCK_SIZE`.
#[cfg(feature = "usbredir")]
const MSC_BLOCK_SIZE: u64 = 512;

/// What the image is filled with before anything is written to it, and
/// what a data-out phase carries. Different values, so a byte the
/// device wrote is told from a byte it left alone.
#[cfg(feature = "usbredir")]
const MSC_IMAGE_FILL: u8 = 0xA5;
#[cfg(feature = "usbredir")]
const MSC_WRITE_FILL: u8 = 0x5C;

/// The bulk endpoints, copies of `virtual_msc`'s private `EP_BULK_OUT`
/// and `EP_BULK_IN`. These are the server's side of the wire, which is
/// where the bytes come from, so spelling them here rather than
/// exporting them follows what the channel's own tests do.
#[cfg(feature = "usbredir")]
const MSC_EP_BULK_OUT: u8 = 2;
#[cfg(feature = "usbredir")]
const MSC_EP_BULK_IN: u8 = 17;

/// A `UsbredirChannel` whose command sender has already been told to
/// attach a virtual disk of [`MSC_DISK_BLOCKS`] blocks.
///
/// `test_support`'s constructor attaches no device, because attaching
/// one means a file on this host's disk and dev-dependencies are not
/// available to it. The attach goes through the production
/// `ConnectVirtualDisk` command rather than by setting the channel's
/// backend, which is private to its module anyway: the command is what
/// `--usb-disk` and the GUI both send.
#[cfg(feature = "usbredir")]
async fn usbredir_channel_attaching_a_disk() -> (
    super::UsbredirChannel,
    tempfile::NamedTempFile,
    TestChannelPeers,
) {
    let mut image = tempfile::NamedTempFile::new().expect("temporary disk image");
    image
        .write_all(&vec![
            MSC_IMAGE_FILL;
            (MSC_DISK_BLOCKS * MSC_BLOCK_SIZE) as usize
        ])
        .expect("fill the image");
    image.flush().expect("flush the image");

    let (stream, events, peers) = loopback().await;
    let (usb_tx, usb_rx) = tokio::sync::mpsc::channel(8);
    let channel = super::UsbredirChannel::new(
        stream,
        events,
        usb_rx,
        Vec::new(),
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::new(Mutex::new(crate::snapshots::UsbredirSnapshot::default())),
        crate::LogConfig::default(),
    );
    usb_tx
        .send(super::UsbCommand::ConnectVirtualDisk {
            path: image.path().to_path_buf(),
            read_only: false,
        })
        .await
        .expect("the channel takes the attach command");
    // The sender is dropped here on purpose: `run_loop`'s `select!`
    // takes `Some(cmd)` only, so a closed command channel is simply
    // never ready again, and the queued attach is still delivered.
    (channel, image, peers)
}

/// One `BULK_PACKET` as the server sends it: a usbredir message inside
/// a `SPICEVMC_DATA` body.
#[cfg(feature = "usbredir")]
fn bulk_packet_message(id: u32, endpoint: u8, length: usize, data: &[u8]) -> (u16, Vec<u8>) {
    let mut payload = Vec::new();
    shakenfist_spice_usbredir::messages::BulkPacketHeader {
        endpoint,
        status: 0,
        length: (length & 0xFFFF) as u16,
        stream_id: 0,
        length_high: ((length >> 16) & 0xFFFF) as u16,
    }
    .write(&mut payload)
    .expect("writing into a Vec cannot fail");
    payload.extend_from_slice(data);
    (
        shakenfist_spice_protocol::constants::spicevmc_server::DATA,
        shakenfist_spice_usbredir::messages::make_usbredir_message(
            shakenfist_spice_usbredir::constants::msg_type::BULK_PACKET,
            id,
            &payload,
        ),
    )
}

/// The 31-byte CBW for a `WRITE(10)` of `blocks` blocks at `lba`.
///
/// Spelled out rather than shared with `virtual_msc`, whose constants
/// are private to it, exactly as the channel's own tests spell it.
#[cfg(feature = "usbredir")]
fn write_10_cbw(tag: u32, lba: u32, blocks: u16) -> Vec<u8> {
    let mut cbw = vec![0u8; 31];
    cbw[0..4].copy_from_slice(&0x4342_5355u32.to_le_bytes()); // "USBC"
    cbw[4..8].copy_from_slice(&tag.to_le_bytes());
    cbw[8..12].copy_from_slice(&(u32::from(blocks) * MSC_BLOCK_SIZE as u32).to_le_bytes());
    cbw[12] = 0x00; // data-out
    cbw[14] = 10; // CDB length
    cbw[15] = 0x2A; // WRITE(10)
    cbw[17..21].copy_from_slice(&lba.to_be_bytes());
    cbw[22..24].copy_from_slice(&blocks.to_be_bytes());
    cbw
}

/// One generated data-out transfer: the command, and how many bytes
/// each packet of its data phase carries.
#[cfg(feature = "usbredir")]
#[derive(Debug, Clone)]
struct MscTransfer {
    lba: u32,
    blocks: u16,
    packet_lens: Vec<usize>,
}

/// Drive `transfers` through a channel with a disk attached and return
/// the image's bytes afterwards, or `None` if the run loop never ended.
///
/// Each transfer is its CBW, then its data packets, then one bulk IN to
/// collect the CSW -- the IN is what returns the device to `Idle`, so
/// without it only the first transfer of a sequence would reach the
/// disk at all and the property would be about one command rather than
/// about a sequence.
#[cfg(feature = "usbredir")]
async fn run_msc_transfers(transfers: &[MscTransfer]) -> Option<Vec<u8>> {
    let (mut channel, image, peers) = usbredir_channel_attaching_a_disk().await;
    let TestChannelPeers {
        mut peer,
        mut events,
    } = peers;

    let mut bytes = Vec::new();
    let mut id = 1u32;
    for transfer in transfers {
        let cbw = write_10_cbw(id, transfer.lba, transfer.blocks);
        let (msg_type, frame) = bulk_packet_message(id, MSC_EP_BULK_OUT, cbw.len(), &cbw);
        bytes.extend_from_slice(&make_message(msg_type, &frame));
        id += 1;
        for len in &transfer.packet_lens {
            let data = vec![MSC_WRITE_FILL; *len];
            let (msg_type, frame) = bulk_packet_message(id, MSC_EP_BULK_OUT, data.len(), &data);
            bytes.extend_from_slice(&make_message(msg_type, &frame));
            id += 1;
        }
        let (msg_type, frame) = bulk_packet_message(id, MSC_EP_BULK_IN, 32, &[]);
        bytes.extend_from_slice(&make_message(msg_type, &frame));
        id += 1;
    }

    // The disk has to be attached before the first packet arrives, or
    // every packet takes the no-backend path and the property is about
    // nothing. Only the run loop can attach it -- the command arm lives
    // in its `select!` -- so the loop and the thing that waits for the
    // attach run together, and the channel says when the disk is there
    // by emitting the event the GUI listens for. Writing the packets
    // from inside that same future is what orders them after it.
    let driver = async {
        let attached = loop {
            match tokio::time::timeout(TEST_TIMEOUT, events.recv()).await {
                Ok(Some(ChannelEvent::UsbDeviceConnected { .. })) => break true,
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break false,
            }
        };
        if attached {
            peer.write_all(&bytes)
                .await
                .expect("the peer writes the framed bytes");
        }
        // Closed either way, so a run loop with nothing to read still
        // ends rather than being left to the timeout.
        peer.shutdown()
            .await
            .expect("the peer closes its write half");
        attached
    };
    let (ran, attached) = tokio::join!(tokio::time::timeout(TEST_TIMEOUT, channel.run()), driver);
    if ran.is_err() || !attached {
        return None;
    }
    Some(std::fs::read(image.path()).expect("read the image back"))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(HEAVY_PROPTEST_CASES))]

    /// Inventory item 4: no sequence of messages writes more bytes to a
    /// virtual disk image than the SCSI command that opened the
    /// data-out phase declared, or outside the image's own block
    /// count.
    ///
    /// Both halves are asserted against the file rather than against a
    /// counter, which is what makes this the item rather than a proxy
    /// for it: the image's length may not change, and every byte of it
    /// that differs from what it was filled with has to lie inside a
    /// region some `WRITE(10)` in the sequence both declared and could
    /// legally reach. A command naming blocks past the image declares
    /// no region at all, so a write it managed to make fails here.
    ///
    /// "More bytes than declared" follows from containment: the
    /// declared regions hold exactly the declared byte count between
    /// them, so a byte beyond it is a byte outside them.
    #[test]
    #[cfg(feature = "usbredir")]
    fn no_sequence_writes_past_what_a_scsi_command_declared(
        transfers in prop::collection::vec(
            (
                prop_oneof![0u32..10, Just(u32::MAX), any::<u32>()],
                0u16..4,
                prop::collection::vec(0usize..1100, 1..3),
            ).prop_map(|(lba, blocks, packet_lens)| MscTransfer { lba, blocks, packet_lens }),
            1..4,
        ),
    ) {
        let image = runtime().block_on(run_msc_transfers(&transfers));
        let Some(image) = image else {
            return Err(TestCaseError::fail(
                "usbredir: the run loop never ended with the disk attached".to_owned(),
            ));
        };
        let size = (MSC_DISK_BLOCKS * MSC_BLOCK_SIZE) as usize;
        prop_assert_eq!(
            image.len(),
            size,
            "usbredir: the image's length changed, so something wrote past its block count"
        );

        // Every region a command in this sequence both declared and
        // could legally reach. A zero-block transfer declares nothing,
        // and one naming blocks past the last is refused outright, so
        // neither contributes a region.
        let declared: Vec<(usize, usize)> = transfers
            .iter()
            .filter(|t| {
                t.blocks > 0 && u64::from(t.lba) + u64::from(t.blocks) <= MSC_DISK_BLOCKS
            })
            .map(|t| {
                let start = (u64::from(t.lba) * MSC_BLOCK_SIZE) as usize;
                (start, start + (u64::from(t.blocks) * MSC_BLOCK_SIZE) as usize)
            })
            .collect();
        for (offset, byte) in image.iter().enumerate() {
            if *byte == MSC_IMAGE_FILL {
                continue;
            }
            prop_assert!(
                declared.iter().any(|(from, to)| offset >= *from && offset < *to),
                "usbredir: byte {offset} was written and no command declared it; \
                 declared={declared:?}, transfers={transfers:?}",
            );
        }
    }
}

/// And a legal write really does reach the image through all of that.
///
/// Without this the bound above would hold for a harness whose packets
/// never reached a disk at all -- which is what `test_support`'s
/// device-less constructor would have given it.
#[cfg(feature = "usbredir")]
#[tokio::test]
async fn a_declared_write_reaches_the_image() {
    let image = run_msc_transfers(&[MscTransfer {
        lba: 1,
        blocks: 1,
        packet_lens: vec![MSC_BLOCK_SIZE as usize],
    }])
    .await
    .expect("the run loop ends with the disk attached");

    let block = MSC_BLOCK_SIZE as usize;
    assert!(
        image[block..2 * block].iter().all(|b| *b == MSC_WRITE_FILL),
        "the declared block has to carry what the data-out phase sent"
    );
    assert!(
        image[..block].iter().all(|b| *b == MSC_IMAGE_FILL)
            && image[2 * block..].iter().all(|b| *b == MSC_IMAGE_FILL),
        "and nothing outside it may have moved"
    );
}

/// An overshooting data-out phase writes nothing, through the same
/// path: the bound above is the generic form of this refusal.
#[cfg(feature = "usbredir")]
#[tokio::test]
async fn an_overshooting_data_out_writes_nothing() {
    let image = run_msc_transfers(&[MscTransfer {
        lba: 0,
        blocks: 1,
        packet_lens: vec![MSC_BLOCK_SIZE as usize + 1],
    }])
    .await
    .expect("the run loop ends with the disk attached");

    assert!(
        image.iter().all(|b| *b == MSC_IMAGE_FILL),
        "a data-out phase that overshot its declared length must have written nothing"
    );
}

// ── Inventory item 5: the webdav channel's liveness ──────────────────

/// A `WebdavChannel` with `dir` as its `--share-dir`, and the snapshot
/// handle its client count is published through.
///
/// The share is not established here: `new` only records it, and
/// `run_loop` turns it into a server on startup through the same
/// `ShareDirectory` command the GUI sends. That is why item 5's
/// property drives the read loop rather than the handler -- a channel
/// whose dispatch is called directly has no server, so every mux frame
/// takes the no-share path and the mux-client machinery is never
/// reached. `test_support`'s constructor shares nothing at all, for the
/// reason its comment gives, which is the gap this closes.
#[cfg(feature = "webdav")]
async fn webdav_channel_sharing(
    dir: &std::path::Path,
) -> (
    super::WebdavChannel,
    Arc<Mutex<crate::snapshots::WebdavSnapshot>>,
    TestChannelPeers,
) {
    let (stream, events, peers) = loopback().await;
    let (_webdav_tx, webdav_rx) = tokio::sync::mpsc::channel(8);
    let snapshot = Arc::new(Mutex::new(crate::snapshots::WebdavSnapshot::default()));
    let channel = super::WebdavChannel::new(
        stream,
        events,
        webdav_rx,
        Some(crate::ShareDirConfig {
            path: dir.to_path_buf(),
            read_only: true,
        }),
        None,
        Arc::new(crate::ByteCounter::new()),
        Arc::new(NullTraffic::new()),
        Arc::clone(&snapshot),
        crate::LogConfig::default(),
    );
    (channel, snapshot, peers)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(HEAVY_PROPTEST_CASES))]

    /// Inventory item 5: no sequence of mux frames leaves the webdav
    /// channel unable to answer a `PING`.
    ///
    /// This is the shared-directory half of the liveness property the
    /// universal gate above already asserts for every channel, not a
    /// second copy of it: it reuses that property's `PING` body, its
    /// expected `PONG` bytes and its framing helper, and differs only
    /// in where the channel is driven and what it is holding while it
    /// is. The universal one runs against a channel sharing nothing,
    /// so every frame takes the no-share path; here a directory is
    /// shared, a mux client really exists, and the frames reach the
    /// demultiplexer, the per-client duplex and the response pump --
    /// the machinery the inventory called the one a value-oriented
    /// guard would miss entirely.
    ///
    /// Driven through the read loop because that is the only entry
    /// point that establishes the share, and the loop is also what
    /// pumps each client's responses, so a channel that wedged on a
    /// client's response would never reach the `PING` at the end.
    #[test]
    #[cfg(feature = "webdav")]
    fn no_sequence_of_mux_frames_stops_the_webdav_channel_answering_a_ping(
        sequence in prop::collection::vec((0i64..3, arbitrary_payload()), 1..8),
    ) {
        let outcome = runtime().block_on(async {
            let dir = tempfile::tempdir().expect("a directory to share");
            std::fs::write(dir.path().join("shared.txt"), b"shared")
                .expect("a file in the shared directory");
            let (mut channel, snapshot, peers) = webdav_channel_sharing(dir.path()).await;
            let TestChannelPeers {
                mut peer,
                events: _events,
            } = peers;

            let id = 0x5157_u32;
            let mut messages: Vec<(u16, Vec<u8>)> = sequence
                .iter()
                .map(|(client_id, data)| {
                    (
                        shakenfist_spice_protocol::constants::spicevmc_server::DATA,
                        crate::webdav::mux::encode_mux_frame(*client_id, data),
                    )
                })
                .collect();
            messages.push((main_server::PING, ping_body(id)));

            let mut bytes = Vec::new();
            for (msg_type, payload) in &messages {
                bytes.extend_from_slice(&make_message(*msg_type, payload));
            }
            let driver = async {
                peer.write_all(&bytes)
                    .await
                    .expect("the peer writes the framed bytes");
                peer.shutdown()
                    .await
                    .expect("the peer closes its write half");
                peer
            };
            let (ran, mut peer) =
                tokio::join!(tokio::time::timeout(TEST_TIMEOUT, channel.run()), driver);
            let Ok(ran) = ran else {
                return Err("the read loop never ended after its peer closed".to_owned());
            };
            if ran.is_err() {
                // A refusal ends the session, exactly as it does for
                // the universal liveness property, so what the channel
                // does after it is not a property of anything.
                return Ok(None);
            }
            let answered = peer_wrote(&mut peer, &expected_pong(id)).await;
            let clients = snapshot
                .lock()
                .expect("lock poisoned")
                .http_requests_received;
            Ok(Some((answered, clients)))
        });
        let measured = match outcome {
            Ok(measured) => measured,
            Err(why) => return Err(TestCaseError::fail(format!("webdav: {why}"))),
        };
        if let Some((answered, clients)) = measured {
            prop_assert!(answered, "webdav: {}", PONG_MISSING);
            // Non-vacuity: a frame carrying data has to have produced a
            // mux client, or this is the no-share path again under a
            // different name.
            if sequence.iter().any(|(_, data)| !data.is_empty()) {
                prop_assert!(
                    clients >= 1,
                    "webdav: {} frames with data produced no mux client at all",
                    sequence.len(),
                );
            }
        }
    }
}
