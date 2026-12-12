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

use proptest::prelude::*;
use shakenfist_spice_protocol::constants::{
    cursor_server, display_server, inputs_server, main_client, main_server, playback_server,
};
use shakenfist_spice_protocol::logging::message_names;
use shakenfist_spice_protocol::messages::{make_message, Ping, Pong, WireType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::test_support::{HarnessDispatch, TestChannelPeers};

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
async fn peer_wrote(peers: &mut TestChannelPeers, needle: &[u8]) -> bool {
    let mut seen = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        if seen.windows(needle.len()).any(|window| window == needle) {
            return true;
        }
        match tokio::time::timeout(PEER_QUIET_TIMEOUT, peers.peer.read(&mut chunk)).await {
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
                        if peer_wrote(&mut peers, &expected_pong(id)).await {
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
