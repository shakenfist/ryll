#![no_main]

use libfuzzer_sys::fuzz_target;
use shakenfist_spice_renderer::channels::test_support::{
    harness_cursor_channel, harness_display_channel, harness_inputs_channel, harness_main_channel,
    harness_playback_channel, harness_usbredir_channel, harness_webdav_channel, HarnessDispatch,
    TestChannelPeers,
};

// Every channel's message handler, driven with the `(msg_type, payload)`
// pairs a SPICE server chooses. The parser targets beside this one stop at
// the decode: this one carries on into the arm that acts on what was
// decoded, which is where a server-chosen length becomes an allocation, a
// loop bound or a write. The handler is reached through the renderer's
// `harness` feature, which exports one dispatch entry point per channel
// without making the channels' own methods part of that crate's surface.
//
// The memory ceiling is the point of running this under libFuzzer rather
// than only as an in-tree property test: `-malloc_limit_mb` in the
// `fuzz-smoke-%` rule aborts on an allocation *request* above the limit, so
// a zeroed multi-gigabyte `vec!` asked for by a fourteen-byte message fails
// here even though its pages are never touched. A counting allocator in a
// test can only watch the thread it runs on; this watches the process, which
// is the only way the work a handler moves onto a spawned task is covered at
// all.
//
// ## What an iteration costs, and what that means
//
// Each iteration binds a `127.0.0.1` listener, connects, accepts, and builds
// a fresh current-thread tokio runtime, then throws all of it away. That is
// tens of microseconds of syscalls against a handler call measured in
// hundreds of nanoseconds. Three 30-second runs on a 16-core host did
// 18 000, 19 100 and 20 100 executions, so about 600 per second averaged
// over a run; the instantaneous rate starts near 7 000 on the shortest
// inputs and falls away as libFuzzer lengthens them. Against the 10^5 per
// second coverage-guided fuzzing wants, the nightly's 30-second budget
// therefore buys about twenty thousand inputs, not millions. That makes
// this a build-and-doesn't-panic gate like its siblings: it proves the
// seven handlers survived the inputs it did reach, and it is not a campaign
// and should not be read as one. Deeper search over this entry point is
// bought by the in-tree property gate, whose structured strategies sweep
// every named opcode by construction; long coverage-guided runs are
// shakenfist/ryll#135.
//
// A fresh channel per iteration is deliberate rather than an oversight: a
// channel reused across iterations would carry state libFuzzer cannot see
// into the next input, so a crash would not reproduce from its own
// reproducer file.
//
// ## How the input is split
//
// One iteration feeds *several* messages to one channel, because the
// expensive part is the setup and because the second message is where a
// handler that accepted junk and wedged its own state shows it:
//
//   byte 0            channel selector, modulo the seven channels
//   then, repeating:  msg_type as 2 bytes little-endian,
//                     body length as 2 bytes little-endian,
//                     that many body bytes
//
// A declared length longer than what is left takes the rest of the input, so
// a mutation that grows the length field still produces a message rather
// than being discarded. The run stops at the first handler that returns
// `Err`, which is what the real read loop does with it -- the channel is
// ending, and messages after that one are messages no client would ever
// dispatch. It also stops after `MAX_MESSAGES`, so one input cannot spend
// the whole budget. At libFuzzer's default `-max_len` of 4096 an input holds
// about sixteen small messages or one large one, and the selector byte means
// a given input only ever drives one channel.
//
// Replies the handler writes go into the loopback socket and nothing reads
// them, so they are drained between messages. Sixteen messages' replies
// will not normally fill a socket buffer, but a sequence that provoked a
// large reply from each would, and a handler blocked mid-write then surfaces
// as a libFuzzer timeout rather than as the bug it is not. Draining is also
// what the server at the other end of a real channel does.

/// The channels the selector byte chooses between: main, display, cursor,
/// playback, inputs, usbredir and webdav. The last two are compiled because
/// this crate names the renderer's `usbredir` and `webdav` features; a build
/// without them would not link their constructors at all, so there is no
/// `cfg` here to get subtly wrong.
const CHANNELS: u8 = 7;

/// The most messages one input feeds to one channel.
///
/// A bound rather than "until the input runs out" so that a single
/// pathological input cannot sit in the handler for the whole smoke run. At
/// the default input length this is rarely the binding limit; it is the
/// guard for a long input out of the corpus.
const MAX_MESSAGES: usize = 16;

/// Read whatever the channel has written and throw it away.
///
/// Non-blocking: `try_read` returns `WouldBlock` when the socket is empty,
/// which ends the loop, and 0 on a closed peer.
fn drain(peers: &TestChannelPeers) {
    let mut buf = [0u8; 4096];
    while let Ok(read) = peers.peer.try_read(&mut buf) {
        if read == 0 {
            break;
        }
    }
}

/// Cut `input` into messages as the header above describes and hand each to
/// the channel, stopping at the first refusal or at [`MAX_MESSAGES`].
async fn feed(channel: &mut impl HarnessDispatch, peers: &TestChannelPeers, input: &[u8]) {
    let mut rest = input;
    for _ in 0..MAX_MESSAGES {
        let [type_low, type_high, len_low, len_high, body @ ..] = rest else {
            return;
        };
        let msg_type = u16::from_le_bytes([*type_low, *type_high]);
        let len = usize::from(u16::from_le_bytes([*len_low, *len_high])).min(body.len());
        let (payload, tail) = body.split_at(len);
        if channel
            .harness_handle_message(msg_type, payload)
            .await
            .is_err()
        {
            return;
        }
        drain(peers);
        rest = tail;
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&selector, messages)) = data.split_first() else {
        return;
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");

    runtime.block_on(async {
        match selector % CHANNELS {
            0 => {
                let (mut channel, peers) = harness_main_channel().await;
                feed(&mut channel, &peers, messages).await;
            }
            1 => {
                let (mut channel, peers) = harness_display_channel().await;
                feed(&mut channel, &peers, messages).await;
            }
            2 => {
                let (mut channel, peers) = harness_cursor_channel().await;
                feed(&mut channel, &peers, messages).await;
            }
            3 => {
                let (mut channel, peers) = harness_playback_channel().await;
                feed(&mut channel, &peers, messages).await;
            }
            4 => {
                let (mut channel, peers) = harness_inputs_channel().await;
                feed(&mut channel, &peers, messages).await;
            }
            5 => {
                let (mut channel, peers) = harness_usbredir_channel().await;
                feed(&mut channel, &peers, messages).await;
            }
            _ => {
                let (mut channel, peers) = harness_webdav_channel().await;
                feed(&mut channel, &peers, messages).await;
            }
        }
    });
});
