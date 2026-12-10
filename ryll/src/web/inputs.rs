//! Browser → renderer input relay.
//!
//! Drains the WebRTC bridge's control data channel
//! ([`shakenfist_spice_webrtc::WebrtcBridge::control_rx`]),
//! parses JSON input messages from `app.js`, and forwards them
//! into the renderer's existing `input_tx`
//! ([`shakenfist_spice_renderer::InputEvent`]) and `resize_tx`
//! (`(width, height)`) channels.
//!
//! Raw 16-bit AT scancodes travel on the wire. The
//! browser ports the [`scancode_for_logical_key`] table from
//! `shakenfist_spice_renderer::channels::inputs` directly to a
//! `KeyboardEvent.code` → scancode lookup, so this side just
//! needs to wrap the integer in an [`InputEvent::KeyDown`] /
//! [`KeyUp`]. Pointer coordinates arrive as normalised `[0, 1]`
//! floats; we denormalise against the surface mirror's primary
//! surface dimensions to get the SPICE pixel coordinates the
//! renderer's [`InputsChannel`] expects.
//!
//! Which pointer message we then send depends on the negotiated
//! mouse mode, read from the session's `SessionState` watch:
//! absolute positions in client mode, relative deltas in server
//! mode. [`run_mouse_mode_tracker`] tells the browser too. A
//! SPICE server discards the form it did not negotiate without
//! saying anything, so sending the wrong one presents as a dead
//! pointer rather than as an error.
//!
//! [`scancode_for_logical_key`]: shakenfist_spice_renderer
//! [`InputEvent::KeyDown`]: shakenfist_spice_renderer::InputEvent
//! [`KeyUp`]: shakenfist_spice_renderer::InputEvent::KeyUp
//! [`InputsChannel`]: shakenfist_spice_renderer

use std::sync::Arc;

use serde::Deserialize;
use shakenfist_spice_renderer::{
    even_dimensions, make_scancode, InputEvent, LockKeys, PointerTranslator, SurfaceMirror,
    WheelAccumulator,
};
use tokio::sync::{mpsc, watch, Mutex};
use tracing::{debug, info, warn};

use super::control::{send_msg, ControlMsg, ControlSink};

/// Wire-format browser → server input messages. The `type`
/// discriminator matches the JSON envelopes built by `app.js`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum BrowserMsg {
    /// Keyboard key event. `scancode` is a wire-format SPICE /
    /// AT scancode (extended keys carry the 0xE0 prefix in the
    /// low byte; see `make_scancode` in
    /// `shakenfist_spice_renderer::channels::inputs`).
    #[serde(rename = "key")]
    Key { scancode: u32, down: bool },

    /// Pointer-move with normalised `[0, 1]` coordinates over
    /// the rendered video area (already letterbox-corrected on
    /// the browser side).
    #[serde(rename = "pointer-move")]
    PointerMove { x_norm: f32, y_norm: f32 },

    /// Pointer-button press/release. `button` is the SPICE
    /// bitmask: 1=LEFT, 2=MIDDLE, 4=RIGHT. Scroll-up/down (8/16)
    /// arrive as `Wheel` instead and are placed by
    /// `PointerTranslator::wheel`, not sent as buttons from here.
    #[serde(rename = "pointer-button")]
    PointerButton {
        button: u32,
        down: bool,
        x_norm: f32,
        y_norm: f32,
    },

    /// The browser's lock-key state, from
    /// `KeyboardEvent.getModifierState`, sent when it changes.
    ///
    /// A browser cannot be asked outside a key event, so the shell
    /// reports this on each key rather than at connect; until the
    /// first key arrives the session keeps the lock state the inputs
    /// channel asserted when it opened.
    #[serde(rename = "lock-keys")]
    LockKeys { caps: bool, num: bool, scroll: bool },

    /// Mouse wheel movement, as the browser reported it: `delta_y`
    /// is `WheelEvent.deltaY` and `mode` is its `deltaMode`.
    ///
    /// The raw delta is relayed rather than a click count worked out
    /// in `app.js`, so that the fraction-carrying and the per-frame
    /// clamp are the ones the GUI uses
    /// (`shakenfist_spice_renderer::WheelAccumulator`) and are
    /// testable here. It also means the browser only has to report
    /// what it saw.
    #[serde(rename = "wheel")]
    Wheel { delta_y: f32, mode: u32 },

    /// Initial viewport message — browser tells us how big its
    /// `<video>` element is. We forward `(width, height)` to
    /// the renderer's `resize_tx`, which drives
    /// `VDAgentMonitorsConfig` in `MainChannel`.
    #[serde(rename = "viewport")]
    Viewport { width: u32, height: u32 },

    /// Sent by `app.js` from `dc.onopen`, and answered with the
    /// current mouse mode.
    ///
    /// This exists because the server has no way to know when the
    /// datachannel became usable. `WebrtcBridge::send_control` writes
    /// straight to the DC with no buffering and no open-state
    /// tracking, so anything pushed before SCTP finishes is dropped —
    /// and the mouse mode is announced by the SPICE server at
    /// session-init, long before any browser connects, so there is no
    /// later broadcast to catch the browser up. Sending it from
    /// `post_offer` looked like a fix but ran strictly before the
    /// answer SDP was even returned.
    ///
    /// A browser-initiated hello inverts that: the only party that
    /// knows the channel is open is the one that opened it, and its
    /// first message proves it. The reply then cannot be too early by
    /// construction rather than by timing.
    #[serde(rename = "hello")]
    Hello,
}

/// Tell the browser each time the SPICE session's mouse mode
/// changes.
///
/// The browser draws the cursor differently per mode, so it needs
/// to know as well as [`run_input_relay`], which reads the same
/// watch for itself. This is a long-lived task spawned once by
/// `run_web`, not per bridge: the control queue outlives any one
/// browser, and a browser that connects later is caught up by its
/// `hello` rather than by this task.
///
/// `mouse_mode` is a `watch`, so several changes made while this
/// task was not running arrive as the latest of them and none is
/// ever skipped. Returns when the session's `SessionState` is
/// dropped, which is when the session ends.
pub async fn run_mouse_mode_tracker(mut mouse_mode: watch::Receiver<u32>, control_tx: ControlSink) {
    while mouse_mode.changed().await.is_ok() {
        let mode = *mouse_mode.borrow_and_update();
        info!("web inputs: mouse mode is now {}", mode);
        send_msg(&control_tx, &ControlMsg::MouseMode { mode });
    }
    debug!("web inputs: mouse mode tracker exiting (session ended)");
}

/// Spawn-friendly relay. Loops until `control_rx` closes (i.e.
/// the bridge dropped its sender, normally because the data
/// channel went away). Bad JSON is logged at debug and
/// otherwise ignored; we never panic on browser-supplied input.
///
/// `mouse_mode` selects how pointer movement is delivered, and
/// getting it wrong is silent: see the `PointerMove` arm.
///
/// `no_video_codec` is this bridge's own negotiation outcome, taken
/// from `video_negotiated()` after the answer settled and passed in by
/// value. One relay is spawned per bridge, so the fact is this
/// viewer's for as long as the relay lives; it was a shared cell on
/// `WebState` until #314, where a second viewer's offer could land
/// between the first's negotiation and its `hello`.
pub async fn run_input_relay(
    mut control_rx: mpsc::Receiver<Vec<u8>>,
    input_tx: mpsc::Sender<InputEvent>,
    resize_tx: mpsc::Sender<shakenfist_spice_renderer::DisplaySize>,
    surface_mirror: Arc<Mutex<SurfaceMirror>>,
    mouse_mode: watch::Receiver<u32>,
    control_tx: ControlSink,
    no_video_codec: bool,
) {
    // Remembers the last pointer position in surface pixels, for
    // deriving relative deltas in server mouse mode.
    let mut pointer = PointerTranslator::new();
    // Sums wheel deltas too small to be a click on their own. Per
    // relay, so one viewer's part-scroll is not handed to another.
    let mut wheel = WheelAccumulator::new();

    while let Some(payload) = control_rx.recv().await {
        let msg: BrowserMsg = match serde_json::from_slice(&payload) {
            Ok(m) => m,
            Err(e) => {
                debug!(
                    "web inputs: invalid JSON ({}): {:?}",
                    e,
                    std::str::from_utf8(&payload).ok()
                );
                continue;
            }
        };

        match msg {
            BrowserMsg::Key { scancode, down } => {
                // `app.js` sends the logical scancode -- a plain code
                // like 0x13, or an 0xE0-prefixed one like 0xE048 for
                // Up arrow. The inputs channel writes what it is
                // given straight onto the wire, so the conversion has
                // to happen here, through the same function the GUI
                // path uses. Doing it by hand is how this diverged:
                // releases went out without the break bit, so every
                // key the guest saw stayed held and auto-repeated.
                let event = if down {
                    InputEvent::KeyDown(make_scancode(scancode, false))
                } else {
                    InputEvent::KeyUp(make_scancode(scancode, true))
                };
                if input_tx.send(event).await.is_err() {
                    warn!("web inputs: input_tx receiver dropped; relay exiting");
                    return;
                }
            }

            BrowserMsg::PointerMove { x_norm, y_norm } => {
                // Denormalise against the primary surface size so
                // the SPICE inputs channel sees pixel coordinates.
                // If there's no primary yet (browser sent input
                // before SPICE finished session-init) drop
                // the event silently.
                let size = {
                    let guard = surface_mirror.lock().await;
                    guard.primary_surface().map(|s| s.size())
                };
                let Some((w, h)) = size else { continue };
                let (x, y) = denormalise(x_norm, y_norm, w, h);

                // Which message the server will actually act on
                // depends on the mouse mode, and it ignores the
                // wrong one without complaint; the translator makes
                // that choice, the same way for the GUI. Sending
                // absolute positions to a server-mode session moves
                // nothing at all, which is what made this worth
                // fixing rather than documenting.
                //
                // Copied out rather than matched on the borrow, which
                // holds the watch's read lock.
                let mode = *mouse_mode.borrow();
                let Some(event) = pointer.motion(mode, x, y) else {
                    continue;
                };

                if input_tx.send(event).await.is_err() {
                    warn!("web inputs: input_tx receiver dropped; relay exiting");
                    return;
                }
            }

            BrowserMsg::PointerButton {
                button,
                down,
                x_norm,
                y_norm,
            } => {
                let size = {
                    let guard = surface_mirror.lock().await;
                    guard.primary_surface().map(|s| s.size())
                };
                let Some((w, h)) = size else { continue };
                let (x, y) = denormalise(x_norm, y_norm, w, h);
                // Buttons carry coordinates too. In server mode a
                // click away from the last move is preceded by the
                // delta to it, since a press carries no position.
                let mode = *mouse_mode.borrow();
                for event in pointer.button(mode, button, down, Some((x, y))) {
                    if input_tx.send(event).await.is_err() {
                        warn!("web inputs: input_tx receiver dropped; relay exiting");
                        return;
                    }
                }
            }

            BrowserMsg::LockKeys { caps, num, scroll } => {
                let locks = LockKeys {
                    caps_lock: caps,
                    num_lock: num,
                    scroll_lock: scroll,
                };
                debug!("web inputs: lock keys {:?}", locks);
                if input_tx
                    .send(InputEvent::KeyModifiers(locks.to_modifiers()))
                    .await
                    .is_err()
                {
                    warn!("web inputs: input_tx receiver dropped; relay exiting");
                    return;
                }
            }

            BrowserMsg::Wheel { delta_y, mode } => {
                wheel.add_clicks(wheel_clicks(delta_y, mode));
                let clicks = wheel.take_clicks();
                if clicks == 0 {
                    // A trackpad delta too small to be a whole click
                    // yet. It is kept, not dropped: the accumulator
                    // holds the fraction until it reaches one.
                    continue;
                }
                // The wheel lands at the translator's last position,
                // which the pointer-move arm keeps up to date, the
                // same way the GUI places it.
                for event in pointer.wheel(clicks) {
                    if input_tx.send(event).await.is_err() {
                        warn!("web inputs: input_tx receiver dropped; relay exiting");
                        return;
                    }
                }
            }

            BrowserMsg::Viewport { width, height } => {
                // Round to even before asking the guest for the
                // mode. The browser reports `Math.round()` of a CSS
                // size, so odd values are ordinary, and nothing
                // between here and vdagent rounds — the guest would
                // grant exactly what it was asked for and the H.264
                // encoder cannot code an odd surface. Asking for a
                // size the encoder can use is cheaper than teaching
                // every downstream stage to cope with one it cannot.
                let (width, height) = even_dimensions(width, height);
                debug!("web inputs: viewport {}x{}", width, height);
                if width == 0 || height == 0 {
                    debug!("web inputs: ignoring degenerate viewport");
                    continue;
                }
                if resize_tx
                    .send(shakenfist_spice_renderer::DisplaySize::Requested(
                        width, height,
                    ))
                    .await
                    .is_err()
                {
                    warn!("web inputs: resize_tx receiver dropped");
                }
            }

            BrowserMsg::Hello => {
                let mode = *mouse_mode.borrow();
                debug!("web inputs: hello; replying with mouse mode {}", mode);
                send_msg(&control_tx, &ControlMsg::MouseMode { mode });

                // The hello is also the first moment this can be
                // delivered: negotiation settled during
                // `accept_offer`, before this channel existed. A
                // viewer that did negotiate video hears nothing.
                if no_video_codec {
                    debug!("web inputs: hello; this viewer negotiated no video codec");
                    send_msg(&control_tx, &ControlMsg::NoVideoCodec);
                }
            }
        }
    }
    debug!("web inputs: control_rx closed; relay exiting");
}

/// `WheelEvent.deltaMode` values. The browser picks which it
/// reports in, and the same browser changes its mind between a mouse
/// and a trackpad, so all three have to be handled.
const DOM_DELTA_PIXEL: u32 = 0;
const DOM_DELTA_LINE: u32 = 1;
const DOM_DELTA_PAGE: u32 = 2;

/// Pixels of `DOM_DELTA_PIXEL` scroll that make one wheel click.
/// Chromium and WebKit report one wheel notch as about this much;
/// a trackpad reports many smaller deltas, which the accumulator
/// adds up.
const PIXELS_PER_WHEEL_CLICK: f32 = 100.0;

/// Lines of `DOM_DELTA_LINE` scroll that make one wheel click.
/// Gecko reports one notch as three lines.
const LINES_PER_WHEEL_CLICK: f32 = 3.0;

/// Turn a browser wheel delta into clicks, positive for up.
///
/// A browser's positive `deltaY` scrolls the content down, which is
/// the opposite sign to a SPICE wheel click, so the sign flips here.
/// An unknown `deltaMode` is worth nothing: a future mode would
/// otherwise be read in whichever unit happened to be the fallback
/// and scroll the guest by a wild amount.
fn wheel_clicks(delta_y: f32, mode: u32) -> f32 {
    match mode {
        DOM_DELTA_PIXEL => -delta_y / PIXELS_PER_WHEEL_CLICK,
        DOM_DELTA_LINE => -delta_y / LINES_PER_WHEEL_CLICK,
        // One page-sized step is one click rather than a screenful of
        // them: the guest scrolls by its own page, so sending more
        // would compound the two.
        DOM_DELTA_PAGE => -delta_y,
        _ => {
            debug!("web inputs: ignoring wheel event with deltaMode {}", mode);
            0.0
        }
    }
}

/// Map normalised `[0, 1]` coordinates to absolute pixel
/// coordinates within a `(w, h)` surface. Out-of-range inputs
/// are clamped — the browser side already clamps for letterbox,
/// but we re-clamp defensively in case the JS table evolves.
fn denormalise(x_norm: f32, y_norm: f32, w: u32, h: u32) -> (u32, u32) {
    let x = (x_norm.clamp(0.0, 1.0) * (w as f32)).round() as i64;
    let y = (y_norm.clamp(0.0, 1.0) * (h as f32)).round() as i64;
    // The cast to u32 below is bounded by the clamp above —
    // the result is in `[0, w]` (inclusive). Saturate the
    // upper edge to `w - 1` / `h - 1` so a `1.0` input doesn't
    // land off the end of the surface.
    let x = x.clamp(0, w.saturating_sub(1) as i64) as u32;
    let y = y.clamp(0, h.saturating_sub(1) as i64) as u32;
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shakenfist_spice_protocol::{MOUSE_MODE_CLIENT, MOUSE_MODE_SERVER};
    use shakenfist_spice_renderer::ChannelEvent;
    use std::time::Duration;

    async fn primary_mirror(width: u32, height: u32) -> Arc<Mutex<SurfaceMirror>> {
        let mirror = Arc::new(Mutex::new(SurfaceMirror::new()));
        {
            let mut guard = mirror.lock().await;
            guard.apply_event(&ChannelEvent::SurfaceCreated {
                display_channel_id: 0,
                surface_id: 0,
                width,
                height,
            });
        }
        mirror
    }

    /// Helper: run the relay against a fresh set of channels.
    /// Returns the senders the test can drive plus the receivers
    /// the test asserts against and the relay's join handle.
    #[allow(clippy::type_complexity)]
    fn spawn_relay(
        mirror: Arc<Mutex<SurfaceMirror>>,
    ) -> (
        mpsc::Sender<Vec<u8>>,
        mpsc::Receiver<InputEvent>,
        mpsc::Receiver<shakenfist_spice_renderer::DisplaySize>,
        tokio::task::JoinHandle<()>,
    ) {
        spawn_relay_in_mode(mirror, MOUSE_MODE_CLIENT)
    }

    #[allow(clippy::type_complexity)]
    fn spawn_relay_in_mode(
        mirror: Arc<Mutex<SurfaceMirror>>,
        mode: u32,
    ) -> (
        mpsc::Sender<Vec<u8>>,
        mpsc::Receiver<InputEvent>,
        mpsc::Receiver<shakenfist_spice_renderer::DisplaySize>,
        tokio::task::JoinHandle<()>,
    ) {
        // The sender is dropped at once; the receiver keeps the value.
        spawn_relay_sharing_mode(mirror, watch::channel(mode).1)
    }

    /// As [`spawn_relay_in_mode`], but the caller keeps the mode's
    /// sender so it can change the mode while the relay is running —
    /// which is how the main channel drives it in production.
    #[allow(clippy::type_complexity)]
    fn spawn_relay_sharing_mode(
        mirror: Arc<Mutex<SurfaceMirror>>,
        mouse_mode: watch::Receiver<u32>,
    ) -> (
        mpsc::Sender<Vec<u8>>,
        mpsc::Receiver<InputEvent>,
        mpsc::Receiver<shakenfist_spice_renderer::DisplaySize>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, input_rx, resize_rx, _outbound, handle) =
            spawn_relay_watching_outbound(mirror, mouse_mode);
        (tx, input_rx, resize_rx, handle)
    }

    /// As above, and also hands back the outbound control queue, so a
    /// test can read exactly what the browser would have been sent.
    #[allow(clippy::type_complexity)]
    fn spawn_relay_watching_outbound(
        mirror: Arc<Mutex<SurfaceMirror>>,
        mouse_mode: watch::Receiver<u32>,
    ) -> (
        mpsc::Sender<Vec<u8>>,
        mpsc::Receiver<InputEvent>,
        mpsc::Receiver<shakenfist_spice_renderer::DisplaySize>,
        mpsc::Receiver<Vec<u8>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (control_tx, control_rx) = mpsc::channel::<Vec<u8>>(16);
        let (input_tx, input_rx) = mpsc::channel::<InputEvent>(16);
        let (resize_tx, resize_rx) = mpsc::channel::<shakenfist_spice_renderer::DisplaySize>(4);
        let (outbound_tx, outbound_rx) = crate::web::control::control_queue();
        let handle = tokio::spawn(run_input_relay(
            control_rx,
            input_tx,
            resize_tx,
            mirror,
            mouse_mode,
            outbound_tx,
            // Every existing case is a viewer that negotiated video
            // normally; the no-video reply has its own test below.
            false,
        ));
        (control_tx, input_rx, resize_rx, outbound_rx, handle)
    }

    async fn next_event(rx: &mut mpsc::Receiver<InputEvent>) -> InputEvent {
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn key_down_message_dispatches_keydown_event() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        // 57416 is 0xE048, Up arrow as `app.js` writes it. On the
        // wire the prefix has to come first, and a u32 serialises
        // little-endian, so the value that must reach the inputs
        // channel is 0x48E0. This test asserted 0xE048 until a
        // browser session found that no arrow key worked at all.
        let payload = br#"{"type":"key","scancode":57416,"down":true}"#.to_vec();
        tx.send(payload).await.expect("send");

        let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        match event {
            InputEvent::KeyDown(sc) => assert_eq!(sc, 0x48E0),
            other => panic!("expected KeyDown(0x48E0), got {:?}", other),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn key_up_message_dispatches_keyup_event() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        // 0x1E is the 'A' base scancode; a release must carry the
        // break bit, so the inputs channel has to see 0x9E. Sending
        // 0x1E is a second *press*, which leaves the guest holding
        // the key and auto-repeating it forever -- the bug this
        // test asserted as correct until a browser session hit it.
        let payload = br#"{"type":"key","scancode":30,"down":false}"#.to_vec();
        tx.send(payload).await.expect("send");

        let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        match event {
            InputEvent::KeyUp(sc) => assert_eq!(sc, 0x9E),
            other => panic!("expected KeyUp(0x9E), got {:?}", other),
        }
    }

    /// Every key the browser can send survives the trip to the wire
    /// in the form the GUI would have sent.
    ///
    /// The two tests above pin one case each. This pins the matrix,
    /// because the web frontend shipped with its own scancode table
    /// and no test compared the two paths -- so a release that
    /// forgot the break bit, and an extended code with its prefix in
    /// the wrong byte, both looked correct to the suite while making
    /// the keyboard unusable in front of a guest.
    ///
    /// The expected values are `make_scancode`'s, which is the GUI
    /// path's encoder. If this test and that function ever disagree,
    /// the two input paths have diverged again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_key_reaches_the_wire_the_way_the_gui_would_send_it() {
        // (logical scancode as app.js sends it, down, expected wire value)
        let cases: [(u32, bool, u32); 6] = [
            // Plain key: press is the base code, release sets 0x80.
            (0x1E, true, 0x1E),
            (0x1E, false, 0x9E),
            // Extended key: prefix must land in the low byte so the
            // u32 serialises as `E0 48`, and the release bit applies
            // to the code, not the prefix.
            (0xE048, true, 0x48E0),
            (0xE048, false, 0xC8E0),
            // Right Ctrl -- an extended modifier, the combination
            // most likely to strand a guest if it is wrong.
            (0xE01D, true, 0x1DE0),
            (0xE01D, false, 0x9DE0),
        ];

        for (logical, down, expected) in cases {
            let mirror = primary_mirror(1920, 1080).await;
            let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);
            let payload =
                format!(r#"{{"type":"key","scancode":{},"down":{}}}"#, logical, down).into_bytes();
            tx.send(payload).await.expect("send");

            let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
                .await
                .expect("timeout")
                .expect("relay should send");

            let got = match event {
                InputEvent::KeyDown(sc) | InputEvent::KeyUp(sc) => sc,
                other => panic!("expected a key event, got {:?}", other),
            };
            assert_eq!(
                got, expected,
                "logical {:#x} down={} should reach the wire as {:#x}, got {:#x}",
                logical, down, expected, got
            );
            assert_eq!(
                got,
                make_scancode(logical, !down),
                "the web path disagrees with make_scancode for {:#x}",
                logical
            );
        }
    }

    /// `denormalise` lands inside the surface for every float a
    /// browser can send, including the ones it should never send.
    ///
    /// The normalised pointer position arrives as JSON from the
    /// browser, so it is whatever the page put there: `serde_json`
    /// accepts a float outside 0..=1, and a tampered or buggy client
    /// can send one. The result indexes the guest's surface, so the
    /// property worth pinning is that the pair is always in range,
    /// whatever float arrives -- which nothing tested.
    ///
    /// NaN is the case that needs stating: `f32::clamp` returns NaN
    /// for a NaN input, the multiply and `round` keep it, and `as
    /// i64` saturates it to 0. So a NaN reads as the top-left pixel
    /// rather than as a panic or a wild index.
    ///
    /// The two clamps are not both load-bearing, and no test can say
    /// otherwise: a mutation check removing the normalised clamp
    /// changed no result here, because the saturating clamp below it
    /// bounds every float the first one would have -- an infinity
    /// through the saturating cast, and the 0 a NaN casts to
    /// included. It is defence in depth rather than dead code, so it
    /// stays; this says why its removal would look free.
    #[test]
    fn denormalise_stays_inside_the_surface_for_any_float() {
        const W: u32 = 1920;
        const H: u32 = 1080;

        let cases: [(f32, f32, u32, u32, &str); 11] = [
            (0.0, 0.0, 0, 0, "the origin"),
            (0.5, 0.5, 960, 540, "the centre"),
            // 1.0 is in range and must still land on a pixel that
            // exists: w * 1.0 is w, one past the last column.
            (1.0, 1.0, W - 1, H - 1, "the far corner"),
            // Out of range: clamped, not wrapped or rejected.
            (1.5, 2.0, W - 1, H - 1, "past the far corner"),
            (-0.5, -1.0, 0, 0, "before the origin"),
            (1e30, -1e30, W - 1, 0, "absurd magnitudes"),
            (f32::INFINITY, f32::INFINITY, W - 1, H - 1, "+inf"),
            (f32::NEG_INFINITY, f32::NEG_INFINITY, 0, 0, "-inf"),
            (f32::NAN, 0.5, 0, 540, "NaN in x only"),
            (0.5, f32::NAN, 960, 0, "NaN in y only"),
            (f32::NAN, f32::NAN, 0, 0, "NaN in both"),
        ];

        for (x_norm, y_norm, want_x, want_y, what) in cases {
            let (x, y) = denormalise(x_norm, y_norm, W, H);
            assert_eq!(
                (x, y),
                (want_x, want_y),
                "{} ({}, {}) should denormalise to ({}, {}), got ({}, {})",
                what,
                x_norm,
                y_norm,
                want_x,
                want_y,
                x,
                y
            );
            assert!(
                x < W && y < H,
                "{} escaped the surface: ({}, {}) is outside {}x{}",
                what,
                x,
                y,
                W,
                H
            );
        }
    }

    /// A degenerate surface does not make `denormalise` panic.
    ///
    /// `w - 1` on a zero-width surface would underflow, which is why
    /// the function uses `saturating_sub`. A zero-sized surface is
    /// not supposed to reach here -- `pointer_move_without_primary_is_dropped`
    /// covers the missing-surface case -- but the arithmetic is the
    /// kind that panics in a release build's debug assertions and
    /// wraps silently otherwise, so it is pinned rather than
    /// reasoned about.
    #[test]
    fn denormalise_survives_a_zero_sized_surface() {
        assert_eq!(denormalise(0.5, 0.5, 0, 0), (0, 0));
        assert_eq!(denormalise(1.0, 1.0, 0, 0), (0, 0));
        assert_eq!(denormalise(1.0, 1.0, 1, 1), (0, 0));
        assert_eq!(denormalise(f32::NAN, f32::NAN, 0, 0), (0, 0));
    }

    /// The browser's lock state has to reach the guest as a
    /// `KEY_MODIFIERS` bitmask, which is how the SPICE server learns
    /// that the viewer's Caps Lock is on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn browser_lock_keys_become_key_modifiers() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        tx.send(br#"{"type":"lock-keys","caps":true,"num":false,"scroll":false}"#.to_vec())
            .await
            .expect("send");

        let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        match event {
            InputEvent::KeyModifiers(modifiers) => assert_eq!(
                modifiers,
                shakenfist_spice_protocol::keyboard_modifiers::CAPS_LOCK,
                "Caps on, Num off: Num must not be asserted for the viewer"
            ),
            other => panic!("expected KeyModifiers, got {:?}", other),
        }
    }

    /// Each lock on its own, and all three together, so that none is
    /// dropped or transposed on the way from the browser's JSON to
    /// the wire bitmask. One lock at a time is the part that matters:
    /// with every flag set, two fields swapped look identical.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_browser_lock_reaches_its_own_bit() {
        use shakenfist_spice_protocol::keyboard_modifiers as km;

        let cases = [
            (
                r#"{"type":"lock-keys","caps":true,"num":false,"scroll":false}"#,
                km::CAPS_LOCK,
            ),
            (
                r#"{"type":"lock-keys","caps":false,"num":true,"scroll":false}"#,
                km::NUM_LOCK,
            ),
            (
                r#"{"type":"lock-keys","caps":false,"num":false,"scroll":true}"#,
                km::SCROLL_LOCK,
            ),
            (
                r#"{"type":"lock-keys","caps":true,"num":true,"scroll":true}"#,
                km::CAPS_LOCK | km::NUM_LOCK | km::SCROLL_LOCK,
            ),
        ];

        for (payload, want) in cases {
            let mirror = primary_mirror(1920, 1080).await;
            let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);
            tx.send(payload.as_bytes().to_vec()).await.expect("send");

            let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
                .await
                .expect("timeout")
                .expect("relay should send");
            match event {
                InputEvent::KeyModifiers(modifiers) => {
                    assert_eq!(modifiers, want, "for {}", payload)
                }
                other => panic!("expected KeyModifiers for {}, got {:?}", payload, other),
            }
        }
    }

    /// A browser reports one wheel notch in whichever unit it
    /// pleases, so each mode has to arrive as about one click.
    #[test]
    fn one_notch_is_about_one_click_in_every_delta_mode() {
        // Chromium/WebKit: a notch is 100 pixels, scrolling down.
        assert_eq!(wheel_clicks(100.0, DOM_DELTA_PIXEL), -1.0);
        // Gecko: a notch is three lines.
        assert_eq!(wheel_clicks(3.0, DOM_DELTA_LINE), -1.0);
        // A page step counts as one, not as a screenful.
        assert_eq!(wheel_clicks(1.0, DOM_DELTA_PAGE), -1.0);
        // Scrolling up is the other sign in every mode.
        assert_eq!(wheel_clicks(-100.0, DOM_DELTA_PIXEL), 1.0);
        assert_eq!(wheel_clicks(-3.0, DOM_DELTA_LINE), 1.0);
    }

    /// An unrecognised `deltaMode` is worth no scroll at all, rather
    /// than being read in some other unit and moving the guest by a
    /// wild amount.
    #[test]
    fn an_unknown_delta_mode_scrolls_nothing() {
        assert_eq!(wheel_clicks(100.0, 3), 0.0);
        assert_eq!(wheel_clicks(100.0, u32::MAX), 0.0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wheel_sends_spice_button_pairs() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        // Place the pointer first: a wheel click is placed at the
        // translator's last position.
        tx.send(br#"{"type":"pointer-move","x_norm":0.5,"y_norm":0.5}"#.to_vec())
            .await
            .expect("send");
        let _ = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout");

        // One Chromium notch downwards.
        tx.send(br#"{"type":"wheel","delta_y":100.0,"mode":0}"#.to_vec())
            .await
            .expect("send");

        let down = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send a press");
        let up = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send a release");
        match (down, up) {
            (
                InputEvent::MouseDown { button, x, y },
                InputEvent::MouseUp {
                    button: release, ..
                },
            ) => {
                assert_eq!(
                    button,
                    shakenfist_spice_protocol::mouse_buttons::DOWN,
                    "a positive deltaY scrolls down, which is SPICE button 5"
                );
                assert_eq!(release, button, "the release must match the press");
                assert_eq!((x, y), (960, 540), "placed at the last pointer position");
            }
            other => panic!("expected a wheel button pair, got {:?}", other),
        }
    }

    /// A trackpad's deltas are each too small to be a click. They
    /// must add up rather than being dropped one sliver at a time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn small_trackpad_deltas_accumulate_into_one_click() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        // Four 25-pixel deltas are one 100-pixel notch. The first
        // three are worth no whole click.
        for _ in 0..4 {
            tx.send(br#"{"type":"wheel","delta_y":25.0,"mode":0}"#.to_vec())
                .await
                .expect("send");
        }

        let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("four quarter-notches should make one click")
            .expect("relay should send");
        assert!(
            matches!(
                event,
                InputEvent::MouseDown {
                    button,
                    ..
                } if button == shakenfist_spice_protocol::mouse_buttons::DOWN
            ),
            "expected one scroll-down press, got {:?}",
            event
        );
    }

    /// Wheel values are parsed from browser JSON, so the relay has to
    /// survive numbers no real wheel produces.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn absurd_wheel_deltas_neither_panic_nor_wedge_the_wheel() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        for payload in [
            br#"{"type":"wheel","delta_y":1e30,"mode":0}"#.to_vec(),
            br#"{"type":"wheel","delta_y":-1e30,"mode":0}"#.to_vec(),
            br#"{"type":"wheel","delta_y":1e30,"mode":1}"#.to_vec(),
        ] {
            tx.send(payload).await.expect("send");
        }
        // Drain whatever those produced; the clamp bounds it.
        while tokio::time::timeout(Duration::from_millis(200), input_rx.recv())
            .await
            .is_ok()
        {}

        // An ordinary notch still works afterwards: the accumulator
        // was not left holding a NaN.
        tx.send(br#"{"type":"wheel","delta_y":-100.0,"mode":0}"#.to_vec())
            .await
            .expect("send");
        let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("the wheel should still work after absurd input")
            .expect("relay should send");
        assert!(
            matches!(
                event,
                InputEvent::MouseDown { button, .. }
                    if button == shakenfist_spice_protocol::mouse_buttons::UP
            ),
            "expected a scroll-up press, got {:?}",
            event
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pointer_move_denormalises_to_centre() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        let payload = br#"{"type":"pointer-move","x_norm":0.5,"y_norm":0.5}"#.to_vec();
        tx.send(payload).await.expect("send");

        let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        match event {
            InputEvent::MouseMove { x, y } => {
                assert_eq!(x, 960);
                assert_eq!(y, 540);
            }
            other => panic!("expected MouseMove, got {:?}", other),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pointer_move_in_server_mode_sends_relative_motion() {
        // A guest with no vdagent leaves the session in server
        // mouse mode, where the SPICE server consumes only
        // relative MOUSE_MOTION and silently ignores absolute
        // MOUSE_POSITION. Sending the absolute form there moves
        // the guest pointer not at all.
        let mirror = primary_mirror(1000, 800).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay_in_mode(mirror, MOUSE_MODE_SERVER);

        // First move establishes the reference point and sends
        // nothing: it has no previous position to measure against, so
        // its delta is zero, and a zero delta would burn an
        // ack-window slot to tell the guest to stay put.
        tx.send(br#"{"type":"pointer-move","x_norm":0.5,"y_norm":0.5}"#.to_vec())
            .await
            .expect("send");

        // Second move is a delta from the first: 0.5 -> 0.6 of
        // 1000 is +100, 0.5 -> 0.25 of 800 is -200.
        tx.send(br#"{"type":"pointer-move","x_norm":0.6,"y_norm":0.25}"#.to_vec())
            .await
            .expect("send");
        match next_event(&mut input_rx).await {
            InputEvent::MouseMotion { dx, dy } => {
                assert_eq!((dx, dy), (100, -200));
            }
            other => panic!("expected MouseMotion, got {:?}", other),
        }
    }

    /// A move that denormalises to the pixel the pointer is already
    /// on tells the guest nothing, and every `MouseMotion` costs a
    /// slot in an ack window that only drains on `MOUSE_MOTION_ACK`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_zero_delta_move_is_not_sent_in_server_mode() {
        let mirror = primary_mirror(1000, 800).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay_in_mode(mirror, MOUSE_MODE_SERVER);

        // Reference point, then two sub-pixel moves that land on it.
        for payload in [
            br#"{"type":"pointer-move","x_norm":0.5,"y_norm":0.5}"#.to_vec(),
            br#"{"type":"pointer-move","x_norm":0.5001,"y_norm":0.5001}"#.to_vec(),
            br#"{"type":"pointer-move","x_norm":0.4999,"y_norm":0.4999}"#.to_vec(),
        ] {
            tx.send(payload).await.expect("send");
        }
        // A real move behind them: it must be the *first* thing that
        // arrives, which is only true if the three above sent nothing.
        tx.send(br#"{"type":"pointer-move","x_norm":0.6,"y_norm":0.5}"#.to_vec())
            .await
            .expect("send");

        match next_event(&mut input_rx).await {
            InputEvent::MouseMotion { dx, dy } => assert_eq!(
                (dx, dy),
                (100, 0),
                "a zero-delta move was forwarded ahead of the real one"
            ),
            other => panic!("expected MouseMotion, got {:?}", other),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_button_position_becomes_the_next_delta_reference() {
        // A click carries coordinates. In server mode a press carries
        // no position on the wire, so a click away from the last move
        // must first tell the guest the pointer moved there. And if
        // the click did not update the reference point, a move after
        // a click-without-move would be measured from wherever the
        // pointer last was.
        let mirror = primary_mirror(1000, 800).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay_in_mode(mirror, MOUSE_MODE_SERVER);

        // Reference point; sends nothing.
        tx.send(br#"{"type":"pointer-move","x_norm":0.4,"y_norm":0.5}"#.to_vec())
            .await
            .expect("send");
        tx.send(
            br#"{"type":"pointer-button","button":1,"down":true,"x_norm":0.5,"y_norm":0.5}"#
                .to_vec(),
        )
        .await
        .expect("send");
        match next_event(&mut input_rx).await {
            InputEvent::MouseMotion { dx, dy } => assert_eq!((dx, dy), (100, 0)),
            other => panic!("expected the catch-up MouseMotion, got {:?}", other),
        }
        assert!(matches!(
            next_event(&mut input_rx).await,
            InputEvent::MouseDown { .. }
        ));

        tx.send(br#"{"type":"pointer-move","x_norm":0.6,"y_norm":0.5}"#.to_vec())
            .await
            .expect("send");
        match next_event(&mut input_rx).await {
            InputEvent::MouseMotion { dx, dy } => assert_eq!((dx, dy), (100, 0)),
            other => panic!("expected MouseMotion, got {:?}", other),
        }
    }

    /// The guest ignores a repeated absolute position, so it is not
    /// sent in client mode either.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_repeated_position_is_not_sent_in_client_mode() {
        let mirror = primary_mirror(1000, 800).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        for payload in [
            br#"{"type":"pointer-move","x_norm":0.5,"y_norm":0.5}"#.to_vec(),
            br#"{"type":"pointer-move","x_norm":0.5001,"y_norm":0.5001}"#.to_vec(),
            br#"{"type":"pointer-move","x_norm":0.6,"y_norm":0.5}"#.to_vec(),
        ] {
            tx.send(payload).await.expect("send");
        }

        match next_event(&mut input_rx).await {
            InputEvent::MouseMove { x, y } => assert_eq!((x, y), (500, 400)),
            other => panic!("expected MouseMove, got {:?}", other),
        }
        // The second move landed on the same pixel: the next thing to
        // arrive must be the third.
        match next_event(&mut input_rx).await {
            InputEvent::MouseMove { x, y } => assert_eq!(
                (x, y),
                (600, 400),
                "a repeated position was forwarded ahead of the real move"
            ),
            other => panic!("expected MouseMove, got {:?}", other),
        }
    }

    /// Read the next browser-bound message, which must be a mouse mode.
    async fn next_mouse_mode(outbound: &mut mpsc::Receiver<Vec<u8>>) -> serde_json::Value {
        let payload = tokio::time::timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("the tracker did not tell the browser within 1s")
            .expect("outbound queue closed");
        let v: serde_json::Value = serde_json::from_slice(&payload).expect("JSON");
        assert_eq!(v["type"], "mouse-mode");
        v["mode"].clone()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mouse_mode_tracker_tells_the_browser_about_a_change() {
        let (mode_tx, mode_rx) = watch::channel(MOUSE_MODE_CLIENT);
        let (outbound_tx, mut outbound) = crate::web::control::control_queue();
        let handle = tokio::spawn(run_mouse_mode_tracker(mode_rx, outbound_tx));

        // A change is pushed to any browser already connected — the
        // hello only covers a browser that arrives later.
        mode_tx.send_replace(MOUSE_MODE_SERVER);
        assert_eq!(next_mouse_mode(&mut outbound).await, MOUSE_MODE_SERVER);

        // The session ending drops the sender, and the tracker with it.
        drop(mode_tx);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("the tracker should exit when the session's state is dropped")
            .expect("tracker task panicked");
    }

    /// The defect the tracker used to have. It read the session's
    /// event bus, a `broadcast` channel of 1024 slots, and a burst
    /// that overran it skipped whatever mode change was inside: the
    /// tracker could only warn that the mode "may be stale". The
    /// watch it reads now coalesces a burst into its last value.
    #[tokio::test]
    async fn mouse_mode_tracker_delivers_the_last_of_a_burst() {
        let (mode_tx, mode_rx) = watch::channel(MOUSE_MODE_CLIENT);
        let (outbound_tx, mut outbound) = crate::web::control::control_queue();
        let _handle = tokio::spawn(run_mouse_mode_tracker(mode_rx, outbound_tx));

        // No await in here, so on this single-threaded runtime the
        // tracker cannot run until the whole burst has been published —
        // more changes than the old bus could have held.
        for _ in 0..2048 {
            mode_tx.send_replace(MOUSE_MODE_SERVER);
            mode_tx.send_replace(MOUSE_MODE_CLIENT);
        }
        mode_tx.send_replace(MOUSE_MODE_SERVER);

        assert_eq!(next_mouse_mode(&mut outbound).await, MOUSE_MODE_SERVER);
        // One message for the whole burst, not a backlog.
        tokio::task::yield_now().await;
        assert!(
            outbound.try_recv().is_err(),
            "the burst should have been coalesced into one message"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pointer_button_down_dispatches_mousedown() {
        let mirror = primary_mirror(1000, 800).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        // SPICE bitmask: 1=LEFT.
        let payload =
            br#"{"type":"pointer-button","button":1,"down":true,"x_norm":0.25,"y_norm":0.5}"#
                .to_vec();
        tx.send(payload).await.expect("send");

        let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        match event {
            InputEvent::MouseDown { button, x, y } => {
                assert_eq!(button, 1);
                assert_eq!(x, 250);
                assert_eq!(y, 400);
            }
            other => panic!("expected MouseDown, got {:?}", other),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn viewport_message_dispatches_to_resize_tx() {
        let mirror = primary_mirror(640, 480).await;
        let (tx, _input_rx, mut resize_rx, _h) = spawn_relay(mirror);

        let payload = br#"{"type":"viewport","width":1920,"height":1080}"#.to_vec();
        tx.send(payload).await.expect("send");

        let dims = tokio::time::timeout(Duration::from_secs(1), resize_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        assert_eq!(
            dims,
            shakenfist_spice_renderer::DisplaySize::Requested(1920, 1080)
        );
    }

    /// The browser reports `Math.round()` of a CSS size, so an odd
    /// viewport is ordinary rather than exotic. Nothing downstream
    /// rounds — vdagent asks the guest for exactly this, and the
    /// H.264 encoder cannot code an odd surface — so it has to
    /// happen here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_odd_viewport_is_rounded_before_the_guest_sees_it() {
        let mirror = primary_mirror(640, 480).await;
        let (tx, _input_rx, mut resize_rx, _h) = spawn_relay(mirror);

        let payload = br#"{"type":"viewport","width":1367,"height":769}"#.to_vec();
        tx.send(payload).await.expect("send");

        let dims = tokio::time::timeout(Duration::from_secs(1), resize_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        assert_eq!(
            dims,
            shakenfist_spice_renderer::DisplaySize::Requested(1366, 768)
        );
    }

    /// A viewport that rounds to zero would ask the guest for a mode
    /// it cannot set and the encoder for a size it rejects.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_degenerate_viewport_is_dropped() {
        let mirror = primary_mirror(640, 480).await;
        let (tx, _input_rx, mut resize_rx, _h) = spawn_relay(mirror);

        tx.send(br#"{"type":"viewport","width":1,"height":768}"#.to_vec())
            .await
            .expect("send");
        // A good message behind it proves the relay kept running.
        tx.send(br#"{"type":"viewport","width":800,"height":600}"#.to_vec())
            .await
            .expect("send");

        let dims = tokio::time::timeout(Duration::from_secs(1), resize_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        assert_eq!(
            dims,
            shakenfist_spice_renderer::DisplaySize::Requested(800, 600),
            "the degenerate viewport was forwarded"
        );
    }

    /// `hello` is what the browser sends once its datachannel is
    /// open, and the relay answers it with the current mouse mode.
    ///
    /// This is the only moment the mode can be delivered. The SPICE
    /// server announces it at session-init, seconds before any browser
    /// exists; the tracker re-broadcasts only on a change, which a
    /// healthy session never has; and `send_control` silently discards
    /// anything written before SCTP opened the channel. The browser is
    /// the only party that knows its channel is open, so it asks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hello_is_answered_with_the_current_mouse_mode() {
        let mirror = primary_mirror(640, 480).await;
        let (_mode_tx, mode) = watch::channel(MOUSE_MODE_SERVER);
        let (tx, _input_rx, _resize_rx, mut outbound, _h) =
            spawn_relay_watching_outbound(mirror, mode);

        tx.send(br#"{"type":"hello"}"#.to_vec())
            .await
            .expect("send");

        let payload = tokio::time::timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("no reply to hello within 1s")
            .expect("outbound queue closed");
        let v: serde_json::Value = serde_json::from_slice(&payload).expect("reply is JSON");
        assert_eq!(v["type"], "mouse-mode");
        assert_eq!(
            v["mode"], MOUSE_MODE_SERVER,
            "browser was told the wrong mode: {}",
            v
        );
    }

    /// A viewer whose offer carried no H.264 is told so, in the one
    /// window where telling it is possible.
    ///
    /// The server-side half of issue #289. Negotiation settles inside
    /// `accept_offer`, seconds before SCTP opens this channel, and
    /// `send_control` drops anything written before it opens — so the
    /// fact has to wait for the browser's hello exactly as the mouse
    /// mode does. The mouse mode still comes first: this is an extra
    /// message, not a replacement.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hello_is_answered_with_the_no_video_notice() {
        let mirror = primary_mirror(640, 480).await;
        let (_mode_tx, mode) = watch::channel(MOUSE_MODE_CLIENT);
        let (control_tx, control_rx) = mpsc::channel::<Vec<u8>>(16);
        let (input_tx, _input_rx) = mpsc::channel::<InputEvent>(16);
        let (resize_tx, _resize_rx) = mpsc::channel::<shakenfist_spice_renderer::DisplaySize>(4);
        let (outbound_tx, mut outbound) = crate::web::control::control_queue();
        let _h = tokio::spawn(run_input_relay(
            control_rx,
            input_tx,
            resize_tx,
            mirror,
            mode,
            outbound_tx,
            true,
        ));

        control_tx
            .send(br#"{"type":"hello"}"#.to_vec())
            .await
            .expect("send");

        let mut types = Vec::new();
        for _ in 0..2 {
            let payload = tokio::time::timeout(Duration::from_secs(1), outbound.recv())
                .await
                .expect("no reply to hello within 1s")
                .expect("outbound queue closed");
            let v: serde_json::Value = serde_json::from_slice(&payload).expect("reply is JSON");
            types.push(v["type"].as_str().expect("type is a string").to_owned());
        }
        assert_eq!(
            types,
            vec!["mouse-mode", "no-video-codec"],
            "hello should be answered with the mouse mode and then the no-video notice"
        );
    }

    /// A viewer that *did* negotiate video hears nothing about it.
    ///
    /// The guard on the test above. A notice that fired on every
    /// session would be worse than no notice at all: it would tell
    /// every working viewer that its video is broken, and the panel
    /// sits over the picture.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_working_viewer_is_told_nothing_about_video() {
        let mirror = primary_mirror(640, 480).await;
        let (_mode_tx, mode) = watch::channel(MOUSE_MODE_CLIENT);
        let (tx, _input_rx, _resize_rx, mut outbound, _h) =
            spawn_relay_watching_outbound(mirror, mode);

        tx.send(br#"{"type":"hello"}"#.to_vec())
            .await
            .expect("send");

        let payload = tokio::time::timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("no reply to hello within 1s")
            .expect("outbound queue closed");
        let v: serde_json::Value = serde_json::from_slice(&payload).expect("reply is JSON");
        assert_eq!(v["type"], "mouse-mode");

        // Nothing else should follow. A short wait rather than an
        // immediate `try_recv`: the notice, if it were sent, would be
        // queued from the same handler a moment later.
        let extra = tokio::time::timeout(Duration::from_millis(250), outbound.recv()).await;
        assert!(
            extra.is_err(),
            "a viewer with working video was sent an unexpected message: {:?}",
            extra.ok().flatten().map(String::from_utf8)
        );
    }

    /// Nothing but `hello` provokes a reply — an input message must
    /// not put traffic on the control channel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_input_produces_no_outbound_traffic() {
        let mirror = primary_mirror(640, 480).await;
        let (_mode_tx, mode) = watch::channel(MOUSE_MODE_CLIENT);
        let (tx, mut input_rx, _resize_rx, mut outbound, _h) =
            spawn_relay_watching_outbound(mirror, mode);

        tx.send(br#"{"type":"key","scancode":1,"down":true}"#.to_vec())
            .await
            .expect("send");
        // Wait for the input to land, so "nothing outbound" is a real
        // observation rather than a race with a relay that has not
        // processed the message yet.
        assert!(matches!(
            next_event(&mut input_rx).await,
            InputEvent::KeyDown(1)
        ));
        assert!(
            outbound.try_recv().is_err(),
            "a key event put a message on the control channel"
        );
    }

    /// The relay reads the mode cell on every pointer event rather
    /// than caching it at spawn, so a mode change part-way through a
    /// session — a guest rebooting into vdagent, say — takes effect
    /// on the next move without restarting the relay.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_mid_session_mode_change_switches_the_pointer_message() {
        let mirror = primary_mirror(1000, 1000).await;
        let (mode_tx, mode) = watch::channel(MOUSE_MODE_CLIENT);
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay_sharing_mode(mirror, mode);

        tx.send(br#"{"type":"pointer-move","x_norm":0.5,"y_norm":0.5}"#.to_vec())
            .await
            .expect("send");
        match next_event(&mut input_rx).await {
            InputEvent::MouseMove { x, y } => assert_eq!((x, y), (500, 500)),
            other => panic!("expected MouseMove in client mode, got {:?}", other),
        }

        mode_tx.send_replace(MOUSE_MODE_SERVER);

        tx.send(br#"{"type":"pointer-move","x_norm":0.6,"y_norm":0.5}"#.to_vec())
            .await
            .expect("send");
        match next_event(&mut input_rx).await {
            InputEvent::MouseMotion { dx, dy } => assert_eq!((dx, dy), (100, 0)),
            other => panic!(
                "expected MouseMotion after the mode change, got {:?}",
                other
            ),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_json_is_skipped_then_relay_keeps_running() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        tx.send(b"not json".to_vec()).await.expect("send");
        // A well-formed message after the bad one should still
        // be delivered.
        tx.send(br#"{"type":"key","scancode":1,"down":true}"#.to_vec())
            .await
            .expect("send");

        let event = tokio::time::timeout(Duration::from_secs(1), input_rx.recv())
            .await
            .expect("timeout")
            .expect("relay should send");
        match event {
            InputEvent::KeyDown(sc) => assert_eq!(sc, 1),
            other => panic!("expected KeyDown(1), got {:?}", other),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pointer_move_without_primary_is_dropped() {
        // Empty mirror: no primary surface yet.
        let mirror = Arc::new(Mutex::new(SurfaceMirror::new()));
        let (tx, mut input_rx, _resize_rx, _h) = spawn_relay(mirror);

        tx.send(br#"{"type":"pointer-move","x_norm":0.5,"y_norm":0.5}"#.to_vec())
            .await
            .expect("send");
        // Expect timeout: nothing should arrive.
        let r = tokio::time::timeout(Duration::from_millis(200), input_rx.recv()).await;
        assert!(r.is_err(), "pointer-move should be dropped when no primary");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn relay_exits_when_control_tx_dropped() {
        let mirror = primary_mirror(1920, 1080).await;
        let (tx, _input_rx, _resize_rx, handle) = spawn_relay(mirror);
        drop(tx);
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("relay did not exit within 1 s")
            .expect("relay task panicked");
    }
}
