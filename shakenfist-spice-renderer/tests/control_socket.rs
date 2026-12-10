//! Integration tests for the control-socket server (v1 protocol).
//!
//! The control-socket server is Unix-only (tokio::net::UnixListener
//! has no Windows equivalent in the same shape).  Gate the whole
//! test file so `cargo test` succeeds on Windows.
//!
//! Tests exercise every v1 verb and event through the public API
//! of the `control` module.  No real SPICE session is spawned; instead,
//! `Server::run` is driven directly with in-process test doubles:
//!
//! - A `MockStatusProvider` that returns a configurable `StatusResult`.
//! - A `tokio::sync::broadcast::Sender<ChannelEvent>` that tests push
//!   synthetic events onto directly.
//! - A `tokio::sync::watch::Sender<bool>` standing in for the session's
//!   published vdagent state.
//! - A `tokio::sync::mpsc` whose receiver the test inspects to verify
//!   that `send_key` and `paste` produce the expected `InputEvent`s.
//! - A `SurfaceMirror` pre-populated via the `with_test_surface` helper
//!   in `surface_mirror.rs`.
//! - A `MemoryClipboard` that tests write as the guest would, through
//!   `ClipboardBackend::set_text`, and read back as the main channel
//!   would.
//! - A resize `mpsc` whose receiver the test inspects to verify what
//!   `resize` queued for the main channel.
//! - A `DisplaySnapshot` and a `PlaybackSnapshot` that tests fill as the
//!   display and playback channels would publish them, for `stats`.
//!
//! Each test binds the server to a temporary Unix-socket path (via
//! `tempfile::TempDir`), connects a client, drives one or more request/
//! response cycles, and asserts wire-level invariants.
//!
//! ## Why direct `Server::run` instead of full headless?
//!
//! The control surface is the unit under test.  A full `run_headless`
//! call would bring the entire SPICE session stack (TLS, protocol
//! parsing, channel tasks) with it — unnecessary weight for protocol
//! tests and hard to drive in a repeatable way.  The broadcast sender,
//! input mpsc, and surface mirror are all lightweight to construct in-
//! process, so the isolation is clean.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, watch};
use tokio_util::sync::CancellationToken;

use shakenfist_spice_renderer::channels::{ChannelEvent, InputEvent, PasteFailureKind};
use shakenfist_spice_renderer::control::protocol::{RequestId, StatusResult, SurfaceInfo};
use shakenfist_spice_renderer::control::server::{Server, SessionHandles, StatusProvider};
use shakenfist_spice_renderer::make_scancode;
use shakenfist_spice_renderer::snapshots::{PlaybackCodec, PlaybackSessionInfo, PlaybackSnapshot};
use shakenfist_spice_renderer::surface_mirror::SurfaceMirror;
use shakenfist_spice_renderer::SessionStatus;
use shakenfist_spice_renderer::{
    ClipboardBackend, DisplaySize, DisplaySnapshot, MemoryClipboard, StreamSnapshot,
};

// ── Mock status provider ──────────────────────────────────────────

/// Configurable status snapshot for tests.  The `StatusResult` is
/// supplied at construction time; `snapshot()` clones and returns it.
struct MockStatusProvider {
    result: std::sync::Mutex<StatusResult>,
}

impl MockStatusProvider {
    fn new(result: StatusResult) -> Arc<Self> {
        Arc::new(Self {
            result: std::sync::Mutex::new(result),
        })
    }

    fn set(&self, result: StatusResult) {
        if let Ok(mut r) = self.result.lock() {
            *r = result;
        }
    }
}

impl StatusProvider for MockStatusProvider {
    fn snapshot(&self) -> StatusResult {
        self.result
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| StatusResult {
                spice_connected: false,
                agent_connected: false,
                surfaces: vec![],
            })
    }
}

// ── Test inputs ───────────────────────────────────────────────────

/// Handles returned to a test from `spawn_server`.
struct ServerHandle {
    /// Fires this to tell the server to stop accepting connections.
    shutdown: CancellationToken,
    /// JoinHandle for the server task.
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl ServerHandle {
    /// Stop the server and await the task.
    async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }
}

/// Channels that give the test control over the server's I/O sides.
struct TestInputs {
    /// Push synthetic `ChannelEvent`s here to exercise the event
    /// translator / subscription machinery.
    pub event_tx: broadcast::Sender<ChannelEvent>,
    /// Publish vdagent state here, as the main channel does through
    /// `SessionState`, to exercise the `agent_connected` event.
    pub agent_connected_tx: watch::Sender<bool>,
    /// Read `InputEvent`s emitted by `send_key` / `paste` verbs here.
    pub input_rx: mpsc::Receiver<InputEvent>,
    /// The surface mirror the server reads for `screenshot` verbs.
    /// Held here so it is not dropped while the server is running.
    #[allow(dead_code)]
    pub mirror: Arc<tokio::sync::Mutex<SurfaceMirror>>,
    /// A ref to the status provider so tests can mutate it mid-run.
    pub status: Arc<MockStatusProvider>,
    /// The clipboard the `clipboard_*` verbs act on. Tests write guest
    /// copies through `ClipboardBackend::set_text`, as the main channel
    /// does, and read what the main channel's poll would see.
    pub clipboard: Arc<MemoryClipboard>,
    /// Read the sizes the `resize` verb queues for the main channel.
    pub resize_rx: mpsc::Receiver<DisplaySize>,
    /// The display channel's counters `stats` reads. Tests write it as
    /// the display channel publishes it.
    pub display_snapshot: Arc<std::sync::Mutex<DisplaySnapshot>>,
    /// The playback channel's counters `stats` reads. Tests write it as
    /// the playback channel publishes it.
    pub playback_snapshot: Arc<std::sync::Mutex<PlaybackSnapshot>>,
}

// ── Helpers ───────────────────────────────────────────────────────

/// Bind the server to a fresh temp-dir socket and spawn it as a
/// background task.  Returns the socket path, a `ServerHandle` for
/// stopping the server, and `TestInputs` for driving it.
async fn spawn_server(
    status: Arc<MockStatusProvider>,
    mirror: Arc<tokio::sync::Mutex<SurfaceMirror>>,
) -> (PathBuf, ServerHandle, TestInputs) {
    spawn_server_with_line_limit(status, mirror, None).await
}

/// As [`spawn_server`], for a session that was started without
/// `--enable-paste-as-keystrokes`.
async fn spawn_server_without_paste(
    status: Arc<MockStatusProvider>,
    mirror: Arc<tokio::sync::Mutex<SurfaceMirror>>,
) -> (PathBuf, ServerHandle, TestInputs) {
    spawn_server_inner(status, mirror, None, false).await
}

/// As [`spawn_server`], with the request-line limit lowered to
/// `max_request_line` when given.
async fn spawn_server_with_line_limit(
    status: Arc<MockStatusProvider>,
    mirror: Arc<tokio::sync::Mutex<SurfaceMirror>>,
    max_request_line: Option<usize>,
) -> (PathBuf, ServerHandle, TestInputs) {
    spawn_server_inner(status, mirror, max_request_line, true).await
}

/// As [`spawn_server`], but behind any `StatusProvider` -- so a test
/// can use the production [`SessionStatus`] rather than the mock.
async fn spawn_server_with_provider(
    status: Arc<dyn StatusProvider>,
    mirror: Arc<tokio::sync::Mutex<SurfaceMirror>>,
) -> (PathBuf, ServerHandle) {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket_path = dir.path().join("control.sock");
    std::mem::forget(dir);

    let (event_tx, _) = broadcast::channel::<ChannelEvent>(1024);
    let (_agent_connected_tx, agent_connected_rx) = watch::channel(false);
    let (input_tx, _input_rx) = mpsc::channel::<InputEvent>(256);
    let (resize_tx, _resize_rx) = mpsc::channel::<DisplaySize>(32);
    let shutdown = CancellationToken::new();

    let server = Server::bind(socket_path.clone()).expect("bind control socket");
    let task = tokio::spawn(server.run(
        status,
        event_tx,
        agent_connected_rx,
        SessionHandles {
            input_tx,
            paste_enabled: true,
            surface_mirror: mirror,
            clipboard: Arc::new(MemoryClipboard::new()),
            resize_tx,
            display_snapshot: Arc::new(std::sync::Mutex::new(DisplaySnapshot::default())),
            playback_snapshot: Arc::new(std::sync::Mutex::new(PlaybackSnapshot::default())),
        },
        shutdown.clone(),
    ));
    // The receivers above are dropped on purpose: these tests only
    // read surfaces, and a dropped input receiver is what `send_key`
    // would meet in a session with no inputs channel -- which no test
    // here exercises.
    (socket_path, ServerHandle { shutdown, task })
}

async fn spawn_server_inner(
    status: Arc<MockStatusProvider>,
    mirror: Arc<tokio::sync::Mutex<SurfaceMirror>>,
    max_request_line: Option<usize>,
    paste_enabled: bool,
) -> (PathBuf, ServerHandle, TestInputs) {
    // Pick a unique socket path inside a temp dir.
    let dir = tempfile::tempdir().expect("tempdir");
    let socket_path = dir.path().join("control.sock");
    // Keep `dir` alive by leaking it — the OS will clean up the temp
    // dir when the process exits, which is fine for short-lived tests.
    std::mem::forget(dir);

    let (event_tx, _) = broadcast::channel::<ChannelEvent>(1024);
    let (agent_connected_tx, agent_connected_rx) = watch::channel(false);
    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);
    let (resize_tx, resize_rx) = mpsc::channel::<DisplaySize>(32);
    let clipboard = Arc::new(MemoryClipboard::new());
    let display_snapshot = Arc::new(std::sync::Mutex::new(DisplaySnapshot::default()));
    let playback_snapshot = Arc::new(std::sync::Mutex::new(PlaybackSnapshot::default()));

    let shutdown = CancellationToken::new();
    // Bound before the task is spawned, so the caller can connect at
    // once.
    let mut server = Server::bind(socket_path.clone()).expect("bind control socket");
    if let Some(limit) = max_request_line {
        server = server.with_max_request_line(limit);
    }
    let task = tokio::spawn(server.run(
        status.clone(),
        event_tx.clone(),
        agent_connected_rx,
        SessionHandles {
            input_tx,
            paste_enabled,
            surface_mirror: mirror.clone(),
            clipboard: clipboard.clone(),
            resize_tx,
            display_snapshot: display_snapshot.clone(),
            playback_snapshot: playback_snapshot.clone(),
        },
        shutdown.clone(),
    ));

    (
        socket_path,
        ServerHandle { shutdown, task },
        TestInputs {
            event_tx,
            agent_connected_tx,
            input_rx,
            mirror,
            status,
            clipboard,
            resize_rx,
            display_snapshot,
            playback_snapshot,
        },
    )
}

/// Open a client connection and split it into a buffered reader and
/// a write half.
async fn connect_client(path: &Path) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
    let stream = UnixStream::connect(path).await.expect("connect to server");
    let (r, w) = stream.into_split();
    (BufReader::new(r), w)
}

/// Serialise one NDJSON request and write it to the socket.
async fn send_request(
    write: &mut OwnedWriteHalf,
    id: i64,
    method: &str,
    params: serde_json::Value,
) {
    let mut line = serde_json::json!({
        "id": id,
        "method": method,
        "params": params,
    })
    .to_string();
    line.push('\n');
    write
        .write_all(line.as_bytes())
        .await
        .expect("write request");
}

/// Read one NDJSON line from the server with a 2-second timeout.
async fn recv_line(reader: &mut BufReader<OwnedReadHalf>) -> serde_json::Value {
    let mut buf = String::new();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut buf))
        .await
        .expect("recv_line timed out (2 s)")
        .expect("recv_line I/O error");
    assert!(!buf.is_empty(), "server closed connection unexpectedly");
    serde_json::from_str(buf.trim()).expect("recv_line: invalid JSON")
}

/// Perform the hello handshake and return the server's hello result value.
async fn hello(
    reader: &mut BufReader<OwnedReadHalf>,
    writer: &mut OwnedWriteHalf,
) -> serde_json::Value {
    send_request(
        writer,
        1,
        "hello",
        serde_json::json!({
            "client_name": "test-client",
            "protocol_version": "1.0",
        }),
    )
    .await;
    let resp = recv_line(reader).await;
    assert_eq!(resp["ok"], true, "hello must succeed");
    resp["result"].clone()
}

// ── Default test inputs ───────────────────────────────────────────

fn default_status() -> StatusResult {
    StatusResult {
        spice_connected: true,
        agent_connected: false,
        surfaces: vec![],
    }
}

fn empty_mirror() -> Arc<tokio::sync::Mutex<SurfaceMirror>> {
    Arc::new(tokio::sync::Mutex::new(SurfaceMirror::new()))
}

// ── Tests ─────────────────────────────────────────────────────────

/// 1. hello returns protocol version, server name, and all v1 supported sets.
#[tokio::test]
async fn hello_returns_protocol_version_and_supported_sets() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;

    let result = hello(&mut r, &mut w).await;
    assert_eq!(result["protocol_version"], "1.9");
    assert_eq!(result["server_name"], "ryll");

    let methods: Vec<String> =
        serde_json::from_value(result["supported_methods"].clone()).expect("supported_methods");
    assert!(methods.contains(&"hello".into()));
    assert!(methods.contains(&"status".into()));
    assert!(methods.contains(&"send_key".into()));
    assert!(methods.contains(&"paste".into()));
    assert!(methods.contains(&"screenshot".into()));
    assert!(methods.contains(&"subscribe".into()));
    assert!(methods.contains(&"unsubscribe".into()));
    // Added in v1.3.
    assert!(methods.contains(&"clipboard_set".into()));
    assert!(methods.contains(&"clipboard_get".into()));
    assert!(methods.contains(&"resize".into()));
    // Added in v1.4.
    assert!(methods.contains(&"stats".into()));
    assert_eq!(methods.len(), 11, "expected exactly 11 v1 methods");

    let events: Vec<String> =
        serde_json::from_value(result["supported_events"].clone()).expect("supported_events");
    assert!(events.contains(&"latency".into()));
    assert!(events.contains(&"agent_connected".into()));
    assert!(events.contains(&"paste_completed".into()));
    assert!(events.contains(&"paste_failed".into()));
    assert!(events.contains(&"dropped".into()));
    assert!(
        events.contains(&"surface_drawn".into()),
        "surface_drawn (added in v1.1) missing from supported_events: {:?}",
        events,
    );
    assert!(
        events.contains(&"clipboard_changed".into()),
        "clipboard_changed (added in v1.3) missing from supported_events: {:?}",
        events,
    );
    assert!(
        events.contains(&"input_rtt".into()),
        "input_rtt (added in v1.5) missing from supported_events: {:?}",
        events,
    );
    // 8 base events for any build; the `digest-decode` feature
    // appends one more.  Check the lower bound so the assertion
    // does not flap across feature configs.
    assert!(
        events.len() >= 8,
        "expected at least 8 events; got {}: {:?}",
        events.len(),
        events,
    );

    handle.stop().await;
}

/// 2. Sending any method before hello returns no_hello_yet; connection stays
///    open; hello then succeeds.
#[tokio::test]
async fn methods_before_hello_return_no_hello_yet() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;

    // Send status before hello — must get no_hello_yet.
    send_request(&mut w, 10, "status", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "no_hello_yet");
    assert_eq!(resp["id"], 10);

    // Now send hello — must succeed.
    hello(&mut r, &mut w).await;

    // Now send status — must succeed.
    send_request(&mut w, 11, "status", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true, "status after hello must succeed");

    handle.stop().await;
}

/// 3. Hello with a mismatched major version returns protocol_version_mismatch
///    and the server closes the connection.
#[tokio::test]
async fn protocol_version_mismatch_rejects_and_closes() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;

    send_request(
        &mut w,
        1,
        "hello",
        serde_json::json!({
            "client_name": "bad-client",
            "protocol_version": "2.0",
        }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "protocol_version_mismatch");

    // The server should close; next read yields EOF.
    let mut buf = String::new();
    let n = tokio::time::timeout(Duration::from_secs(2), r.read_line(&mut buf))
        .await
        .expect("timeout waiting for EOF")
        .expect("I/O error waiting for EOF");
    assert_eq!(n, 0, "expected EOF after version mismatch, got: {:?}", buf);

    handle.stop().await;
}

/// 4. A second connection while client A is active gets a busy error and is
///    closed; client A is unaffected.
#[tokio::test]
async fn busy_response_on_second_connection() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;

    // Client A connects and completes hello.
    let (mut ra, mut wa) = connect_client(&path).await;
    hello(&mut ra, &mut wa).await;

    // Client B connects while A is active.
    let (mut rb, _wb) = connect_client(&path).await;
    let resp = recv_line(&mut rb).await;
    assert_eq!(resp["ok"], false, "second client must get ok:false");
    assert_eq!(resp["error"]["code"], "busy");
    assert!(
        resp.get("id").is_none(),
        "busy response must not have an id field"
    );

    // Server closes B; next read is EOF.
    let mut buf = String::new();
    let n = tokio::time::timeout(Duration::from_secs(2), rb.read_line(&mut buf))
        .await
        .expect("timeout waiting for EOF on client B")
        .expect("I/O error waiting for EOF on client B");
    assert_eq!(n, 0, "expected EOF for busy-rejected client B");

    // Client A still works.
    send_request(&mut wa, 2, "status", serde_json::json!({})).await;
    let resp = recv_line(&mut ra).await;
    assert_eq!(
        resp["ok"], true,
        "client A must still function after B is rejected"
    );

    handle.stop().await;
}

/// 5. Status reflects the live provider state; updating the provider
///    causes subsequent status calls to see the new values.
#[tokio::test]
async fn status_reflects_live_state() {
    let status = MockStatusProvider::new(StatusResult {
        spice_connected: true,
        agent_connected: false,
        surfaces: vec![SurfaceInfo {
            channel_id: 0,
            surface_id: 0,
            width: 320,
            height: 240,
        }],
    });

    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(&mut w, 2, "status", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    let result = &resp["result"];
    assert_eq!(result["spice_connected"], true);
    assert_eq!(result["agent_connected"], false);
    let surfaces = result["surfaces"].as_array().expect("surfaces array");
    assert_eq!(surfaces.len(), 1);
    assert_eq!(surfaces[0]["width"], 320);
    assert_eq!(surfaces[0]["height"], 240);

    // Update the provider to reflect agent connecting.
    inputs.status.set(StatusResult {
        spice_connected: true,
        agent_connected: true,
        surfaces: vec![],
    });

    send_request(&mut w, 3, "status", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"]["agent_connected"], true);

    handle.stop().await;
}

/// 6. send_key translates each state variant to the correct InputEvent(s).
#[tokio::test]
async fn send_key_translates_to_input_events() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, mut inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // "down" → one KeyDown
    send_request(
        &mut w,
        2,
        "send_key",
        serde_json::json!({ "scancode": 0x1E, "state": "down" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"], serde_json::json!({}));

    let ev = inputs.input_rx.recv().await.expect("KeyDown event");
    assert!(
        matches!(ev, InputEvent::KeyDown(sc) if sc == 0x1E_u32),
        "expected KeyDown(0x1E), got {:?}",
        ev
    );

    // "up" with the make code → one KeyUp carrying the AT set-1
    // release code (make | 0x80).
    send_request(
        &mut w,
        3,
        "send_key",
        serde_json::json!({ "scancode": 0x1E, "state": "up" }),
    )
    .await;
    let _resp = recv_line(&mut r).await;
    let ev = inputs.input_rx.recv().await.expect("KeyUp event");
    assert!(
        matches!(ev, InputEvent::KeyUp(sc) if sc == 0x9E_u32),
        "expected KeyUp(0x9E), got {:?}",
        ev
    );

    // "up" with an explicit release code → unchanged (the release
    // bit is not double-applied), so clients that pre-set it stay
    // correct.
    send_request(
        &mut w,
        4,
        "send_key",
        serde_json::json!({ "scancode": 0x9E, "state": "up" }),
    )
    .await;
    let _resp = recv_line(&mut r).await;
    let ev = inputs.input_rx.recv().await.expect("KeyUp event");
    assert!(
        matches!(ev, InputEvent::KeyUp(sc) if sc == 0x9E_u32),
        "expected KeyUp(0x9E), got {:?}",
        ev
    );

    // "press" → KeyDown with the make code, then KeyUp with the
    // release code.  A single press must type exactly one character.
    send_request(
        &mut w,
        5,
        "send_key",
        serde_json::json!({ "scancode": 0x1E, "state": "press" }),
    )
    .await;
    let _resp = recv_line(&mut r).await;
    let ev1 = inputs.input_rx.recv().await.expect("KeyDown for press");
    let ev2 = inputs.input_rx.recv().await.expect("KeyUp for press");
    assert!(matches!(ev1, InputEvent::KeyDown(sc) if sc == 0x1E_u32));
    assert!(matches!(ev2, InputEvent::KeyUp(sc) if sc == 0x9E_u32));

    // Extended key (0xE0-prefixed, left arrow).  The client supplies
    // the logical form the protocol document specifies, `0xE04B`, and
    // the server must convert: an `InputEvent` scancode is serialised
    // little-endian, so the wire bytes want the prefix *first* and the
    // packed value is therefore `0x4BE0`.  The break bit goes on the
    // scancode byte, not the prefix, giving `0xCBE0`.
    //
    // Asserted twice on purpose, exactly as
    // `every_key_reaches_the_wire_the_way_the_gui_would_send_it` does
    // in ryll: once against a literal, so a regression in
    // `make_scancode` itself fails here rather than being cancelled
    // out, and once against `make_scancode`, so this verb cannot drift
    // away from the encoding the GUI and web paths use.  Asserting
    // only against the implementation is what let the previous values
    // (`0xE04B` / `0xE0CB`, both wrong on the wire) sit here green.
    send_request(
        &mut w,
        6,
        "send_key",
        serde_json::json!({ "scancode": 0xE04B, "state": "press" }),
    )
    .await;
    let _resp = recv_line(&mut r).await;
    let ev1 = inputs
        .input_rx
        .recv()
        .await
        .expect("KeyDown for extended press");
    let ev2 = inputs
        .input_rx
        .recv()
        .await
        .expect("KeyUp for extended press");
    assert!(
        matches!(ev1, InputEvent::KeyDown(sc) if sc == 0x4BE0_u32),
        "expected KeyDown(0x4BE0), got {:?}",
        ev1
    );
    assert!(
        matches!(ev2, InputEvent::KeyUp(sc) if sc == 0xCBE0_u32),
        "expected KeyUp(0xCBE0), got {:?}",
        ev2
    );
    assert_eq!(make_scancode(0xE04B, false), 0x4BE0);
    assert_eq!(make_scancode(0xE04B, true), 0xCBE0);

    // The same logical code with the break bit already set, as
    // kerbside's `press_key` sends it, must land on the identical wire
    // value: `make_scancode` ORs the bit in and OR-ing a set bit is a
    // no-op.  The protocol document promises this affordance, so it is
    // asserted rather than assumed.
    send_request(
        &mut w,
        7,
        "send_key",
        serde_json::json!({ "scancode": 0xE0CB, "state": "up" }),
    )
    .await;
    let _resp = recv_line(&mut r).await;
    let ev = inputs
        .input_rx
        .recv()
        .await
        .expect("KeyUp for pre-encoded extended release");
    assert!(
        matches!(ev, InputEvent::KeyUp(sc) if sc == 0xCBE0_u32),
        "expected KeyUp(0xCBE0), got {:?}",
        ev
    );

    // "sideways" → bad_state error; no InputEvent enqueued.
    send_request(
        &mut w,
        8,
        "send_key",
        serde_json::json!({ "scancode": 0x1E, "state": "sideways" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "bad_state");
    // Channel should be empty (no event was pushed for bad_state).
    assert!(
        inputs.input_rx.try_recv().is_err(),
        "no InputEvent expected for bad_state"
    );

    handle.stop().await;
}

/// 7. paste returns immediately and emits paste_completed when the
///    ChannelEvent arrives on the broadcast bus.
#[tokio::test]
async fn paste_returns_immediately_and_emits_paste_completed() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // Subscribe to paste_completed before pasting.
    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["paste_completed"] }),
    )
    .await;
    let _sub_resp = recv_line(&mut r).await;

    // Send paste.
    send_request(&mut w, 42, "paste", serde_json::json!({ "text": "ab" })).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"], serde_json::json!({}));

    // Inject the PasteCompleted event as if the inputs channel fired it.
    inputs
        .event_tx
        .send(ChannelEvent::PasteCompleted {
            chars: 2,
            elapsed_ms: 20,
            request_id: Some(RequestId::Int(42)),
        })
        .expect("broadcast send");

    // The next line from the server should be the paste_completed event.
    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "paste_completed");
    assert_eq!(ev["data"]["request_id"], 42);
    assert_eq!(ev["data"]["chars_sent"], 2);

    handle.stop().await;
}

/// A session that cannot type a paste refuses the request instead of
/// answering `ok` and dropping it in the inputs channel, where the
/// request would get no `paste_completed` and no `paste_failed` and a
/// driver following the protocol document would wait forever.
#[tokio::test]
async fn paste_without_paste_as_keystrokes_is_refused() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, mut inputs) = spawn_server_without_paste(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(&mut w, 9, "paste", serde_json::json!({ "text": "ab" })).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false, "the paste was accepted: {resp}");
    assert_eq!(resp["error"]["code"], "paste_not_enabled");
    assert!(
        resp["error"]["message"]
            .as_str()
            .expect("a message")
            .contains("--enable-paste-as-keystrokes"),
        "the message should name the flag: {resp}"
    );
    assert!(
        inputs.input_rx.try_recv().is_err(),
        "nothing should have been queued for the inputs channel"
    );

    handle.stop().await;
}

/// 8. paste_failed emits the paste_failed event with reason and request_id.
#[tokio::test]
async fn paste_failed_emits_event() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["paste_failed"] }),
    )
    .await;
    let _sub_resp = recv_line(&mut r).await;

    // Send a paste so the server registers the in-flight entry for id=7.
    send_request(&mut w, 7, "paste", serde_json::json!({ "text": "x" })).await;
    let _resp = recv_line(&mut r).await;

    // Inject a PasteFailed event.
    inputs
        .event_tx
        .send(ChannelEvent::PasteFailed {
            reason: "cancelled".into(),
            kind: PasteFailureKind::Cancelled,
            request_id: Some(RequestId::Int(7)),
        })
        .expect("broadcast send");

    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "paste_failed");
    assert_eq!(ev["data"]["request_id"], 7);
    assert_eq!(ev["data"]["reason"], "cancelled");

    handle.stop().await;
}

/// 9. subscribe returns only the known subset; unsubscribe returns only
///    names that were actually subscribed.
#[tokio::test]
async fn subscribe_returns_actual_subset() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // "moose" is not a known event; it must be silently dropped.
    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["latency", "moose", "agent_connected"] }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    let mut subscribed: Vec<String> =
        serde_json::from_value(resp["result"]["subscribed"].clone()).expect("subscribed array");
    subscribed.sort();
    assert_eq!(subscribed, vec!["agent_connected", "latency"]);

    // Unsubscribe agent_connected + a name we never subscribed to.
    send_request(
        &mut w,
        3,
        "unsubscribe",
        serde_json::json!({ "events": ["agent_connected", "nothing"] }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    let unsubscribed: Vec<String> =
        serde_json::from_value(resp["result"]["unsubscribed"].clone()).expect("unsubscribed array");
    assert_eq!(unsubscribed, vec!["agent_connected"]);

    handle.stop().await;
}

/// 10. A latency event is delivered when subscribed.
#[tokio::test]
async fn latency_event_delivered_when_subscribed() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["latency"] }),
    )
    .await;
    let _sub_resp = recv_line(&mut r).await;

    inputs
        .event_tx
        .send(ChannelEvent::PingInterval { interval_ms: 4.2 })
        .expect("broadcast send");

    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "latency");
    let sample_ms = ev["data"]["sample_ms"].as_f64().expect("sample_ms");
    // Allow a small floating-point tolerance.
    assert!(
        (sample_ms - 4.2_f64).abs() < 0.01,
        "expected sample_ms ≈ 4.2, got {}",
        sample_ms
    );
    let wallclock_us = ev["data"]["wallclock_us"].as_u64().expect("wallclock_us");
    assert!(wallclock_us > 0, "wallclock_us must be positive");

    handle.stop().await;
}

/// 10b. An input_rtt event is delivered under its own name, and only
/// to a client that subscribed to it, not to a `latency` subscriber.
#[tokio::test]
async fn input_rtt_event_delivered_only_when_subscribed() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["latency", "input_rtt"] }),
    )
    .await;
    let _sub_resp = recv_line(&mut r).await;

    inputs
        .event_tx
        .send(ChannelEvent::InputRoundTrip { rtt_ms: 7.5 })
        .expect("broadcast send");

    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "input_rtt");
    let rtt_ms = ev["data"]["rtt_ms"].as_f64().expect("rtt_ms");
    assert!(
        (rtt_ms - 7.5_f64).abs() < 0.01,
        "expected rtt_ms ≈ 7.5, got {}",
        rtt_ms
    );
    assert!(ev["data"]["wallclock_us"].as_u64().expect("wallclock_us") > 0);
    assert!(
        ev["data"].get("sample_ms").is_none(),
        "input_rtt carries rtt_ms, not sample_ms"
    );

    send_request(
        &mut w,
        3,
        "unsubscribe",
        serde_json::json!({ "events": ["input_rtt"] }),
    )
    .await;
    let _unsub_resp = recv_line(&mut r).await;
    inputs
        .event_tx
        .send(ChannelEvent::InputRoundTrip { rtt_ms: 9.0 })
        .expect("broadcast send");
    inputs
        .event_tx
        .send(ChannelEvent::PingInterval { interval_ms: 3.0 })
        .expect("broadcast send");
    let ev = recv_line(&mut r).await;
    assert_eq!(
        ev["event"], "latency",
        "the unsubscribed input_rtt must not arrive"
    );

    handle.stop().await;
}

/// 11. agent_connected events are emitted only on transitions.
#[tokio::test]
async fn agent_connected_event_only_on_transition() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["agent_connected"] }),
    )
    .await;
    let _sub_resp = recv_line(&mut r).await;

    // First publish of true → event delivered.
    inputs.agent_connected_tx.send_replace(true);
    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "agent_connected");
    assert_eq!(ev["data"]["connected"], true);

    // Second publish of true → no event (same state, not a transition).
    // Publish it, then publish false to produce a second observable
    // event.  We use that to confirm there is no intermediate event for
    // the duplicate true.  Yield between the two so the translator sees
    // the duplicate on its own rather than coalesced into the false.
    inputs.agent_connected_tx.send_replace(true);
    tokio::time::sleep(Duration::from_millis(20)).await;
    inputs.agent_connected_tx.send_replace(false);

    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "agent_connected");
    assert_eq!(
        ev["data"]["connected"], false,
        "expected the false transition, not a second true"
    );

    handle.stop().await;
}

/// 12. Queue overflow triggers a `dropped` event with count > 0.
///
/// Strategy: we need the event translator's outbound queue (256 slots)
/// to overflow, which requires the client to not read while events pile
/// up.  In a single-threaded tokio test runtime, async tasks only run
/// when the current task yields, so we can:
///
///   1. Subscribe (yields at recv_line so the server processes it).
///   2. Flood 1500 events onto the broadcast channel without yielding —
///      this overfills the broadcast ring buffer (capacity 1024) so when
///      the translator next runs it will see `Lagged(n)` which
///      increments `dropped_count` by n.
///   3. Yield (via a sleep) to let the translator and writer tasks run.
///   4. Send one more event: the translator will try_send it and, if
///      dropped_count > 0 and the queue is near-empty, emit `dropped`.
///   5. Read from the client socket; we should eventually see a `dropped`
///      event.
///
/// This path exercises the `broadcast::error::RecvError::Lagged` arm in
/// `event_translator_task`, which is the primary drop path for high-rate
/// sources.
///
/// Note: the exact drop count is an implementation detail.  The test
/// only asserts count > 0.  A 5-second overall timeout guards against
/// CI hangs.
#[tokio::test]
async fn dropped_event_after_queue_overflow() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["latency", "dropped"] }),
    )
    .await;
    let _sub_resp = recv_line(&mut r).await;

    // Flood 1500 events onto the broadcast.  The broadcast ring buffer
    // holds 1024; overfilling it guarantees the translator will see
    // Lagged when it next calls recv().
    for _ in 0..1500_u32 {
        let _ = inputs
            .event_tx
            .send(ChannelEvent::PingInterval { interval_ms: 1.0 });
    }

    // Give the server tasks (translator + writer) time to process the
    // flood and drain the outbound queue.
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Send a few more events to trigger the `dropped` flush now that
    // dropped_count > 0 and the queue has drained.
    for _ in 0..10_u32 {
        let _ = inputs
            .event_tx
            .send(ChannelEvent::PingInterval { interval_ms: 2.0 });
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Drain the client side until we see a `dropped` event or 5 s elapse.
    let mut saw_dropped = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let short = remaining.min(Duration::from_millis(500));
        let mut buf = String::new();
        match tokio::time::timeout(short, r.read_line(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => break, // EOF or I/O error
            Err(_) => continue,              // sub-timeout, keep looping
            Ok(Ok(_)) => {
                let ev: serde_json::Value =
                    serde_json::from_str(buf.trim()).unwrap_or(serde_json::Value::Null);
                if ev["event"] == "dropped" {
                    let count = ev["data"]["count"].as_u64().expect("count");
                    assert!(count > 0, "dropped count must be positive");
                    saw_dropped = true;
                    break;
                }
                // latency event — keep draining
            }
        }
    }

    assert!(
        saw_dropped,
        "expected a `dropped` event after overflowing the broadcast ring buffer"
    );

    handle.stop().await;
}

/// 13a. v1.1 `surface_drawn` event fires on an `ImageReady` injection.
#[tokio::test]
async fn surface_drawn_emitted_on_image_ready() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["surface_drawn"] }),
    )
    .await;
    let sub_resp = recv_line(&mut r).await;
    let subbed: Vec<String> =
        serde_json::from_value(sub_resp["result"]["subscribed"].clone()).expect("subscribed");
    assert_eq!(subbed, vec!["surface_drawn".to_string()]);

    inputs
        .event_tx
        .send(ChannelEvent::ImageReady {
            display_channel_id: 1,
            surface_id: 2,
            left: 0,
            top: 0,
            width: 4,
            height: 4,
            pixels: vec![0; 16 * 4],
            image_id: 99,
            produced_at_secs: 1.5,
        })
        .expect("broadcast send");

    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "surface_drawn");
    assert_eq!(ev["data"]["display_channel_id"], 1);
    assert_eq!(ev["data"]["surface_id"], 2);
    let produced = ev["data"]["produced_at_secs"]
        .as_f64()
        .expect("produced_at_secs");
    assert!(
        (produced - 1.5_f64).abs() < 1e-6,
        "produced_at_secs round-trip: got {}",
        produced
    );
    let wallclock_us = ev["data"]["wallclock_us"].as_u64().expect("wallclock_us");
    assert!(wallclock_us > 0, "wallclock_us must be positive");

    handle.stop().await;
}

/// 13b. v1.1 `surface_drawn` fires once for each of the six draw variants.
#[tokio::test]
async fn surface_drawn_emitted_for_each_draw_variant() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["surface_drawn"] }),
    )
    .await;
    let _sub_resp = recv_line(&mut r).await;

    // Inject one of each draw-bearing variant in a deterministic
    // order.  Vary the surface_id so the wire payloads can be
    // distinguished if the translator ever accidentally emitted a
    // duplicate for the same input.
    let events = [
        ChannelEvent::ImageReady {
            display_channel_id: 0,
            surface_id: 10,
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            pixels: vec![0; 4],
            image_id: 1,
            produced_at_secs: 0.1,
        },
        ChannelEvent::ImageReadyChroma {
            display_channel_id: 0,
            surface_id: 11,
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            pixels: vec![0; 4],
            chroma_rgba: [0, 0, 0, 0],
            image_id: 2,
            produced_at_secs: 0.2,
        },
        ChannelEvent::ImageReadyAlpha {
            display_channel_id: 0,
            surface_id: 12,
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            pixels: vec![0; 4],
            alpha: 128,
            image_id: 3,
            produced_at_secs: 0.3,
        },
        ChannelEvent::FillRect {
            display_channel_id: 0,
            surface_id: 13,
            rect: (0, 0, 1, 1),
            colour: [0; 4],
            clip: vec![],
            produced_at_secs: 0.4,
        },
        ChannelEvent::CopyBits {
            display_channel_id: 0,
            surface_id: 14,
            src_x: 0,
            src_y: 0,
            dest_rect: (0, 0, 1, 1),
            clip: vec![],
            produced_at_secs: 0.5,
        },
        ChannelEvent::Invert {
            display_channel_id: 0,
            surface_id: 15,
            rect: (0, 0, 1, 1),
            clip: vec![],
            produced_at_secs: 0.6,
        },
    ];
    for event in events {
        inputs.event_tx.send(event).expect("broadcast send");
    }

    let expected_surface_ids = [10u32, 11, 12, 13, 14, 15];
    for expected in expected_surface_ids {
        let ev = recv_line(&mut r).await;
        assert_eq!(
            ev["event"], "surface_drawn",
            "expected surface_drawn for surface_id {}",
            expected
        );
        assert_eq!(ev["data"]["surface_id"], expected);
    }

    handle.stop().await;
}

/// 13c. v1.1 `digest_updated` event fires on `DigestUpdated` injection
/// (digest-decode feature only).
///
/// Tests the translate_event arm only: that a synthetic
/// `ChannelEvent::DigestUpdated` produced upstream (in
/// `crate::digest::run_digest_poller`, gated by the same
/// feature) round-trips to a `digest_updated` wire event with
/// `frame_counter`, `framebuffer_hash`, `events`, and
/// `wallclock_us`.  End-to-end "QR-bytes-on-primary-surface →
/// wire event" verification lives upstream in the
/// shakenfist-visual-digest crate's `tests/qr.rs` round-trip
/// suite; reproducing the QR-render setup here would add
/// `qrcodegen` as a dev-dep just to re-test the same
/// invariant.
#[cfg(feature = "digest-decode")]
#[tokio::test]
async fn digest_updated_emitted_on_digest_event() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["digest_updated"] }),
    )
    .await;
    let sub_resp = recv_line(&mut r).await;
    let subbed: Vec<String> =
        serde_json::from_value(sub_resp["result"]["subscribed"].clone()).expect("subscribed");
    assert_eq!(
        subbed,
        vec!["digest_updated".to_string()],
        "hello must advertise digest_updated when digest-decode is on",
    );

    let events_json = serde_json::json!([
        {"keypress": {"unicode": "a", "scancode": 30, "timestamp_ms": 100}},
    ]);
    inputs
        .event_tx
        .send(ChannelEvent::DigestUpdated {
            frame_counter: 7,
            framebuffer_hash: 0xdead_beef,
            events: events_json.clone(),
        })
        .expect("broadcast send");

    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "digest_updated");
    assert_eq!(ev["data"]["frame_counter"], 7);
    assert_eq!(ev["data"]["framebuffer_hash"], 0xdead_beef_u32);
    assert_eq!(ev["data"]["events"], events_json);
    let wallclock_us = ev["data"]["wallclock_us"].as_u64().expect("wallclock_us");
    assert!(wallclock_us > 0, "wallclock_us must be positive");

    handle.stop().await;
}

/// 13. screenshot with format "png" returns a valid PNG of the right size.
#[tokio::test]
async fn screenshot_png_returns_valid_image() {
    // 4×4 test surface: each pixel cycles through RGBA bytes.
    let pixel_data: Vec<u8> = (0u8..16)
        .flat_map(|i| [i * 4, i * 4 + 1, i * 4 + 2, 255])
        .collect();
    let mirror = Arc::new(tokio::sync::Mutex::new(SurfaceMirror::with_test_surface(
        0,
        0,
        4,
        4,
        &pixel_data,
    )));

    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, mirror).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "screenshot",
        serde_json::json!({ "surface_id": 0, "format": "png" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true, "screenshot png: {:?}", resp);
    let result = &resp["result"];
    assert_eq!(result["width"], 4);
    assert_eq!(result["height"], 4);
    assert_eq!(result["format"], "png");

    let b64 = result["data_base64"].as_str().expect("data_base64 string");
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("base64 decode");

    // Verify it is a valid PNG by inspecting the magic bytes.
    assert_eq!(
        &raw[0..8],
        b"\x89PNG\r\n\x1a\n",
        "PNG magic bytes not found in screenshot output"
    );

    // Decode with the `image` crate to confirm dimensions.
    let img = image::load_from_memory(&raw).expect("PNG decode");
    assert_eq!(img.width(), 4);
    assert_eq!(img.height(), 4);

    handle.stop().await;
}

/// 14. screenshot with format "rgba" returns raw pixel bytes.
#[tokio::test]
async fn screenshot_rgba_returns_raw_pixels() {
    let pixel_data: Vec<u8> = (0u8..16).flat_map(|i| [i, i, i, 255]).collect();
    let mirror = Arc::new(tokio::sync::Mutex::new(SurfaceMirror::with_test_surface(
        0,
        0,
        4,
        4,
        &pixel_data,
    )));

    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, mirror).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "screenshot",
        serde_json::json!({ "surface_id": 0, "format": "rgba" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true, "screenshot rgba: {:?}", resp);
    let result = &resp["result"];
    assert_eq!(result["format"], "rgba");

    let b64 = result["data_base64"].as_str().expect("data_base64");
    let raw = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("base64 decode");

    // 4×4 RGBA = 64 bytes.
    assert_eq!(raw.len(), 64, "expected 4×4×4 = 64 bytes of RGBA data");

    handle.stop().await;
}

/// 15. screenshot for a non-existent surface returns no_such_surface.
#[tokio::test]
async fn screenshot_unknown_surface_returns_no_such_surface() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "screenshot",
        serde_json::json!({ "surface_id": 99 }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "no_such_surface");

    handle.stop().await;
}

/// 16. screenshot with an unsupported format returns unsupported_format.
#[tokio::test]
async fn screenshot_unsupported_format_returns_error() {
    let pixel_data: Vec<u8> = vec![0u8; 4 * 4 * 4];
    let mirror = Arc::new(tokio::sync::Mutex::new(SurfaceMirror::with_test_surface(
        0,
        0,
        4,
        4,
        &pixel_data,
    )));

    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, mirror).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "screenshot",
        serde_json::json!({ "surface_id": 0, "format": "jpeg" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "unsupported_format");

    handle.stop().await;
}

/// 17. Client disconnect cancels in-flight pastes.
///
/// The `CancellationToken` for each in-flight paste is fired by
/// `ClientState::cancel_all_pastes` on disconnect.  We verify this
/// indirectly: after dropping the writer, the `InputEvent::PasteText`
/// that was enqueued carries a cancellation token that `is_cancelled()`
/// after the client disconnects.
///
/// We cannot call `is_cancelled()` from the test directly because the
/// token lives inside the server's `ClientState`.  Instead we verify
/// that the token embedded in the `PasteText` event (retrieved from
/// `input_rx`) transitions to cancelled within 500 ms of the writer
/// being dropped.  This exercises the same code path that stops a long-
/// running paste from generating synthetic key events.
#[tokio::test]
async fn client_disconnect_cancels_in_flight_pastes() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, mut inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        99,
        "paste",
        serde_json::json!({ "text": "hello world" }),
    )
    .await;
    let _resp = recv_line(&mut r).await;

    // Pull the PasteText event out of the input mpsc so we have a
    // handle to its cancellation token.
    let ev = tokio::time::timeout(Duration::from_secs(2), inputs.input_rx.recv())
        .await
        .expect("timeout waiting for PasteText event")
        .expect("input_rx closed");

    let cancel_token = match ev {
        InputEvent::PasteText {
            cancel: Some(tok), ..
        } => tok,
        other => panic!("expected PasteText with cancel token, got {:?}", other),
    };

    assert!(
        !cancel_token.is_cancelled(),
        "token should not be cancelled yet"
    );

    // Drop the writer — this closes the client connection.
    drop(w);
    // Also drop the reader to fully close our end.
    drop(r);

    // Give the server a moment to detect the disconnect and call
    // cancel_all_pastes().
    tokio::time::timeout(Duration::from_millis(500), cancel_token.cancelled())
        .await
        .expect("cancel token was not fired within 500 ms of client disconnect");

    handle.stop().await;
}

/// 18. An unknown method returns unknown_method.
#[tokio::test]
async fn unknown_method_returns_unknown_method() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(&mut w, 1, "frobnicate", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "unknown_method");

    handle.stop().await;
}

/// 19. An agent transition survives a burst that lags the event bus.
///
/// The bus has 1024 slots; a client that falls further behind than that
/// skips what it lagged past. Agent state used to ride the bus, so a
/// transition published just before a burst was skipped along with it.
/// Published through the watch, it is still delivered.
#[tokio::test]
async fn agent_transition_survives_a_lagged_event_bus() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["agent_connected"] }),
    )
    .await;
    let _sub_resp = recv_line(&mut r).await;

    // No await between these, so on this single-threaded runtime the
    // translator cannot run until the burst has overrun its receiver.
    inputs.agent_connected_tx.send_replace(true);
    for _ in 0..2048 {
        let _ = inputs
            .event_tx
            .send(ChannelEvent::PingInterval { interval_ms: 1.0 });
    }

    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "agent_connected");
    assert_eq!(ev["data"]["connected"], true);

    handle.stop().await;
}

// ── Clipboard and resize (v1.3) ──────────────────────────────────

/// `clipboard_get` is null before either side has copied anything.
#[tokio::test]
async fn clipboard_get_is_null_when_nothing_was_copied() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(&mut w, 2, "clipboard_get", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"], serde_json::json!({ "text": null }));

    handle.stop().await;
}

/// `clipboard_set` puts the text where the main channel's poll reads
/// it, and `clipboard_get` reads it back; neither is a guest copy, so
/// no `clipboard_changed` is sent.
#[tokio::test]
async fn clipboard_set_is_seen_by_the_main_channel_and_read_back() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["clipboard_changed"] }),
    )
    .await;
    let sub = recv_line(&mut r).await;
    assert_eq!(
        sub["result"]["subscribed"],
        serde_json::json!(["clipboard_changed"])
    );

    send_request(
        &mut w,
        3,
        "clipboard_set",
        serde_json::json!({ "text": "héllo\nworld" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["id"], 3);
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"], serde_json::json!({}));
    assert_eq!(inputs.clipboard.get_text().as_deref(), Some("héllo\nworld"));

    send_request(&mut w, 4, "clipboard_get", serde_json::json!({})).await;
    // The next line must be the response: had `clipboard_set` raised
    // `clipboard_changed`, the event would be ahead of it.
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["id"], 4);
    assert_eq!(resp["result"]["text"], "héllo\nworld");

    handle.stop().await;
}

/// A guest copy stored by the main channel raises `clipboard_changed`
/// with its length and not its text, every time, and `clipboard_get`
/// then returns the text.
#[tokio::test]
async fn clipboard_changed_reports_each_guest_copy() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "subscribe",
        serde_json::json!({ "events": ["clipboard_changed"] }),
    )
    .await;
    let _sub = recv_line(&mut r).await;

    inputs.clipboard.set_text("from the guest").unwrap();
    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "clipboard_changed");
    assert_eq!(
        ev["data"],
        serde_json::json!({ "bytes": "from the guest".len() }),
        "the event carries the length, not the text"
    );

    // The same text copied again is reported again.
    inputs.clipboard.set_text("from the guest").unwrap();
    let ev = recv_line(&mut r).await;
    assert_eq!(ev["event"], "clipboard_changed");

    send_request(&mut w, 3, "clipboard_get", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["result"]["text"], "from the guest");

    handle.stop().await;
}

/// `clipboard_changed` is only sent to a subscriber, and a copy made
/// before the client connected is not replayed.
#[tokio::test]
async fn clipboard_changed_needs_a_subscription() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    inputs.clipboard.set_text("before connect").unwrap();
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // Not subscribed: no event, so the next line is this response.
    inputs.clipboard.set_text("unheard").unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    send_request(&mut w, 2, "status", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["id"], 2);

    send_request(
        &mut w,
        3,
        "subscribe",
        serde_json::json!({ "events": ["clipboard_changed"] }),
    )
    .await;
    let sub = recv_line(&mut r).await;
    assert_eq!(sub["id"], 3, "nothing from before subscribing is replayed");

    inputs.clipboard.set_text("heard").unwrap();
    let ev = recv_line(&mut r).await;
    assert_eq!(ev["data"]["bytes"], "heard".len());

    handle.stop().await;
}

/// A request line over the limit is refused with `bad_params`, without
/// an id since it was never parsed, and the connection is closed;
/// lines within it are served as usual.
#[tokio::test]
async fn an_over_long_request_line_is_refused_and_closes_the_connection() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) =
        spawn_server_with_line_limit(status, empty_mirror(), Some(256)).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "clipboard_set",
        serde_json::json!({ "text": "x".repeat(100) }),
    )
    .await;
    assert_eq!(recv_line(&mut r).await["ok"], true);

    send_request(
        &mut w,
        3,
        "clipboard_set",
        serde_json::json!({ "text": "y".repeat(300) }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "bad_params");
    assert!(resp.get("id").is_none(), "an unparsed line has no id");

    let mut rest = String::new();
    let n = tokio::time::timeout(Duration::from_secs(2), r.read_line(&mut rest))
        .await
        .expect("closed promptly")
        .expect("read");
    assert_eq!(n, 0, "the connection is closed");
    assert_eq!(inputs.clipboard.get_text(), Some("x".repeat(100)));

    handle.stop().await;
}

/// A request line that is not UTF-8 is refused, and the connection
/// carries on.
#[tokio::test]
async fn a_request_line_that_is_not_utf8_is_refused() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    w.write_all(b"{\"id\": 2, \"method\": \"status\", \"params\": {\"x\": \"\xff\"}}\n")
        .await
        .expect("write");
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "bad_params");

    send_request(&mut w, 3, "status", serde_json::json!({})).await;
    assert_eq!(recv_line(&mut r).await["id"], 3);

    handle.stop().await;
}

/// `clipboard_set` needs a string `text`.
#[tokio::test]
async fn clipboard_set_without_text_is_bad_params() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    for (id, params) in [
        (2, serde_json::json!({})),
        (3, serde_json::json!({ "text": 42 })),
        (4, serde_json::json!({ "text": null })),
    ] {
        send_request(&mut w, id, "clipboard_set", params).await;
        let resp = recv_line(&mut r).await;
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["error"]["code"], "bad_params");
    }
    assert_eq!(inputs.clipboard.get_text(), None);

    handle.stop().await;
}

/// `resize` queues the size for the main channel, rounded down to the
/// GUI's 8-pixel grid, and returns what it queued.
#[tokio::test]
async fn resize_queues_the_rounded_size() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, mut inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "resize",
        serde_json::json!({ "width": 1024, "height": 768 }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(
        resp["result"],
        serde_json::json!({ "width": 1024, "height": 768 })
    );
    assert_eq!(
        inputs.resize_rx.try_recv(),
        Ok(DisplaySize::Requested(1024, 768))
    );

    send_request(
        &mut w,
        3,
        "resize",
        serde_json::json!({ "width": 1366, "height": 5 }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(
        resp["result"],
        serde_json::json!({ "width": 1360, "height": 8 })
    );
    assert_eq!(
        inputs.resize_rx.try_recv(),
        Ok(DisplaySize::Requested(1360, 8))
    );

    handle.stop().await;
}

/// A full resize queue is `queue_full`, which a client can retry; a
/// closed one means the session has ended.
#[tokio::test]
async fn resize_reports_a_full_queue_apart_from_a_closed_one() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, mut inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // The harness's queue holds 32 and nothing drains it.
    for id in 2..34 {
        send_request(
            &mut w,
            id,
            "resize",
            serde_json::json!({ "width": 1024, "height": 768 }),
        )
        .await;
        assert_eq!(recv_line(&mut r).await["ok"], true);
    }
    send_request(
        &mut w,
        34,
        "resize",
        serde_json::json!({ "width": 1024, "height": 768 }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "queue_full");

    // Room again once the main channel takes one.
    assert!(inputs.resize_rx.try_recv().is_ok());
    send_request(
        &mut w,
        35,
        "resize",
        serde_json::json!({ "width": 1024, "height": 768 }),
    )
    .await;
    assert_eq!(recv_line(&mut r).await["ok"], true);

    drop(inputs.resize_rx);
    send_request(
        &mut w,
        36,
        "resize",
        serde_json::json!({ "width": 1024, "height": 768 }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "internal_error");

    handle.stop().await;
}

/// `resize` refuses a missing, non-integer, zero or oversized side, and
/// queues nothing.
#[tokio::test]
async fn resize_refuses_bad_sizes() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, mut inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    for (id, params) in [
        (2, serde_json::json!({ "width": 1024 })),
        (3, serde_json::json!({ "width": -1, "height": 768 })),
        (4, serde_json::json!({ "width": 1024.5, "height": 768 })),
        (5, serde_json::json!({ "width": 0, "height": 768 })),
        (6, serde_json::json!({ "width": 1024, "height": 0 })),
        (7, serde_json::json!({ "width": 16385, "height": 768 })),
    ] {
        send_request(&mut w, id, "resize", params.clone()).await;
        let resp = recv_line(&mut r).await;
        assert_eq!(resp["ok"], false, "{params}");
        assert_eq!(resp["error"]["code"], "bad_params", "{params}");
    }
    assert!(inputs.resize_rx.try_recv().is_err(), "nothing was queued");

    handle.stop().await;
}

// ── Stats (v1.4) ──────────────────────────────────────────────────

/// A stream as the display channel publishes it.
fn stream_snapshot(stream_id: u32, codec_type: u8, decoded_ok: u64, failed: u64) -> StreamSnapshot {
    StreamSnapshot {
        stream_id,
        codec_type,
        stream_width: 1280,
        stream_height: 720,
        frames_received: decoded_ok + failed + 1,
        frames_decoded_ok: decoded_ok,
        frames_decode_failed: failed,
        created_at_secs: 10.0,
        ..Default::default()
    }
}

/// Before the display channel publishes anything, `stats` is all zero,
/// and with no playback channel there is no `playback` object.
#[tokio::test]
async fn stats_starts_at_zero() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, _inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(&mut w, 2, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(
        resp["result"],
        serde_json::json!({ "display": {
            "channel_id": 0,
            "bytes_in": 0,
            "messages_received": 0,
            "marks_received": 0,
            "streams_active": 0,
            "streams_created_total": 0,
            "streams_destroyed_total": 0,
            "stream_data_orphan_count": 0,
            "stream_reports_sent_total": 0,
            "decodes": {},
            "streams": [],
            "streams_recently_destroyed": [],
        }, "clipboard": { "guest_texts_refused": 0 }})
    );

    handle.stop().await;
}

/// `stats` follows a stream through its life as a test driver polling
/// it would: open and decoding, then destroyed, when its codec and
/// counts are still there to assert on.
#[tokio::test]
async fn stats_reports_a_stream_while_open_and_after_it_is_destroyed() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    {
        let mut snap = inputs.display_snapshot.lock().unwrap();
        snap.channel_id = 2;
        snap.bytes_in = 123_456;
        snap.message_count = 300;
        // DISPLAY_MARK is opcode 102.
        snap.messages_recv_by_opcode.insert(102, 30);
        snap.messages_recv_by_opcode.insert(318, 200);
        snap.streams_created_total = 1;
        snap.streams_active = vec![stream_snapshot(7, 3, 40, 0)];
        snap.stream_reports_sent_total = 8;
        snap.h264_decode_total_count = 41;
    }
    send_request(&mut w, 2, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    let open_stream = serde_json::json!({
        "stream_id": 7,
        "surface_id": 0,
        "codec": "h264",
        "codec_type": 3,
        "width": 1280,
        "height": 720,
        "frames_received": 41,
        "frames_decoded_ok": 40,
        "frames_decode_failed": 0,
        "frames_dropped_empty_dest": 0,
        "created_at_secs": 10.0,
        "destroyed_at_secs": null,
    });
    assert_eq!(
        resp["result"],
        serde_json::json!({ "display": {
            "channel_id": 2,
            "bytes_in": 123_456,
            "messages_received": 300,
            "marks_received": 30,
            "streams_active": 1,
            "streams_created_total": 1,
            "streams_destroyed_total": 0,
            "stream_data_orphan_count": 0,
            "stream_reports_sent_total": 8,
            "decodes": { "h264": { "decodes_total": 41, "decode_failures_total": 0 } },
            "streams": [open_stream],
            "streams_recently_destroyed": [],
        }, "clipboard": { "guest_texts_refused": 0 }})
    );

    // The server destroys the stream.
    {
        let mut snap = inputs.display_snapshot.lock().unwrap();
        let mut destroyed = snap.streams_active.remove(0);
        destroyed.destroyed_at_secs = Some(12.5);
        snap.streams_recently_destroyed.push_back(destroyed);
        snap.streams_destroyed_total = 1;
    }
    send_request(&mut w, 3, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    let display = &resp["result"]["display"];
    assert_eq!(display["streams_active"], 0);
    assert_eq!(display["streams"], serde_json::json!([]));
    assert_eq!(display["streams_destroyed_total"], 1);
    let mut destroyed_stream = open_stream;
    destroyed_stream["destroyed_at_secs"] = serde_json::json!(12.5);
    assert_eq!(
        display["streams_recently_destroyed"],
        serde_json::json!([destroyed_stream])
    );

    handle.stop().await;
}

/// Codecs ryll cannot decode are still named, so a test can tell what
/// the server offered.
#[tokio::test]
async fn stats_names_every_spice_video_codec() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    inputs.display_snapshot.lock().unwrap().streams_active = (0..=6)
        .map(|codec| stream_snapshot(u32::from(codec), codec, 0, 0))
        .collect();
    send_request(&mut w, 2, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    let codecs: Vec<&str> = resp["result"]["display"]["streams"]
        .as_array()
        .expect("streams")
        .iter()
        .map(|s| s["codec"].as_str().expect("codec"))
        .collect();
    assert_eq!(
        codecs,
        ["unknown", "mjpeg", "vp8", "h264", "vp9", "h265", "unknown"]
    );

    handle.stop().await;
}

/// v1.9: `stats` carries what the clipboard counts -- guest texts a
/// client asked for and was answered an error instead, as too long to
/// carry whole. The count is incremented by whoever re-emits the
/// guest's text, which is the RDP clipboard channel, on the clipboard
/// that site and this server share; written here through that same
/// clipboard, which is all the server sees of it either way.
#[tokio::test]
async fn stats_reports_guest_clipboard_texts_refused() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // Zero, not absent, before anything has been refused.
    send_request(&mut w, 2, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(
        resp["result"]["clipboard"],
        serde_json::json!({ "guest_texts_refused": 0 })
    );

    inputs.clipboard.note_guest_text_refused();
    inputs.clipboard.note_guest_text_refused();
    send_request(&mut w, 3, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(
        resp["result"]["clipboard"],
        serde_json::json!({ "guest_texts_refused": 2 })
    );

    handle.stop().await;
}

/// v1.6: once a playback channel has published, `stats` carries its
/// counters, with the current stream's shape while one is playing and
/// `null` for it after `STOP`.
#[tokio::test]
async fn stats_reports_playback_once_the_channel_links() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // Linked, nothing played yet: zeros and nulls, not absence.
    inputs.playback_snapshot.lock().unwrap().channel_linked = true;
    send_request(&mut w, 2, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    assert_eq!(
        resp["result"]["playback"],
        serde_json::json!({
            "starts": 0,
            "starts_refused": 0,
            "stops": 0,
            "packets_received": 0,
            "packets_decoded": 0,
            "decode_failures": 0,
            "bytes_received": 0,
            "codec": null,
            "sample_rate": null,
            "channels": null,
        })
    );

    {
        let mut snap = inputs.playback_snapshot.lock().unwrap();
        snap.start_count = 2;
        snap.starts_refused = 3;
        snap.stop_count = 1;
        snap.data_packets_received = 500;
        snap.data_packets_decoded = 497;
        snap.data_packets_decode_failed = 2;
        snap.data_bytes_received = 66_000;
        snap.current_session = Some(PlaybackSessionInfo {
            started_at_secs: 4.0,
            mm_time_at_start: 1234,
            sample_rate_hz: 48_000,
            channels: 2,
            codec: PlaybackCodec::Opus,
        });
    }
    send_request(&mut w, 3, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(
        resp["result"]["playback"],
        serde_json::json!({
            "starts": 2,
            "starts_refused": 3,
            "stops": 1,
            "packets_received": 500,
            "packets_decoded": 497,
            "decode_failures": 2,
            "bytes_received": 66_000,
            "codec": "opus",
            "sample_rate": 48_000,
            "channels": 2,
        })
    );

    // STOP clears the stream; the counters stay.
    {
        let mut snap = inputs.playback_snapshot.lock().unwrap();
        snap.stop_count = 2;
        snap.current_session = None;
    }
    send_request(&mut w, 4, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    let playback = &resp["result"]["playback"];
    assert_eq!(playback["stops"], 2);
    assert_eq!(playback["packets_decoded"], 497);
    assert_eq!(playback["codec"], serde_json::Value::Null);
    assert_eq!(playback["sample_rate"], serde_json::Value::Null);
    assert_eq!(playback["channels"], serde_json::Value::Null);

    handle.stop().await;
}

/// v1.6: an unpublished playback snapshot leaves `playback` out of
/// `stats` even when its counters are not zero, and the codec names
/// cover raw PCM and modes ryll cannot play.
#[tokio::test]
async fn stats_omits_unlinked_playback_and_names_codecs() {
    let status = MockStatusProvider::new(default_status());
    let (path, handle, inputs) = spawn_server(status, empty_mirror()).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    inputs.playback_snapshot.lock().unwrap().start_count = 1;
    send_request(&mut w, 2, "stats", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true);
    let result = resp["result"].as_object().expect("result object");
    assert!(result.contains_key("display"));
    assert!(!result.contains_key("playback"), "got {:?}", result);

    for (id, codec, name) in [
        (3, PlaybackCodec::Raw, "raw"),
        (4, PlaybackCodec::Opus, "opus"),
        (5, PlaybackCodec::Other(2), "mode_2"),
    ] {
        {
            let mut snap = inputs.playback_snapshot.lock().unwrap();
            snap.channel_linked = true;
            snap.current_session = Some(PlaybackSessionInfo {
                started_at_secs: 0.0,
                mm_time_at_start: 0,
                sample_rate_hz: 44_100,
                channels: 1,
                codec,
            });
        }
        send_request(&mut w, id, "stats", serde_json::json!({})).await;
        let resp = recv_line(&mut r).await;
        assert_eq!(resp["result"]["playback"]["codec"], name);
        assert_eq!(resp["result"]["playback"]["sample_rate"], 44_100);
    }

    handle.stop().await;
}

// ── Binding ───────────────────────────────────────────────────────
//
// A socket that cannot be bound must be an error from `Server::bind`,
// so the caller can refuse to start; see shakenfist/ryll#488.

#[test]
fn bind_in_a_missing_directory_is_an_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("no-such-dir").join("control.sock");
    assert!(Server::bind(path).is_err());
}

#[test]
fn bind_to_a_path_too_long_for_sockaddr_un_is_an_error() {
    // sun_path is 108 bytes on Linux and 104 on macOS.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join(format!("{}.sock", "x".repeat(200)));
    assert!(Server::bind(path).is_err());
}

#[test]
fn bind_over_a_regular_file_is_an_error_and_keeps_the_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("control.sock");
    std::fs::write(&path, b"not a socket").expect("write file");

    let err = Server::bind(path.clone())
        .err()
        .expect("binding over a regular file must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&path).expect("file kept"), b"not a socket");
}

#[test]
fn bind_replaces_a_stale_socket_and_drop_unlinks_it() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("control.sock");
    // A socket file left behind by a previous run that is gone.
    drop(std::os::unix::net::UnixListener::bind(&path).expect("stale socket"));
    assert!(path.exists());

    let server = Server::bind(path.clone()).expect("bind over a stale socket");
    assert_eq!(server.path(), path.as_path());
    let metadata = std::fs::metadata(&path).expect("socket file");
    assert!(metadata.file_type().is_socket());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

    drop(server);
    assert!(
        !path.exists(),
        "dropping a bound server must unlink its socket"
    );
}

// ── Multi-monitor surfaces (ryll#549) ────────────────────────────

/// A mirror holding two monitors, built the way a session builds
/// one: a `SurfaceCreated` per display channel, then a fill so the
/// two monitors' pixels differ.
///
/// Each monitor of a multi-monitor SPICE session is its own display
/// channel with its own surface 0, which is the shape this whole
/// group of tests is about.
async fn two_monitor_mirror() -> Arc<tokio::sync::Mutex<SurfaceMirror>> {
    let mirror = Arc::new(tokio::sync::Mutex::new(SurfaceMirror::new()));
    {
        let mut guard = mirror.lock().await;
        for (channel_id, width, height, colour) in [
            (0u8, 8u32, 4u32, [10u8, 20, 30, 255]),
            (1u8, 4u32, 2u32, [40u8, 50, 60, 255]),
        ] {
            guard.apply_event(&ChannelEvent::SurfaceCreated {
                display_channel_id: channel_id,
                surface_id: 0,
                width,
                height,
            });
            guard.apply_event(&ChannelEvent::FillRect {
                display_channel_id: channel_id,
                surface_id: 0,
                rect: (0, 0, width, height),
                colour,
                clip: Vec::new(),
                produced_at_secs: 0.0,
            });
        }
    }
    mirror
}

/// A headless session creates a surface for every display channel,
/// and `status` reports each with the channel it belongs to.
///
/// `docs/multi-mode-parity.md` said for a long time that headless
/// never creates surfaces. It does, and this checks the half of
/// that row the control socket owns: the production `SessionStatus`
/// provider, over a mirror driven by channel events. The mirror is
/// synthesised here, so the other half -- that `--monitors N`
/// reaches a real session and the guest answers with a channel per
/// monitor -- still wants a multi-monitor guest and stays on
/// ryll#549.
#[tokio::test]
async fn status_lists_every_monitors_surface() {
    let mirror = two_monitor_mirror().await;
    let status: Arc<dyn StatusProvider> = Arc::new(SessionStatus::new(
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        watch::channel(true).1,
        mirror.clone(),
    ));
    let (path, handle) = spawn_server_with_provider(status, mirror).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(&mut w, 2, "status", serde_json::json!({})).await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true, "status: {:?}", resp);

    let mut surfaces: Vec<(u64, u64, u64, u64)> = resp["result"]["surfaces"]
        .as_array()
        .expect("surfaces is an array")
        .iter()
        .map(|s| {
            (
                s["channel_id"].as_u64().expect("channel_id"),
                s["surface_id"].as_u64().expect("surface_id"),
                s["width"].as_u64().expect("width"),
                s["height"].as_u64().expect("height"),
            )
        })
        .collect();
    surfaces.sort_unstable();
    assert_eq!(
        surfaces,
        vec![(0, 0, 8, 4), (1, 0, 4, 2)],
        "both monitors should be listed, each with its own channel"
    );

    handle.stop().await;
}

/// Every monitor `status` lists can be screenshotted.
///
/// This is the gap the check above found. Each monitor is
/// surface 0 of its own display channel, and before v1.8 the
/// `screenshot` verb built its key from the *primary's* channel and
/// whatever `surface_id` was asked for -- so the second monitor,
/// `{"channel_id": 1, "surface_id": 0}` in `status`, could not be
/// named: `surface_id: 0` returned the primary again and `surface_id:
/// 1` returned `no_such_surface`. `SessionStatus`'s own doc comment
/// claimed the surface list "matches what the `screenshot` verb would
/// observe", which is now true.
///
/// The two monitors are different sizes and colours so the assertions
/// cannot pass by reading the same surface twice.
#[tokio::test]
async fn each_monitor_can_be_screenshotted_by_its_channel() {
    let mirror = two_monitor_mirror().await;
    let status: Arc<dyn StatusProvider> = Arc::new(SessionStatus::new(
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        watch::channel(true).1,
        mirror.clone(),
    ));
    let (path, handle) = spawn_server_with_provider(status, mirror).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // The second monitor, named the way `status` reports it.
    send_request(
        &mut w,
        2,
        "screenshot",
        serde_json::json!({ "channel_id": 1, "surface_id": 0, "format": "rgba" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true, "second monitor screenshot: {:?}", resp);
    assert_eq!(resp["result"]["width"], 4);
    assert_eq!(resp["result"]["height"], 2);
    let raw = base64::engine::general_purpose::STANDARD
        .decode(resp["result"]["data_base64"].as_str().expect("data_base64"))
        .expect("base64 decode");
    assert_eq!(raw.len(), 4 * 2 * 4, "4x2 RGBA is 32 bytes");
    assert_eq!(
        &raw[0..4],
        &[40, 50, 60, 255],
        "the pixels should be the second monitor's, not the primary's"
    );

    // `channel_id` alone means that channel's surface 0, which is the
    // only surface a monitor has.
    send_request(
        &mut w,
        3,
        "screenshot",
        serde_json::json!({ "channel_id": 1, "format": "rgba" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true, "channel_id alone: {:?}", resp);
    assert_eq!(resp["result"]["width"], 4);
    assert_eq!(resp["result"]["height"], 2);

    handle.stop().await;
}

/// Omitting `channel_id` keeps exactly v1.7's behaviour.
///
/// Minor versions interoperate in both directions, so a v1.7 client
/// that knows nothing about `channel_id` has to go on getting what it
/// got before: no params at all is the primary surface, and
/// `surface_id` alone resolves against the primary's channel, which is
/// how a QXL guest's secondary surfaces are reached.
#[tokio::test]
async fn a_screenshot_without_a_channel_still_means_the_primary() {
    let mirror = two_monitor_mirror().await;
    // A secondary surface on the primary's channel, as a QXL guest
    // makes: same channel, surface 1.
    {
        let mut guard = mirror.lock().await;
        guard.apply_event(&ChannelEvent::SurfaceCreated {
            display_channel_id: 0,
            surface_id: 1,
            width: 2,
            height: 2,
        });
        guard.apply_event(&ChannelEvent::FillRect {
            display_channel_id: 0,
            surface_id: 1,
            rect: (0, 0, 2, 2),
            colour: [70, 80, 90, 255],
            clip: Vec::new(),
            produced_at_secs: 0.0,
        });
    }
    let status: Arc<dyn StatusProvider> = Arc::new(SessionStatus::new(
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        watch::channel(true).1,
        mirror.clone(),
    ));
    let (path, handle) = spawn_server_with_provider(status, mirror).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    // No params: the primary surface, 8x4.
    send_request(
        &mut w,
        2,
        "screenshot",
        serde_json::json!({ "format": "rgba" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true, "default surface: {:?}", resp);
    assert_eq!(resp["result"]["width"], 8);
    assert_eq!(resp["result"]["height"], 4);

    // `surface_id` alone: surface 1 of the primary's channel, 2x2 --
    // not surface 0 of channel 1, which is 4x2.
    send_request(
        &mut w,
        3,
        "screenshot",
        serde_json::json!({ "surface_id": 1, "format": "rgba" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], true, "surface_id alone: {:?}", resp);
    assert_eq!(resp["result"]["width"], 2);
    assert_eq!(resp["result"]["height"], 2);
    let raw = base64::engine::general_purpose::STANDARD
        .decode(resp["result"]["data_base64"].as_str().expect("data_base64"))
        .expect("base64 decode");
    assert_eq!(
        &raw[0..4],
        &[70, 80, 90, 255],
        "surface_id alone should still mean the primary channel's surface"
    );

    handle.stop().await;
}

/// `surface_id` alone follows the *primary's* channel, even when that
/// is not channel 0.
///
/// The test above cannot tell the two apart, because its primary
/// surface is on channel 0 -- a mutation check caught that: replacing
/// "the primary's channel" with a literal 0 left every assertion
/// passing. This fixture's only display channel is 2, as a session
/// whose first monitor is not channel 0 would have, so the literal
/// would now return `no_such_surface`.
///
/// Both surfaces are on channel 2, so which one `primary_key` picks
/// does not matter to the channel this resolves to -- only the sizes
/// distinguish the surfaces, and `surface_id: 1` has to find the
/// smaller one.
#[tokio::test]
async fn surface_id_alone_follows_the_primarys_channel() {
    let mirror = Arc::new(tokio::sync::Mutex::new(SurfaceMirror::new()));
    {
        let mut guard = mirror.lock().await;
        for (surface_id, width, height, colour) in [
            (0u32, 8u32, 4u32, [10u8, 20, 30, 255]),
            (1u32, 2u32, 2u32, [70u8, 80, 90, 255]),
        ] {
            guard.apply_event(&ChannelEvent::SurfaceCreated {
                display_channel_id: 2,
                surface_id,
                width,
                height,
            });
            guard.apply_event(&ChannelEvent::FillRect {
                display_channel_id: 2,
                surface_id,
                rect: (0, 0, width, height),
                colour,
                clip: Vec::new(),
                produced_at_secs: 0.0,
            });
        }
    }
    let status: Arc<dyn StatusProvider> = Arc::new(SessionStatus::new(
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        watch::channel(true).1,
        mirror.clone(),
    ));
    let (path, handle) = spawn_server_with_provider(status, mirror).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "screenshot",
        serde_json::json!({ "surface_id": 1, "format": "rgba" }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(
        resp["ok"], true,
        "surface 1 of the only channel should be reachable: {:?}",
        resp
    );
    assert_eq!(resp["result"]["width"], 2);
    assert_eq!(resp["result"]["height"], 2);
    let raw = base64::engine::general_purpose::STANDARD
        .decode(resp["result"]["data_base64"].as_str().expect("data_base64"))
        .expect("base64 decode");
    assert_eq!(
        &raw[0..4],
        &[70, 80, 90, 255],
        "the pixels should be surface 1's"
    );

    handle.stop().await;
}

/// A pair with no surface is refused, and the error names the pair
/// that was asked for.
///
/// The old message interpolated the channel it had resolved rather
/// than the one asked for, so a caller who asked for channel 3 was
/// told there was no surface on channel 0 -- a channel it had not
/// mentioned and, before v1.8, could not have mentioned.
#[tokio::test]
async fn an_unknown_channel_is_refused_by_name() {
    let mirror = two_monitor_mirror().await;
    let status: Arc<dyn StatusProvider> = Arc::new(SessionStatus::new(
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        watch::channel(true).1,
        mirror.clone(),
    ));
    let (path, handle) = spawn_server_with_provider(status, mirror).await;
    let (mut r, mut w) = connect_client(&path).await;
    hello(&mut r, &mut w).await;

    send_request(
        &mut w,
        2,
        "screenshot",
        serde_json::json!({ "channel_id": 3, "surface_id": 7 }),
    )
    .await;
    let resp = recv_line(&mut r).await;
    assert_eq!(resp["ok"], false);
    assert_eq!(resp["error"]["code"], "no_such_surface");
    let message = resp["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_string();
    assert!(
        message.contains("channel_id=3") && message.contains("surface_id=7"),
        "the error should name the pair that was asked for: {}",
        message
    );
    assert!(
        message.contains("status"),
        "and say where the answerable pairs are listed: {}",
        message
    );

    handle.stop().await;
}
