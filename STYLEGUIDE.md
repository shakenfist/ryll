# Ryll Style Guide

Conventions and patterns for the ryll codebase. New code should follow
these patterns for consistency. See `AGENTS.md` for a full table of
protocol reference sources. Key references:

- **shakenfist/kerbside** -- Python SPICE proxy with protocol docs in
  `docs/` and a reference test client in `testclient/ryll/`
- `/srv/src-reference/spice/spice-protocol/` -- canonical SPICE enum
  definitions and message structures
- `/srv/src-reference/spice/spice-gtk/` -- reference C client
- `/srv/src-reference/qemu/qemu/ui/spice-*` -- server-side SPICE

## General

- Wrap lines at 120 characters.
- Use single quotes for Rust strings where the language permits (raw
  strings, byte strings). Standard `"strings"` are fine everywhere else
  since Rust requires them.
- Trim trailing whitespace.
- All code must pass `pre-commit run --all-files` (rustfmt, clippy with
  `-D warnings`, shellcheck).

## Channel handler structure

Every channel handler follows the same skeleton. Keep them consistent --
when you add a new channel, copy the structure from an existing one.

The skeleton describes the code's shape, not its file layout. A handler large enough to split into a
`<channel>/` directory keeps the same skeleton across its child modules; the display channel is the precedent
(`display/send.rs` holds its `send_with_log` / `send` pair).

### Struct field ordering

```rust
pub struct FooChannel {
    stream: SpiceStream,                    // wire connection (always first)
    event_tx: mpsc::Sender<ChannelEvent>,   // outbound events
    input_rx: mpsc::Receiver<InputEvent>,   // inbound events (inputs channel only)
    buffer: Vec<u8>,                        // message accumulation buffer

    // Channel-specific state
    previous_images: HashMap<u64, Vec<u8>>, // (display only, etc.)

    // ACK management (omit for main channel)
    ack_generation: u32,
    ack_window: u32,
    message_count: u32,
    last_ack: u32,

    // Telemetry (always last)
    bytes_in: u64,
    bytes_out: u64,
}
```

### Run loop

All channels use the same loop pattern:

```rust
pub async fn run(&mut self) -> Result<()> {
    info!("channel_name: channel started");

    loop {
        let mut chunk = [0u8; CHUNK_SIZE];
        let n = match &mut self.stream { ... };

        if n == 0 {
            info!("channel_name: channel disconnected");
            self.event_tx.send(ChannelEvent::Disconnected(...)).await.ok();
            break;
        }

        self.buffer.extend_from_slice(&chunk[..n]);
        self.bytes_in += n as u64;
        self.process_messages().await?;
    }
    Ok(())
}
```

Chunk sizes: 4KB for low-bandwidth channels (main, cursor, inputs),
256KB for display.

### Message dispatch

```rust
async fn handle_message(&mut self, msg_type: u16, payload: &[u8]) -> Result<()> {
    let msg_type_str = message_names::channel_server(msg_type);

    if settings::is_verbose() {
        logging::log_message("received", "channel_name", msg_type, msg_type_str, ...);
    }

    match msg_type {
        channel_server::KNOWN_TYPE => { ... }
        _ => {
            logging::log_unknown("channel_name", "received", msg_type, ...);
        }
    }
    Ok(())
}
```

### Send helpers

Every channel implements an identical pair:

```rust
async fn send_with_log(&mut self, msg_type: u16, data: &[u8]) -> Result<()> {
    if settings::is_verbose() {
        let msg_type_str = message_names::channel_client(msg_type);
        let payload_size = data.len().saturating_sub(6) as u32;
        logging::log_message("sent", "channel_name", msg_type, msg_type_str, payload_size);
    }
    self.send(data).await
}

async fn send(&mut self, data: &[u8]) -> Result<()> {
    self.stream.write_all(data).await?;
    self.stream.flush().await?;
    self.bytes_out += data.len() as u64;
    Ok(())
}
```

### ACK handling

Channels that receive `SET_ACK` track `ack_generation` and `ack_window`,
and send `ACK` when `message_count - last_ack >= ack_window`. The main
channel is the exception -- it responds to `SET_ACK` with `ACK_SYNC` but
does not track a message window.

## Logging

### Channel name prefix

All log messages from channel handlers must include the channel name:

```rust
info!("display: surface created: id={}, {}x{}", ...);
warn!("inputs: read error: {}", e);
debug!("cursor: hide");
```

The structured logging helpers (`logging::log_message`,
`logging::log_unknown`) already include the channel name as a parameter.

### Verbose and intimate guards

- `settings::is_verbose()` gates detailed protocol logging. All
  channels use this.
- `settings::is_intimate()` additionally gates keystroke/mouse logging.
  Only the inputs channel uses this.
- Never log passwords or authentication material at any level.

### Log levels

| Level | Use for |
|-------|---------|
| `info!` | Session lifecycle (connect, disconnect, init), surface create/destroy |
| `debug!` | Per-message details when not in verbose mode, draw operations |
| `warn_once!` | Anything a server can send again and again: malformed messages, decode failures, cache misses (see "warn_once for protocol gaps") |
| `warn!` | Recoverable errors a server cannot repeat at will (a failed audio device, a local I/O error) |
| `error!` | Only via `tracing::error!` in `ryll/src/app/` and `ryll/src/main.rs`, for fatal connection errors |

### Adding a new message type

When adding support for a new SPICE message:

1. Add the constant to the appropriate module in `protocol/constants.rs`.
2. Add the name mapping in the corresponding `message_names::` function
   in `protocol/logging.rs`.
3. Add the handler in the channel's `handle_message` match arm.
4. If the message has structured fields, add a type in the channel's
   submodule of `shakenfist-spice-protocol/src/messages/`.

Keep constants.rs and logging.rs in sync -- every constant should have
a name mapping so it doesn't show as "unknown" in logs.

### warn_once for protocol gaps

Any time the client deliberately drops, partially-handles, or falls
back on something it received from the server, emit `warn_once!` with
a colon-delimited `"<channel>:<kind>:<detail>"` static key. This
includes:

* Known-but-unimplemented opcodes -- every such match arm calls
  `warn_once!("<channel>:unimpl:<opcode_name>", "...")` and then
  `log_unknown_once("<channel>", msg_type, payload)` for a
  first-occurrence hex dump.
* Ignored sub-features on an otherwise-handled op -- non-`OP_PUT`
  ROP descriptors, non-solid brushes, non-null `SpiceQMask`, non-zero
  `alpha_flags`, etc. Key shape:
  `"<channel>:<opcode>:<subfeature>"`.
* Decode failures the channel recovers from (malformed image,
  truncated payload) -- key shape `"<channel>:<opcode>:<failure>"`.

Rules:

* Keys must be `&'static str`; use string literals at call sites.
  For dynamically-composed keys (e.g. `log_unknown_once` keying off
  `channel × msg_type`), use `logging::intern_key`.
* One key per distinct kind per session -- do not vary by instance
  count or payload. Pedantic mode reads the key registry to build
  its gap counter; per-instance keys would blow it up.
* Silent repeats: `warn_once!` only fires its `tracing::warn!` the
  first time per session. The rest of the flow (skip / unmasked
  paint / etc.) still runs normally on every call.
* The truly-unknown-opcode `_ =>` arms in every channel handler
  call `logging::log_unknown_once(channel, msg_type, payload)`.
  `log_unknown_once` enters the same warn_once registry with key
  `"<channel>:hexdump:<msg_type>"`, hex-dumps the payload on first
  occurrence, and stays silent on repeats. The older `log_unknown`
  is no longer used in channel handlers.

The registry is append-only within a session; there is no
remove-or-reset API. Tests query via `warn_once_keys()` and key off
literal strings containing the test's own name to avoid
cross-pollination (`cargo test` runs tests in parallel against the
shared registry).

`shakenfist-spice-compression` does not depend on the protocol crate,
so it has a `warn_once!` of its own (`src/log_once.rs`) for the
decoders' refusals. It takes only literal keys, shaped
`"<codec>:<failure>"` (`"jpeg:<backend>:<failure>"` for one JPEG
backend's own failures), and its registry is separate: the renderer
still records each failed decode under its own
`display:decode_failure:...` key.

## Protocol message structs

Message types live in the per-channel submodules of
`shakenfist-spice-protocol/src/messages/` and implement `WireType`:

```rust
pub struct FooMessage {
    pub field_a: u32,
    pub field_b: u16,
}

impl WireType for FooMessage {
    fn read(r: &mut BoundedReader<'_>) -> Result<Self, LinkError> {
        Ok(FooMessage {
            field_a: r.read_u32()?,
            field_b: r.read_u16()?,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.field_a.to_le_bytes());
        out.extend_from_slice(&self.field_b.to_le_bytes());
    }
}
```

- Wire byte order is **little-endian** for all SPICE messages.
- `SPICE_ADDRESS` is **u32** in mini-header mode (not u64).
- The reader takes a `BoundedReader`, which checks bounds and overflow
  and never panics, and returns `LinkError`. The writer is infallible
  and appends to a `Vec<u8>`. `WireType::decode` parses a whole body.
- Types whose layout depends on negotiated capabilities implement
  `ClipboardWireType` instead and take that context as an argument.
- Every type has an `assert_round_trip` test, plus a test decoding
  hand-written bytes laid out from spice.proto, so a reader and writer
  that share a misunderstanding do not both pass.

## Image decompression

### Wire format

After the `ImageDescriptor` (18 bytes), the image data format
depends on the image type:

- **LZ_RGB (101) and GLZ_RGB (102)**: 4-byte `data_size` (u32 LE)
  prefix, then the LZ/GLZ stream. Skip the 4 bytes before passing
  to the decompressor.
- **ZLIB_GLZ_RGB (107)**: 8-byte header — `glz_data_size` (u32 LE)
  + `compressed_size` (u32 LE) — then zlib-compressed GLZ data.
  Decompress with zlib first, then pass to the GLZ decompressor.
- **LZ4 (109)**: 4-byte `data_size` (u32 LE) prefix, as a
  `BinaryData`. Its data is a 1-byte top-down flag, a 1-byte
  `SPICE_BITMAP_FMT_*`, then dependent LZ4 blocks each with a 4-byte
  big-endian length prefix; pass the data to `decompress_spice_lz4`.
- **JPEG_ALPHA (108)**: 9-byte header — `flags` (u8), `jpeg_size`
  (u32 LE), `data_size` (u32 LE) — then a JPEG and an LZ alpha stream;
  `JpegAlphaHeader::read_data` splits them.
- **Pixmap (0)**: raw BGRX pixels, no header.
- **FromCache (103)**: no pixel data, look up by `image_id`.

### Decompressor headers

LZ and GLZ headers are **big-endian** (unlike the rest of SPICE). LZ
magic is `b"  ZL"` (two spaces + ZL). GLZ magic is also `b"  ZL"`
(the image type in the ImageDescriptor distinguishes them, not the
magic).

### Pixel format

- Wire format: BGRX (blue, green, red, padding) -- 4 bytes per pixel.
- Internal format: RGBA (red, green, blue, alpha) -- 4 bytes per pixel.
- All decompressors and the Pixmap handler must convert BGRX to RGBA.
- Alpha is 255 (fully opaque) unless the wire format carries some.
  `decode_image_and_emit` makes images opaque on the primary surface,
  except for `DRAW_ALPHA_BLEND`.

### Dimension safety

Image dimensions come off the wire, so a malicious server chooses
them. It can claim a size that overflows `width * height * 4`, or one
that does not overflow but still asks for gigabytes. Checked
multiplication stops the first and not the second.

Size every decoded-image buffer with
`shakenfist_spice_compression::limits::rgba_len`, and refuse the
image when it returns `None`. Do not hand-roll the checked multiply
or pick a local cap: `rgba_len` applies the shared per-side and
total-pixel limits in one place, so every decoder refuses the same
images. Call it before the allocation, not after:

```rust
let Some(output_size) = limits::rgba_len(width as usize, height as usize) else {
    return Err(anyhow!("image dimensions refused: {}x{}", width, height));
};
let mut output = vec![0u8; output_size];
```

`DecompressedImage::new` and `new_glz` apply the same check to the
buffer they are given and return `None` when its length disagrees
with the dimensions, so a decoder's result is never paired with the
wrong geometry downstream. Treat that `None` as a decode failure.

### Server-chosen values

A parse that succeeds says the message was well formed, not that its
contents are usable. Any wire field whose every bit pattern is in
range — a `u32` count, a rate, a length — is whatever the server chose,
and `BoundedReader` will not refuse it.

Check such a field **where it is stored into channel state**, before
anything downstream can be sized or divided by it, and refuse the
whole message when it fails:

```rust
if !start.playable() {
    self.starts_refused = self.starts_refused.saturating_add(1);
    warn_once!("playback:start:unplayable", "playback: refusing START: ...");
    return Ok(());
}
```

Not at the point of use: in the playback channel the channel count
reaches a `vec![0i16; ch]` on the audio thread, several hops and one
thread away from the message, and a check there has no way to refuse
the message that supplied it. Not by clamping, either — a clamped
value sets up state for a stream the server never described, and does
it silently. Put the predicate and its bounds on the message type in
the protocol crate (`PlaybackStart::playable`, with its `MIN_`/`MAX_`
constants) so the limit is documented with the wire format and shared
by every consumer, the way `limits::rgba_len` is for image geometry.
Count the refusal in the channel's snapshot and fire a `warn_once!`:
refusing a message is dropping something the server sent, so the rule
in "warn_once for protocol gaps" applies.

There is one place the rule does not apply, and it is narrow. The
`STREAM_ACTIVATE_REPORT` window is **clamped to a floor**
(`STREAM_REPORT_MIN_WINDOW_SIZE`) and counted in
`activate_reports_clamped`, not refused. That does not contradict the
rule above, because the value is not a description of anything the
server sent: it configures ryll's own reporting cadence, so raising it
sets up no state for a stream, a buffer or a device the server never
described. **The exception does not extend to any value that sizes,
allocates, or describes anything**: a count, a length, a sample
rate, a geometry, an id or a capacity is refused whatever the neighbouring
code does, and a new value may be clamped only if it tunes how often or
how hard ryll itself acts and nothing else is derived from it. If you
are unsure which side a value falls on, refuse it.

#### Covering a refusal with the property gate

`shakenfist-spice-renderer/src/channels/properties.rs` drives every
channel's `handle_message` with generated `(msg_type, payload)` pairs,
and the integration test `tests/handler_allocation.rs` checks that no
handler allocates more than a bounded multiple of the body it was
given. A new refusal is expected to be covered there, but the gate only
sees **half** of the refusals you can write.

- **A refusal whose breach is observable is caught.** Returning `Err`
  (which ends the channel), exceeding a size, a count, a rate or a
  deadline that a property asserts on: a mutant that removed such a
  bound was killed by the gate with the bound's own unit test
  disabled. To cover a new one, add a test to the section at the end of
  `properties.rs`, name the bound it asserts, build the channel with
  `test_support`'s loopback constructors, and use
  `HEAVY_PROPTEST_CASES` if a case drives a whole sequence of
  messages.
- **A soft refusal is not caught.** A refusal that logs and returns
  `Ok(())` looks exactly like acceptance to the properties, which score
  a handler by whether the call succeeded. The playback `START` refusal
  quoted above is this kind: replacing `PlaybackStart::playable` with
  `true` leaves every property passing, so its own unit test is the only
  thing guarding it. Do not rely on the gate for a soft refusal.

If a refusal is soft, give a property something to assert on. A channel
that counts its refusals, as playback does with `starts_refused`,
exposes a value a property can compare before and after a message, and
that is how such a refusal could be covered. Whichever kind you write,
it still needs its own unit test beside the code.

### Re-emitting guest bytes to a third party

When ryll passes bytes the guest chose on to someone else -- an RDP
client, a browser -- that party's decoder is not ryll's validator. It
runs on a machine that trusts ryll and has never heard of the guest, and
what it does with a malformed packet is its own business, not something
ryll can see or refuse. So a re-emission is gated, before the bytes
leave, on one of two things: ryll's own acceptance of them, or a bound
ryll applies itself.

**Gated on acceptance.** The Opus forward is the worked example. The
playback channel decodes every Opus packet for its own counters whether
or not a sink exists, and hands the packet to the sink only in the arm
where that decode succeeded. A packet ryll cannot decode reaches no RDP
client and no browser, and is counted in `data_packets_decode_failed`,
which therefore means "neither played nor forwarded". Keep the gate at
the one call that forwards, after the work ryll was doing anyway, so it
costs nothing extra. A number that travels with the bytes comes from what
ryll measured, not from what the packet claims: the frame count a sink
receives is the length of the decoded PCM, so no guest-chosen figure
reaches an RDP wave timestamp or an RTP one.

**Gated on a bound.** The clipboard direction toward an RDP client is the
bounded case, for bytes ryll has no validator for. The guest's text is
measured against the same constant the opposite direction uses, after any
conversion that grows it, because the converted size is what reaches the
client. Over the limit it is refused whole with an error response, not
truncated: a short paste a client reports as a complete one is worse than
none. Count the refusal on whichever object makes it, which may not be a
channel. Use one number for what a clipboard carries, so neither direction
can offer what the other could not have carried.

A bound that exists for a different reason is a different constant, even
when the numbers match. The web frontend's `MAX_CURSOR_SIDE` limits how
many bytes a cursor shape can put on a data channel, and the RDP
frontend's `MAX_POINTER_SIDE` is what the RDP pointer format can encode;
they hold the same value and are named differently so that neither a
grep nor a reviewer unifies them and invents a coupling. Presentation
such as a cursor is scaled down to fit; anything that describes or sizes
something is refused, as in "Server-chosen values".

This covers verbatim forwarding and not re-encoding. Both frontends
re-encode video, so what the third party receives is ryll's own output,
produced from pixels ryll decoded; that is deliberately out of scope here.

### Server-supplied text

Text a server chose is passed through
`shakenfist_spice_protocol::text::sanitise_untrusted` before it
reaches a log line, a UI label, or anything else rendered for a human
to read -- a bug report's summary included. A capture that records the
message bytes verbatim is not rendering them and does not sanitise.
It replaces the C0 and C1 controls, `DEL`, the Unicode line and
paragraph separators and the Unicode `Bidi_Control` characters with
`U+FFFD`, which stops a server forging log lines with a newline,
driving a reader's terminal with an escape sequence, or reordering
what a human sees with a bidi override.

Sanitise in the **accessor**, not at the call sites: `NOTIFY` is read
by seven channels, and a rule each of them has to remember is a rule
one of them will not. `Notify::message_text()` is the model — it
sanitises, and the raw bytes stay on the struct for a caller that
wants them verbatim.

The one exception to that is a parsing crate that cannot depend on
`shakenfist-spice-protocol`: `shakenfist-spice-usbredir` has no
dependency on it, so the usbredir hello's version string is sanitised
at its single consumer in the renderer instead. Keep such a consumer
single, and say at it why it is not an accessor; do not add the
dependency or copy the function to make the rule fit.

Sanitising in the accessor cannot reach text a **dependency** logs,
because ryll never holds the string: the crate formats the log line
itself. The embedded WebDAV server is the worked example. It logs the
decoded request path, and the raw URI of a refused method, at `debug`,
and both are chosen by the guest and have passed through nothing of
ryll's. The answer is to control which targets the subscriber admits at
`debug`, since that is the only lever there is. `--verbose` therefore
raises ryll's own targets (the workspace crates) to `debug` and leaves
every other target at `info`. Do not widen it back to a bare `debug`
for convenience, and do not add a dependency's target to the list
without checking what it logs. `RUST_LOG=debug` is the deliberate
escape hatch and is honoured as given: it admits every target at
`debug`, so with it a guest's escape sequences and bidi overrides can
reach the log and the terminal of whoever reads it.

Target admission is a lever over `debug` and nothing above it. A
dependency that logs guest- or server-chosen text at `info`, `warn` or
`error` reaches the default log with no `--verbose` at all, and no
directive ryll writes changes that. Nothing in the tree does today:
hyper compiles its own logging out altogether unless its unstable
`tracing` feature is enabled, which ryll does not do, and the embedded
WebDAV server's lines above `debug` name no request path. That is the
check to re-run when either is bumped -- what a dependency logs
*above* `debug`, not only at it -- because the list of admitted
targets cannot answer it.

### Message framing

Channel read loops keep their received bytes in a `ReceiveBuffer`
(`shakenfist-spice-protocol/src/messages/common.rs`) and take messages
off it with `ReceiveBuffer::take_message`, passing `MAX_MESSAGE_BODY`
(`shakenfist-spice-renderer/src/channels/mod.rs`). Do not
re-implement the header-then-body loop in a channel, or frame from a
plain `Vec<u8>`: the server-declared `message_size` is a `u32`, and
the shared helper is what refuses an oversized body before buffering
it. It also takes each message by advancing an offset, where draining
the front of a `Vec` per message costs quadratic time when one read
delivers thousands of small messages. The cap is the
largest pixmap the display channel will decode plus headroom, so it
never refuses a message the renderer would otherwise accept.

An oversized message is the one malformed message that ends the
channel rather than being warned about and skipped: its body cannot
be skipped without buffering it, so the framing cannot recover.

## Error handling

- **Channel handlers never panic.** All methods return `Result<()>`.
  Propagate errors with `?`.
- **Malformed messages**: `warn_once!()` with a static key and return
  `Ok(())` -- don't crash the channel for one bad message, and don't
  let a server that repeats it grow the log at its message rate.
- **Decompression failures**: return `None` (not `Err`) from the match
  arm so the channel continues processing.
- **Unknown message types**: log via `logging::log_unknown_once()`,
  which hex-dumps the first occurrence, then continue.

### unwrap() policy

Clippy's `unwrap_used` lint is enabled workspace-wide (`Cargo.toml`),
with test code exempted via `allow-unwrap-in-tests` in `clippy.toml`.
In production code:

- **Never `unwrap()` on anything derived from outside the process**
  (network input, config, files). Handle it per the rules above.
- **Provably-infallible cases** use `expect("why this cannot fail")`
  so the invariant is documented and the panic message is
  self-explanatory. Established messages: `"lock poisoned"` for mutex
  guards (escalating a poisoned lock is correct -- don't run on
  possibly-corrupt shared state), `"length checked above"` for
  slice-to-array conversions behind a length guard, and
  `"write to Vec cannot fail"` for `io::Write` into a `Vec`.
  For new length-prefixed writes prefer
  `buf.extend_from_slice(&x.to_le_bytes())`, which is infallible.
- **Guarded `Option` access** uses `if let` / `let-else`, not
  an `is_some()` check followed by `unwrap()`.
- **In tests, plain `unwrap()` is fine** -- a panic is a test failure.

## Events

Channel handlers communicate with the UI via `ChannelEvent` variants
sent through `event_tx`. Add new variants to `channels/mod.rs`. Use
`.await.ok()` when sending events -- dropping an event is preferable
to blocking the channel on a full queue.

## Capture mode (`--capture <DIR>`)

Ryll has an opt-in capture mode activated by `--capture <DIR>`.
When enabled, it writes:

- **Pcap files** (one per channel) with fake TCP/IP headers
  for Wireshark analysis. Decrypted SPICE payloads only
  (post-TLS).
- **MP4 video** of the primary display surface (surface 0),
  with H.264 encoding and variable-rate timestamps matching
  the real session timing. Frames are emitted on MARK
  boundaries, not on every draw_copy.

### Adding capture points

When adding a new channel or modifying message handling:

- Call `capture.packet_sent(channel, &bytes)` in every
  `send()` method.
- Call `capture.packet_received(channel, &bytes)` at the
  top of every message read loop iteration.
- Video frames are captured in `ryll/src/app/events.rs` on
  `DisplayMark` events via `capture.frame(0, pixels, w, h)`.

### Zero overhead when disabled

All capture is gated behind `Option<Arc<CaptureSession>>`.
Check with `if let Some(ref c) = self.capture` before
doing any work. Do not allocate buffers, format strings,
or do I/O when capture is disabled.

### Pcap details

- One pcap per channel: `main.pcap`, `display.pcap`,
  `cursor.pcap`, `inputs.pcap`.
- Fake TCP/IP headers via `etherparse` (client
  `10.0.0.1`, server `10.0.0.2:5900`).
- Unique source port per channel (10001-10004).
- TCP sequence numbers tracked per direction.
- Timestamps relative to session start.

### Video details

- `display.mp4` — H.264 Baseline profile via `openh264`.
- Lazy initialisation: encoder created on first frame
  once surface dimensions are known.
- SPS/PPS extracted from first encoded bitstream by
  scanning for Annex B start codes.
- `force_intra_frame()` before first encode to ensure
  IDR keyframe.
- RGBA → YUV420 via `openh264::formats::RgbaSliceU8`.
- MP4 requires `write_end()` on clean shutdown to write
  the moov atom. A SIGTERM-killed process will produce
  an incomplete file.

### File naming

```
<DIR>/
  main.pcap
  display.pcap
  cursor.pcap
  inputs.pcap
  display.mp4
```

## Testing

- Unit tests go in `#[cfg(test)] mod tests` within the source file.
- Use `make test` (runs in Docker) or `cargo test` locally.
- Test against a real SPICE server with `make test-qemu` for
  integration verification.
- The UEFI latency guest changes screen colour on keystrokes, making
  it useful for visual confirmation of display rendering.
