//! Proves a channel handler allocates a bounded multiple of the message
//! body it was handed.
//!
//! The canonical finding this guards against was a server-chosen `u32`
//! reaching `vec![0i16; 0xffffffff]`: an 8 GiB allocation asked for by
//! a 14-byte message. Linux overcommits and zeroed pages are lazy, so
//! the process RSS need never approach 8 GiB -- the only reliable
//! observation is the *request*, which means hooking the allocator.
//!
//! This is an integration test because the hook is a
//! `#[global_allocator]`, which replaces the allocator for a whole test
//! binary. Installed in `src/` under `cfg(test)` it would count the
//! allocations of every other unit test in the crate; here it is
//! confined to this one binary, exactly as
//! `shakenfist-spice-compression/tests/glz_shared_source.rs` confines
//! its own counter.
//!
//! ## What the counter cannot see
//!
//! The count is per thread, so it is only meaningful for work that runs
//! inline on the calling thread. The runtime here is a current-thread
//! one for that reason. Work a handler moves onto `spawn_blocking` or a
//! spawned task allocates where this cannot see, and the measurement
//! would silently under-report rather than fail.
//!
//! Checked for each channel measured below, as of this test:
//!
//! * **display, cursor, playback, inputs, usbredir** spawn nothing from
//!   dispatch. Their decode and mixing work, GLZ and Opus included,
//!   runs inline.
//! * **main** moves host-clipboard reads to `tokio::task::spawn_blocking`
//!   (`read_host_clipboard_for_guest`, `poll_host_clipboard`), but both
//!   return at once when no clipboard backend is attached, and the
//!   harness attaches none. So nothing leaves this thread, and the
//!   allocation of a clipboard read is out of scope here rather than
//!   mismeasured.
//! * **webdav** spawns a hyper task and a reader task per new mux client
//!   -- but only when a directory is shared, and the harness shares
//!   none, so every frame takes the no-share path. What the shared-
//!   directory path allocates inside those tasks is therefore *not*
//!   measured by this file, and is left to the fuzz target's
//!   `-malloc_limit_mb`, which hooks the allocator process-wide.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use shakenfist_spice_protocol::constants::{
    cursor_server, display_server, inputs_server, main_server, playback_server,
};
use shakenfist_spice_protocol::messages::{Ping, WireType};
use shakenfist_spice_renderer::channels::test_support::HarnessDispatch;

thread_local! {
    static BYTES: Cell<usize> = const { Cell::new(0) };
}

/// Counts the bytes this thread allocates. A growing `realloc` is
/// charged its growth and a shrinking one nothing, so the count is the
/// most memory the thread asked for, not the number of bytes copied.
struct Counting;

// SAFETY: every method forwards to `System` with the layout it was
// given; the counter is a thread-local `Cell<usize>` with a const
// initialiser, so no allocation happens inside the allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        add(new_size.saturating_sub(layout.size()));
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn add(bytes: usize) {
    // `try_with` rather than `with`: during thread teardown the
    // thread-local is gone and an allocation there must not panic.
    let _ = BYTES.try_with(|counter| counter.set(counter.get().saturating_add(bytes)));
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Run `f`, returning its value and the bytes allocated on this thread
/// while it ran.
fn measure<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = BYTES.with(Cell::get);
    let value = f();
    let after = BYTES.with(Cell::get);
    (value, after.saturating_sub(before))
}

/// How many times its own length a message body may cost in
/// allocation, over and above [`FIXED_OVERHEAD_ALLOWANCE`].
///
/// The heaviest ratio any handler reaches on the sweep below is the
/// webdav channel's mux demuxer, which allocates about eight times a
/// 16 KiB `SPICEVMC_DATA` body as it accumulates, frames and hands on
/// what the body carries; usbredir's is about four. Thirty-two is four
/// times the worst of those -- loose enough that a decoder which grows
/// a buffer one more time does not fail the build, and tight enough
/// that it cannot absorb an allocation a *length field* chose. The bug
/// class this exists for is four to six orders of magnitude out, not
/// one: a server-chosen `u32` reaching `vec![0i16; 0xffffffff]` is
/// 8 GiB from a 14-byte message, and a declared 1024x1024 RGBA surface
/// is 4 MiB from a 32-byte one.
const ALLOCATION_BOUND_MULTIPLE: usize = 32;

/// What a handler may allocate regardless of how short its message was,
/// in bytes.
///
/// A multiple alone cannot be the whole bound: a handler formats a log
/// key, grows a `Vec` to its minimum capacity and builds a reply frame
/// whether the body was a thousand bytes or none, so a pure ratio makes
/// the zero-length case unsatisfiable. The measured fixed cost is
/// between 290 bytes (playback) and 3 146 bytes (usbredir, which also
/// writes a reply); 16 KiB is roughly five times the worst of those.
/// This is the half of the bound that does the work on short bodies,
/// which is where the server-chosen-value bug class lives, so it is
/// deliberately the tighter half.
const FIXED_OVERHEAD_ALLOWANCE: usize = 16 * 1024;

/// What a body of `len` bytes may cost: a fixed overhead allowance plus
/// a bounded multiple of the body itself.
fn allocation_bound(len: usize) -> usize {
    FIXED_OVERHEAD_ALLOWANCE + ALLOCATION_BOUND_MULTIPLE * len
}

/// What a well-formed `PING` is allowed to allocate.
///
/// The canary. A `PING` is twelve bytes in, an eighteen-byte `PONG`
/// out, and the handler's own bookkeeping besides; the measured cost is
/// 290 to 3 146 bytes depending on the channel, so 8 KiB is between two
/// and twenty-eight times what it takes -- and half of what
/// [`allocation_bound`] allows a twelve-byte body. A bound that had
/// grown accidentally enormous would still pass the sweep below; it
/// cannot pass this. The canary runs *first*, so the sweep's numbers
/// are only read once the counter has been shown to be watching.
const CANARY_CEILING_BYTES: usize = 8 * 1024;

/// A current-thread runtime, so every handler polls on the measuring
/// thread.
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime")
}

/// Bodies driven through every opcode.
///
/// The lengths straddle the protocol's fixed body sizes and then run
/// well past them, up to 64 KiB. Both halves matter: a short body is
/// where the fixed cost of handling a message dominates and
/// `FIXED_OVERHEAD_ALLOWANCE` is what keeps the property honest, and a
/// long body is the only place the *multiple* is exercised at all --
/// where a handler that buffers its body a few times over, or expands
/// it, would show. The all-`0xFF` fill is the shape that matters most:
/// it reads as `u32::MAX` in every length, count and dimension field a
/// body has.
fn bodies() -> Vec<Vec<u8>> {
    const FILLS: &[u8] = &[0x00, 0xFF, 0x80];
    let mut out = Vec::new();
    for len in [
        0usize,
        1,
        4,
        12,
        13,
        16,
        17,
        28,
        32,
        33,
        64,
        257,
        1024,
        4096,
        16 * 1024,
        64 * 1024,
    ] {
        for &fill in FILLS {
            out.push(vec![fill; len]);
        }
        out.push((0..len).map(|byte| byte as u8).collect());
    }
    out
}

/// A well-formed `PING` body carrying `id`.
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

/// The seven base server opcodes every channel carries.
const COMMON_SERVER_OPCODES: &[u16] = &[
    main_server::MIGRATE,
    main_server::MIGRATE_DATA,
    main_server::SET_ACK,
    main_server::PING,
    main_server::WAIT_FOR_CHANNELS,
    main_server::DISCONNECTING,
    main_server::NOTIFY,
];

/// The heaviest allocation seen in one channel's sweep, relative to
/// the bound that body earns.
///
/// Kept so the sweep runs to the end and then reports its worst
/// offender in one assertion: a run that stops at the first body over
/// the bound has to be repeated to find the one that matters.
#[derive(Default)]
struct Worst {
    msg_type: u16,
    body_len: usize,
    allocated: usize,
    /// `allocated` as a fraction of the bound its body earns, scaled up
    /// so the comparison does not lose everything below 1:1 to integer
    /// division.
    score: usize,
}

impl Worst {
    fn offer(&mut self, msg_type: u16, body_len: usize, allocated: usize) {
        // Scored against the bound the body earns, so the worst case is
        // the one closest to failing rather than simply the largest.
        let score = allocated.saturating_mul(1024) / allocation_bound(body_len);
        if score > self.score {
            *self = Worst {
                msg_type,
                body_len,
                allocated,
                score,
            };
        }
    }
}

/// The allocation property, written once and named per channel.
macro_rules! allocation_property {
    ($test:ident, $channel:literal, $build:path, $own:expr) => {
        #[test]
        fn $test() {
            let rt = runtime();
            let opcodes: Vec<u16> = COMMON_SERVER_OPCODES.iter().chain($own).copied().collect();
            let bodies = bodies();

            // The canary, on a fresh channel: a known-good message of a
            // known size stays far inside the bound, and allocates
            // something, which is the evidence that the counter is
            // still watching the thread the handler ran on.
            let (mut channel, _peers) = rt.block_on($build());
            let body = ping_body(0x5157);
            let (outcome, allocated) =
                measure(|| rt.block_on(channel.harness_handle_message(main_server::PING, &body)));
            outcome.expect("every channel answers a well-formed PING");
            assert!(
                allocated > 0,
                "{}: answering a PING allocated nothing, so the counter has stopped seeing \
                 the handler's work and every bound above passed vacuously",
                $channel,
            );
            assert!(
                allocated <= CANARY_CEILING_BYTES,
                "{}: answering a {}-byte PING allocated {} bytes, over the {}-byte canary \
                 ceiling",
                $channel,
                body.len(),
                allocated,
                CANARY_CEILING_BYTES,
            );

            // The worst case over the whole sweep, reported in one
            // assertion rather than aborting on the first body that
            // crosses the bound: the worst offender is the useful
            // thing to read, and a run that stops at the first is a
            // run that has to be repeated to find it.
            let mut worst = Worst::default();
            for &msg_type in &opcodes {
                // A fresh channel per opcode, so one arm's state cannot
                // excuse another arm's allocation.
                let (mut channel, _peers) = rt.block_on($build());
                for body in &bodies {
                    let (_outcome, allocated) =
                        measure(|| rt.block_on(channel.harness_handle_message(msg_type, body)));
                    worst.offer(msg_type, body.len(), allocated);
                }
            }

            assert!(
                worst.allocated <= allocation_bound(worst.body_len),
                "{}: opcode {} allocated {} bytes for a {}-byte body, over the {}-byte bound \
                 ({} bytes fixed plus {} times the body)",
                $channel,
                worst.msg_type,
                worst.allocated,
                worst.body_len,
                allocation_bound(worst.body_len),
                FIXED_OVERHEAD_ALLOWANCE,
                ALLOCATION_BOUND_MULTIPLE,
            );
        }
    };
}

allocation_property!(
    main_allocates_a_bounded_multiple_of_its_body,
    "main",
    shakenfist_spice_renderer::channels::test_support::harness_main_channel,
    &[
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
    ]
);

allocation_property!(
    display_allocates_a_bounded_multiple_of_its_body,
    "display",
    shakenfist_spice_renderer::channels::test_support::harness_display_channel,
    &[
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
    ]
);

allocation_property!(
    cursor_allocates_a_bounded_multiple_of_its_body,
    "cursor",
    shakenfist_spice_renderer::channels::test_support::harness_cursor_channel,
    &[
        cursor_server::INIT,
        cursor_server::RESET,
        cursor_server::SET,
        cursor_server::MOVE,
        cursor_server::HIDE,
        cursor_server::TRAIL,
        cursor_server::INVALIDATE_ONE,
        cursor_server::INVALIDATE_ALL,
    ]
);

allocation_property!(
    playback_allocates_a_bounded_multiple_of_its_body,
    "playback",
    shakenfist_spice_renderer::channels::test_support::harness_playback_channel,
    &[
        playback_server::DATA,
        playback_server::MODE,
        playback_server::START,
        playback_server::STOP,
        playback_server::VOLUME,
        playback_server::MUTE,
        playback_server::LATENCY,
    ]
);

allocation_property!(
    inputs_allocates_a_bounded_multiple_of_its_body,
    "inputs",
    shakenfist_spice_renderer::channels::test_support::harness_inputs_channel,
    &[
        inputs_server::INIT,
        inputs_server::KEY_MODIFIERS,
        inputs_server::MOUSE_MOTION_ACK,
    ]
);

#[cfg(feature = "usbredir")]
allocation_property!(
    usbredir_allocates_a_bounded_multiple_of_its_body,
    "usbredir",
    shakenfist_spice_renderer::channels::test_support::harness_usbredir_channel,
    &[
        shakenfist_spice_protocol::constants::spicevmc_server::DATA,
        shakenfist_spice_protocol::constants::spicevmc_server::COMPRESSED_DATA,
    ]
);

#[cfg(feature = "webdav")]
allocation_property!(
    webdav_allocates_a_bounded_multiple_of_its_body,
    "webdav",
    shakenfist_spice_renderer::channels::test_support::harness_webdav_channel,
    &[
        shakenfist_spice_protocol::constants::spicevmc_server::DATA,
        shakenfist_spice_protocol::constants::spicevmc_server::COMPRESSED_DATA,
        shakenfist_spice_protocol::constants::port_server::INIT,
        shakenfist_spice_protocol::constants::port_server::EVENT,
    ]
);
