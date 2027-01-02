# Architecture

This document is the map of ryll: what the crates are, how they fit
together, and where the concurrency boundaries lie. Subsystem detail lives
in `docs/`, indexed below.

## Where the detail lives

| Topic | Document |
|-------|----------|
| Channel model, handshake, image encodings, display capabilities, scancodes | [`docs/spice-protocol.md`](docs/spice-protocol.md) |
| Surface compositing, window sizing, multi-monitor, audio playback, notifications | [`docs/rendering-pipeline.md`](docs/rendering-pipeline.md) |
| USB redirection, WebDAV folder sharing, paste-as-keystrokes | [`docs/device-redirection.md`](docs/device-redirection.md) |
| Traffic capture, statistics, ring buffer, snapshots, bug reports | [`docs/diagnostics.md`](docs/diagnostics.md) |
| Reconnection and graceful shutdown | [`docs/session-lifecycle.md`](docs/session-lifecycle.md) |
| Encoder, WebRTC bridge, `--web` relays and lifecycle | [`docs/web-mode-internals.md`](docs/web-mode-internals.md) |
| Running `--web` as an operator | [`docs/web-frontend.md`](docs/web-frontend.md) |
| Running `--rdp` as an operator: builds, clients, security modes, service mode | [`docs/rdp-frontend.md`](docs/rdp-frontend.md) |
| How `--rdp` works inside: the IronRDP servers, takeover, the display and input handlers, the reconnect supervisor | [`docs/rdp-mode-internals.md`](docs/rdp-mode-internals.md) |
| CLI options, `.vv` format, environment variables | [`docs/configuration.md`](docs/configuration.md) |
| Building, testing, the local QEMU test server | [`docs/development.md`](docs/development.md) |
| Feature parity across the four modes | [`docs/multi-mode-parity.md`](docs/multi-mode-parity.md) |

## Repository layout

The repository is a Cargo workspace with **7 crates**:

| Crate | Role |
|-------|------|
| `ryll` | The binary: egui GUI, headless runner, `--web` and `--rdp` runners, CLI, Ctrl+C, trait impls for host-side concerns (capture, notifications, clipboard, USB devices, WebDAV server) |
| `shakenfist-spice-protocol` | Protocol constants, message framing, link handshake and auth for both the client and server/proxy roles, HTTP CONNECT tunnelling through a proxy such as Proxmox VE's spiceproxy (`proxy`), the `BoundedReader` for panic-free parsing of untrusted input, warn-once gap registry. Fuzz targets for the internet-facing parsers live in `shakenfist-spice-protocol/fuzz/` (a detached workspace, run under nightly `cargo fuzz`) |
| `shakenfist-spice-compression` | GLZ/LZ/LZ4 + QUIC decompression, LZ4 and JPEG image encoders and the H.264 video encoder for the server role (the non-default `encode` feature, which the renderer enables for its encoder pipeline), shared (byte-bounded) GLZ dictionary (cross-channel), per-platform JPEG decoder selector (ImageIO / WIC / VA-API / libjpeg-turbo / pure-Rust fallback), MJPEG video decoder trait and the H.264 stream decoder (the default-on `h264-decode` feature) |
| `shakenfist-spice-usbredir` | usbredir wire-format parser and message types |
| `shakenfist-spice-renderer` | SPICE substrate shared by all frontends: channels, display surface, encoder pipeline, session orchestrator, trait surface for host-side concerns |
| `shakenfist-spice-webrtc` | WebRTC bridge: wraps an `Arc<dyn PeerConnection>` with a video track, audio track, and control datachannel; consumes `EncodedFrame`s from the renderer's encoder |
| `shakenfist-spice-rdp` | RDP frontend library behind `ryll --rdp`: IronRDP servers, display, input, clipboard and audio handlers, cursor relay, TLS and NLA. Depends on the renderer, not on the `ryll` binary; reached only through the binary's default-off `rdp` feature |

When invoking cargo from the workspace root, use `-p ryll` to
target the ryll package (e.g. `cargo build -p ryll`,
`cargo deb --no-build -p ryll`) or `--workspace` to act on
every member (e.g. `cargo test --workspace`).

## Overview

Ryll is a SPICE (Simple Protocol for Independent Computing Environments) client
implemented in Rust. It connects to SPICE servers (typically QEMU virtual machines)
and displays their framebuffer, while sending keyboard and mouse input.

Ryll is designed as a **multi-modal SPICE client**: the
SPICE protocol stack, channel handlers, decompression, audio
pipeline, and display surface compositing are all frontend-
agnostic, and each delivery mode is a thin layer over that
shared core. The supported modes are:

| Mode | Frontend | Primary use |
|------|----------|-------------|
| GUI | egui / eframe desktop window | Interactive day-to-day VDI access from the operator's own machine |
| Headless | none (stdout + metrics) | Automated testing, CI, cadence latency probing, scripted USB / WebDAV scenarios |
| Web | Browser via WebRTC | Interactive VDI access from any browser on the LAN |
| RDP | Stock RDP client (tested with FreeRDP) | Reaching a desktop from a machine with an RDP client and no SPICE client; a reachability fallback, not a better path. Needs a build with the `rdp` feature |

All four modes are built from this tree; release builds leave `--rdp`
out, so it needs a build with the `rdp` feature. A feature is not
considered complete when it works in only one mode: every feature
should be reachable from every mode that can physically support it,
and intrinsic mode-specific features (egui-only UI panels,
browser-only clipboard APIs) should be documented as such so the
parity gaps are visible. The current gap list is in
`docs/multi-mode-parity.md`.

```mermaid
flowchart TB
    subgraph ryll["ryll"]
        main["Main channel"]
        display["Display channel"]
        cursor["Cursor channel"]
        inputs["Inputs channel"]
        client["SpiceClient<br/>(TLS / TCP)"]
        main --> client
        display --> client
        cursor --> client
        inputs --> client
    end
    client --> server["SPICE server<br/>(QEMU)"]
```

## Crate boundaries

The SPICE substrate (channel handlers, display surface, encoder,
session orchestrator) lives in `shakenfist-spice-renderer`, which is
intentionally **egui-free**: no `eframe` or `egui` types appear in its
source. That is what lets the GUI, headless, `--web` and `--rdp` modes
share the substrate without each frontend dragging in the others'
dependencies.

`shakenfist-spice-webrtc` is separate again, because the webrtc-rs
dependency tree (DTLS, SRTP, ICE, SCTP, STUN) is heavy and not every
consumer of the substrate needs it.

`shakenfist-spice-rdp` is separate for the same reason: IronRDP
brings `sspi` and `picky` for CredSSP, a large dependency tree that
GUI, headless and `--web` builds do not need. The binary reaches it
only through the default-off `rdp` feature, which release builds
leave out. The crate holds all the IronRDP-facing code, so IronRDP's
release-to-release API churn stays in one place, and it does not
depend on the `ryll` binary, so a gateway could serve RDP from SPICE
sessions without it. See
[`docs/rdp-mode-internals.md`](docs/rdp-mode-internals.md).

The crates are workspace members rather than separate repositories,
so a type change and every call site it touches land in one commit
against one `Cargo.lock`. See
[Key design decisions](docs/design-decisions.md) for why, and
[Releasing](docs/releasing.md) for how they are published anyway.

The four image codecs share `shakenfist-spice-compression` rather
than taking a crate each, because GLZ, LZ and LZ4 all return
`DecompressedImage`: splitting them would push it into a fifth
types crate, duplicate it, or hoist it into the protocol crate. The
struct is GLZ's output shape, carrying its dictionary metadata, not
a contract every codec meets -- `quic_decode` and the JPEG decoders
return their pixels instead, and the crate's own documentation says
why that difference is permanent.
Per-algorithm dependency differences are features instead -- `glz`
is what pulls in tokio, for the cross-channel wait on the shared GLZ
dictionary -- so a consumer that does not need an algorithm does not
pay for *that algorithm's* dependencies. `lru` is the only
unconditional dependency; every other one is named by the features
whose modules use it, including the per-platform JPEG-decoder
backends (`objc2-*` on macOS and `windows` on Windows, with `jpeg`;
`libloading` on Linux, with `mozjpeg`, which the VA-API backend is
gated on), which the decoder selector then probes for at run time. The crate has since grown JPEG and H.264
decoders and the encoders a SPICE server needs, behind their own
features.

### Communication upward: ChannelEvent

Channel handlers communicate state changes upstream via the
`ChannelEvent` enum (variants for surface lifecycle, image
arrivals, latency samples, notifications, etc.). Producers send
on `mpsc::Sender<ChannelEvent>`; the frontend (GUI event loop or
headless runner) drains the receiver and reacts.

### Trait surface for host-side concerns

Some channel concerns are long-lived sinks that need to be
injected at construction time rather than emitted as events:

| Trait | Defined in | Implemented in `ryll/src/` | Purpose |
|-------|-----------|---------------------------|---------|
| `TrafficSink` | `shakenfist-spice-renderer` | `traffic::TrafficBuffers` | Per-channel raw-byte ring buffer for bug-report traffic capture and the live traffic viewer |
| `CaptureSink` | `shakenfist-spice-renderer` | `capture::CaptureSession` | pcap + MP4 frame recording; also has a no-op stub when the `capture` feature is disabled |
| `NotificationSink` | `shakenfist-spice-renderer` | `notifications::NotificationStoreSink` | Pushes `NotificationEntry` values into the in-app notification store |
| `ClipboardBackend` | `shakenfist-spice-renderer` | `clipboard_arboard`; the renderer's own `MemoryClipboard` for headless and web mode's control socket | Host clipboard read/write via `arboard`, or an in-memory clipboard the control socket's `clipboard_*` verbs drive |
| `UsbDeviceBackend` | `shakenfist-spice-renderer` | usbredir channel constructor; `RealDevice` / `VirtualMsc` concrete types live in the renderer's `usb/` directory | USB host-side device attachment |
| `WebdavBackend` | `shakenfist-spice-renderer` | webdav channel constructor; `MuxDemuxer` + `WebdavServer` live in the renderer's `webdav/` directory | WebDAV directory share lifecycle |
| `PlaybackSink` | `shakenfist-spice-renderer` | `web::audio::WebPlaybackSink` | Receives the playback channel's audio instead of a local device: stream start/stop with format, raw Opus packets (for WebRTC passthrough) and decoded PCM |

**When to use `ChannelEvent` vs a trait**: prefer a
`ChannelEvent` variant when the concern is event-shaped
(a one-shot notification, a surface lifecycle signal, a latency
sample). Prefer a trait when the concern is a long-lived sink
that the channel writes to continuously (traffic recording,
capture frames). This distinction keeps the event channel
lightweight and the trait surface minimal.

`LogConfig` is passed by value into channel constructors to
carry protocol-logging gates (primarily the verbose flag) without
the channels reaching back into global settings state.

## Code organisation

```
ryll/src/
├── main.rs              # CLI entry, mode selection, Ctrl+C handler
├── app/                 # egui GUI application
│   ├── agent_state.rs   #   AgentState, guest-agent notices and paste hints
│   ├── bug_report.rs    #   Bug-report generation and the pending-report
│   │                    #   state, disconnect snapshots, bug dialog
│   ├── connection.rs    #   Reconnect and session respawn, auto-snapshot
│   │                    #   thread lifecycle, critical-disconnect handling
│   ├── events.rs        #   process_events: ChannelEvent dispatch and
│   │                    #   the per-event handlers
│   ├── mod.rs           #   RyllApp struct and fields, construction,
│   │                    #   eframe::App impl: logic and the ui call
│   │                    #   sequence
│   ├── notification_snapshots.rs
│   │                    #   NotificationSnapshotStore
│   ├── reconnect.rs     #   ReconnectState, modal variants
│   ├── resize.rs        #   Auto-fit and outgoing-resize decisions,
│   │                    #   the viewport fit and the resize senders
│   ├── screenshots.rs   #   Screenshot dialog and per-surface PNG saving
│   ├── session_init.rs  #   SessionInitialized classification, respawn limit
│   ├── stats.rs         #   Statistics, bandwidth/latency trackers
│   ├── trigger_snapshot.rs
│   │                    #   TriggerSnapshot, window screenshot, region
│   │                    #   select for bug reports
│   ├── ui/              #   Draw code: the panels, windows and overlays
│   │   ├── cursor.rs    #     Cursor texture, the overlay, and hiding
│   │   │                #     the host cursor over the surface
│   │   ├── dialogs.rs   #     Bug report, paste error, protocol gaps
│   │   │                #     and reconnect windows
│   │   ├── keys.rs      #     Keyboard focus gate, hotkeys, input
│   │   │                #     handling, held-key release
│   │   ├── mod.rs       #     Declares the draw modules
│   │   ├── notifications_panel.rs
│   │   │                #     Notifications side panel
│   │   ├── region_select.rs
│   │   │                #     Region-select overlay for bug reports
│   │   ├── stats_bar.rs #     Status bar: metrics, volume, the
│   │   │                #     streaming, agent and bell indicators,
│   │   │                #     the sparkline and the panel menu
│   │   ├── surface.rs   #     Central panel: the remote surface, its
│   │   │                #     error banner, pointer and wheel handling
│   │   ├── traffic_panel.rs
│   │   │                #     Traffic viewer side panel; owns the panel's state
│   │   ├── usb_panel.rs #     USB redirection side panel; owns the panel's state
│   │   └── webdav_panel.rs
│   │                    #     WebDAV sharing side panel; owns the panel's state
│   └── ui_state.rs      #   UiStateTracker: which panels and dialogs are
│                        #   open, for bug reports
├── auto_snapshot.rs     # --auto-snapshot-interval background task,
│                        #   rolling auto-snapshots/ directory + cap
├── bugreport/           # Bug-report assembly and ZIP export
│   ├── mod.rs           #   BugReport itself, timestamp / PNG / size
│   │                    #   helpers shared by the rest
│   ├── assemble.rs      #   new + assemble: gathers snapshots,
│   │                    #   screenshots and the pcap into a BugReport
│   ├── disconnect.rs    #   DisconnectCause and per-channel diagnostics
│   ├── metadata.rs      #   BugReportType, ReportMetadata, trigger times
│   ├── pedantic.rs      #   The --pedantic gap observer and its cap
│   └── zip.rs           #   write_zip / write_pedantic / write_disconnect
│                        #   / write_notification and the entry writer
├── capture.rs           # Pcap + MP4 capture (CaptureSession,
│                        #   implements CaptureSink)
├── clipboard_arboard.rs # Host clipboard (implements ClipboardBackend)
├── config.rs            # CLI args, .vv parsing
├── display_gui.rs       # TextureCache: egui TextureHandles
│                        #   keyed by surface
├── input_egui.rs        # egui::Key → LogicalKey adapter
├── notifications.rs     # NotificationStore + NotificationStoreSink
├── rdp.rs               # --rdp mode (the `rdp` feature): run_rdp() entry,
│                        #   SPICE reconnect supervisor, input relay
├── reconnect_policy.rs  # SPICE retry rules (backoff, ticket, flap); no GUI dep
├── settings.rs          # is_verbose() gate
├── snapshot/            # Bug-report state snapshots
│   ├── mod.rs           #   AppSnapshot, SurfaceInfo, UI state
│   └── keyboard.rs      #   KeyboardSnapshot and the GUI key log
├── streaming_state.rs   # Derived state for the streaming status-bar
│                        #   indicator and the flap heuristic
├── testsupport.rs       # #[cfg(test)] fixtures shared by the unit tests:
│                        #   TestSources, temp dirs, zip-entry helpers
├── traffic/             # Per-channel traffic ring buffers
│   ├── mod.rs           #   TrafficBuffers, implements TrafficSink
│   ├── budget.rs        #   Sizing traffic.pcap for a GitHub attachment
│   └── ring.rs          #   TrafficRingBuffer and its entries
└── web/                 # --web mode
    ├── mod.rs           # run_web() entry, EncoderInfra stop helper
    ├── server.rs        # WebState, axum router, TLS config, bind/serve
    ├── signalling.rs    # POST /offer handler, per-viewer encoder +
    │                    #   bridge lifecycle
    ├── assets.rs        # Embedded browser shell, {{TOKEN}} substitution
    ├── audio.rs         # WebPlaybackSink (implements PlaybackSink)
    ├── control.rs       # Server → browser control messages, the
    │                    #   outbound queue the relays feed, and the
    │                    #   writer task that drains it onto the bridge
    ├── cursor.rs        # Cursor relay → control datachannel
    ├── notifications.rs # Renderer → notification store relay
    ├── scancode_parity.rs # The browser's scancode table, checked against
    │                    #   the renderer's
    ├── inputs.rs        # Input relay ← control datachannel, plus the
    │                    #   mouse-mode tracker that chooses between
    │                    #   absolute and relative pointer messages
    └── lifecycle.rs     # run_bridge_reaper: waits on the dead
                         #   signal or a bridge replacement, reaps
                         #   bridge + encoder once the bridge it
                         #   holds is confirmed dead

shakenfist-spice-renderer/src/
├── channels/            # Per-channel handlers
│   ├── main_channel.rs  # Session negotiation, ping/pong
│   ├── agent_queue.rs   # Outgoing guest-agent data, released one
│   │                    #   AGENT_DATA chunk per server token
│   ├── properties.rs    # Generated-input properties over every
│   │                    #   channel's message dispatch
│   ├── watchdog.rs      # K1 hang watchdog
│   ├── test_support.rs  # Shared scaffolding for channel-handler tests
│   ├── volume.rs        # Volume state shared with audio playback
│   ├── display.rs       # Display channel: state, run loop and message
│   │                    #   dispatch, stream messages included
│   ├── display/         # display.rs's child modules
│   │   ├── draw_ops.rs  #   Draw opcode handlers
│   │   ├── draw_decode.rs
│   │   │                #   Draw message parsing and classification
│   │   ├── images.rs    #   Source image decode and emit
│   │   ├── streams.rs   #   Per-stream state and stream retirement
│   │   ├── stream_report.rs
│   │   │                #   STREAM_REPORT timing and sending
│   │   ├── send.rs      #   Link-up messages, ACKs, raw send
│   │   ├── telemetry.rs #   Decode history, DisplaySnapshot
│   │   └── tests/       #   The channel's tests, one file per subject
│   ├── jpeg_alpha.rs    # JPEG_ALPHA images: a JPEG and its alpha
│   ├── stream_compose.rs # A decoded video-stream frame cropped,
│   │                    #   flipped, scaled and clipped into what
│   │                    #   may be painted on its surface
│   ├── cursor.rs        # Cursor tracking
│   ├── inputs.rs        # Keyboard/mouse, paste-as-keystrokes,
│   │                    #   LogicalKey enum, scancode tables
│   ├── playback.rs      # Audio (PCM/Opus → rtrb → cpal, or a PlaybackSink)
│   ├── usbredir.rs      # USB redirection (SpiceVMC)
│   └── webdav.rs        # WebDAV sharing (SpiceVMC)
├── control/             # Control socket for headless and web (see
│   │                    #   docs/control-socket-protocol.md)
│   ├── mod.rs           # Re-exports: Server, StatusProvider
│   ├── protocol.rs      # Request/Response/Event wire types
│   └── server.rs        # Server::bind, Server::run: accept, dispatch
├── display/
│   ├── surface.rs       # DisplaySurface pixel buffer + draw-op API
│   ├── clip.rs          # A draw's clip reduced to the part of its
│   │                    #   destination it leaves
│   └── damage.rs        # DamageRegion: rectangles written since a
│                        #   consumer last took them
├── encoder/
│   ├── mod.rs           # Re-exports
│   ├── frame_source.rs  # FrameSource trait, FrameRef, SyntheticFrameSource
│   ├── h264.rs          # H264Encoder (RGBA adapter over the compression
│   │                    #   crate's encoder)
│   ├── types.rs         # EncodedFrame and the other types shared by the
│   │                    #   encoder task and its consumers
│   └── task.rs          # EncoderTask, EncoderControl
├── lock_keys.rs         # The client keyboard's lock state, as the inputs
│                        #   channel reports it
├── surface_mirror.rs    # SurfaceMirror: egui-free surface state for --web
├── playback_sink.rs     # PlaybackSink trait, PlaybackOutput (local
│                        #   device or sink), PlaybackFormat
├── event_bus.rs         # EventBus: ChannelEvent broadcast plus the task
│                        #   that keeps a SurfaceMirror current
├── pointer.rs           # PointerTranslator: pointer positions to
│                        #   InputEvents for the negotiated mouse mode
├── usb/                 # USB device backends (RealDevice, VirtualMsc)
├── webdav/              # WebDAV mux + embedded server
├── session.rs           # run_connection, run_headless orchestrators
├── session_state.rs     # SessionState: watch channels for mouse mode and
│                        #   agent state, shared by every frontend
├── capture_sink.rs      # CaptureSink trait
├── clipboard.rs         # ClipboardBackend trait; MemoryClipboard, the
│                        #   in-memory backend headless and web mode
│                        #   give a control socket's session
├── device_config.rs     # Virtual-disk / shared-directory config shapes
│                        #   passed to the usbredir and webdav channels
├── digest.rs            # Visual-digest QR poller (digest-decode feature)
├── image_cache.rs       # BoundedImageCache: byte-bounded LRU
├── metrics.rs           # Process/thread CPU, memory and uptime sampling
│                        #   for bug reports
├── mm_clock.rs          # Shared monotonic SPICE mm_time clock
├── notification.rs      # NotificationEntry, NotificationSource
├── notification_sink.rs # NotificationSink trait
├── opcode_counters.rs   # OpcodeCounters: the bounded per-opcode
│                        #   recv/send counters every channel publishes
│                        #   into its snapshot
├── traffic.rs           # TrafficSink trait
├── log_config.rs        # LogConfig value type
├── snapshots.rs         # Channel-state snapshot types
└── byte_counter.rs      # ByteCounter

shakenfist-spice-webrtc/src/
├── bridge.rs            # WebrtcBridge, WebrtcBridgeConfig, BridgeEvents
│                        #   + BridgeHandler (the 0.20
│                        #   PeerConnectionEventHandler impl);
│                        #   wait_for_dead() — resolves when the peer
│                        #   goes away; a local close() usually does
│                        #   not raise it — and dead_signal()
├── bitrate.rs           # The TWCC congestion loop: a GCC estimate
│                        #   offered to the encoder as a bitrate
│                        #   ceiling (EncoderControl::SetTargetBitrate)
├── bind_addrs.rs        # UdpBindPolicy: which addresses and port to
│                        #   bind for PeerConnectionBuilder
│                        #   ::with_udp_addrs. Default is every
│                        #   non-loopback host address, ephemeral
│                        #   port; --web-media-addr / --web-media-port
│                        #   narrow it
├── gathering.rs         # GATHER_TIMEOUT, GatheringTimeout: how long
│                        #   to wait for ICE candidates, and the typed
│                        #   error when that wait runs out
├── offer.rs             # validate_offer_sdp: the part of accepting
│                        #   an offer that needs only the text, so a
│                        #   caller can refuse an unusable one before
│                        #   retiring the viewer it already has
├── rtcp.rs              # A viewer's PLI/FIR routed to the encoder as
│                        #   a keyframe request, at most one per 500 ms
├── sticky.rs            # StickySignal (Notify + sticky AtomicBool)
└── test_client.rs       # TestPeer client-side PC for tests
                         #   (`test-support` feature)
```

## Concurrency model

Ryll uses **tokio async tasks** for concurrency, with **mpsc channels** for
communication between tasks.

### Tasks

| Task | Responsibility |
|------|----------------|
| Main channel | Session negotiation, ping/pong, channel discovery |
| Display channel | Receive images, decompress, queue for rendering |
| Cursor channel | Track cursor position and visibility |
| Inputs channel | Send keyboard/mouse events to server |
| Usbredir channel | USB redirection via SpiceVMC data transport |
| Playback channel | Decode audio, push samples to ring buffer |
| Audio thread | Consume ring buffer, resample, write to cpal device |
| UI thread | egui rendering, input capture (GUI mode only) |
| Repaint bridge | Wait on `Arc<Notify>`; call `egui::Context::request_repaint()` when channel handlers signal a state change. GUI mode only. |

### Channel communication

```mermaid
flowchart TB
    ui["UI thread<br/>(egui)"]
    erx["event_rx<br/>(receive events)"]
    itx["input_tx<br/>(send input)"]
    chans["Display / Main channels"]
    inputs["Inputs channel"]

    chans -- event_tx --> erx
    erx --> ui
    ui --> itx
    itx -- input_rx --> inputs
```

- **event_tx/event_rx**: Channel handlers send events (images, cursor pos, stats)
  to the UI thread through an `EventSink`, which owns both the bounded
  `mpsc` sender and a shared `Arc<tokio::sync::Notify>` and signals the
  latter as part of `emit()`. A small bridge task forwards that signal to
  `egui::Context::request_repaint()`. The two used to be sibling fields
  paired by hand at every send site, so an event that forgot the wake-up
  left the UI stale with nothing to diagnose; binding them into one type
  makes forgetting impossible rather than merely discouraged. The main
  channel's sink additionally carries `MAIN_EVENT_SEND_TIMEOUT`, so a
  wedged consumer warns (and counts the drop) instead of hanging the read
  loop. Because that sink abandons events, and the web/headless broadcast bus
  lags, state does not travel on it: mouse mode and agent state are published
  on `tokio::sync::watch` channels in `SessionState`, which hold only the
  latest value and cannot be dropped. The session-end event is sent with
  `emit_terminal`, which never drops.
  This lets egui sleep when nothing is happening rather than polling
  at 60 Hz; idle CPU drops by an order of magnitude on systems without
  GPU acceleration. A 1 Hz `request_repaint_after` fallback covers
  time-based UI elements (sparkline ticks, status-message expiry).
- **input_tx/input_rx**: UI thread sends input events (keys, mouse) to the
  inputs channel handler. The channel is bounded (256 slots). The consumer
  coalesces consecutive MouseMove events into a single position update (or
  accumulates MouseMotion deltas) to prevent the channel from filling
  during network stalls, which would cause the producer's `try_send` to
  silently drop critical button events. Mouse events are dispatched based
  on the server's current mouse mode (SERVER → relative MOUSE_MOTION,
  CLIENT → absolute MOUSE_POSITION). See "Mouse-Mode Negotiation" in
  `docs/spice-protocol.md` for the full negotiation flow including the
  post-reboot recovery path.

### TCP keepalive

All channel sockets enable TCP keepalive to match spice-gtk: 30 s idle
before the first probe, then 3 probes at 15 s intervals (75 s total to
detect a dead peer).  This prevents NAT/firewall idle timeouts from
silently breaking channel connections, which is especially important for
secondary channels that can be idle for extended periods (the SPICE
server only pings them every 300 s).
