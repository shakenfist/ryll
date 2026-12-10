//! Pointer translator: turns frontend pointer positions into the
//! [`InputEvent`]s the inputs channel sends.
//!
//! Which pointer message a SPICE server acts on depends on the
//! negotiated mouse mode, and it discards the wrong one without
//! saying anything. Client mode means the guest has a vdagent and
//! therefore an absolute pointing device, so `MOUSE_POSITION` lands.
//! Server mode means it does not, and only relative `MOUSE_MOTION` is
//! consumed: absolute positions sent to a server-mode session move
//! nothing at all, which presents as a dead pointer rather than as an
//! error.
//!
//! [`PointerTranslator`] holds only the last position sent and takes
//! the mouse mode as an argument on every call, so a frontend that
//! reads the mode from a field and one that reads it from a `watch`
//! can both use it, and a mode change part-way through a session
//! takes effect on the next call. Coordinates are surface pixels.

use shakenfist_spice_protocol::{mouse_buttons, MOUSE_MODE_SERVER};

use crate::channels::InputEvent;

/// Derives absolute positions or relative deltas from successive
/// pointer positions, and places button and wheel events.
#[derive(Debug, Default)]
pub struct PointerTranslator {
    last_pos: Option<(u32, u32)>,
}

impl PointerTranslator {
    /// A translator with no position yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget the last position, as on a reconnect: the next server
    /// mode move is then a fresh reference point rather than a jump
    /// from wherever the pointer was in the previous session.
    pub fn reset(&mut self) {
        self.last_pos = None;
    }

    /// The last position sent or recorded, if any.
    pub fn last_pos(&self) -> Option<(u32, u32)> {
        self.last_pos
    }

    /// The event for a pointer move to `(x, y)`, or `None` when there
    /// is nothing to tell the guest.
    ///
    /// A move to the last position sends nothing in either mode. In
    /// server mode that matters: every `MOUSE_MOTION` takes a slot in
    /// the ack window, which only drains on `MOUSE_MOTION_ACK`, and
    /// frontends report sub-pixel movement that lands on the same
    /// pixel, so zero deltas would be a steady trickle rather than a
    /// rarity. In client mode the guest ignores a repeated position
    /// anyway.
    pub fn motion(&mut self, mouse_mode: u32, x: u32, y: u32) -> Option<InputEvent> {
        let prev = self.last_pos.replace((x, y));
        if prev == Some((x, y)) {
            return None;
        }
        if mouse_mode == MOUSE_MODE_SERVER {
            // The first move after a reset has no reference point.
            // Treat it as a zero delta, and so send nothing, rather
            // than as a jump from the origin.
            let (prev_x, prev_y) = prev?;
            Some(InputEvent::MouseMotion {
                dx: x as i32 - prev_x as i32,
                dy: y as i32 - prev_y as i32,
            })
        } else {
            Some(InputEvent::MouseMove { x, y })
        }
    }

    /// The events for a press (`down`) or release of the SPICE button
    /// mask `button`: at most a catch-up motion, then the button
    /// event.
    ///
    /// `pos` is the button's own position for a frontend whose button
    /// events carry one, and `None` to place it at the last position.
    /// A position is recorded as the new reference point, so a move
    /// after a click-without-move is not measured from a stale one.
    ///
    /// In server mode, a position that differs from the last one is
    /// first sent as the `MouseMotion` delta to it, because
    /// `MOUSE_PRESS` and `MOUSE_RELEASE` carry no position and the
    /// movement would otherwise be lost. Client mode needs no extra
    /// event: the inputs channel sends `MOUSE_POSITION` before every
    /// press and release, as spice-gtk does.
    pub fn button(
        &mut self,
        mouse_mode: u32,
        button: u32,
        down: bool,
        pos: Option<(u32, u32)>,
    ) -> Vec<InputEvent> {
        let mut events = Vec::with_capacity(2);
        let (x, y) = match pos {
            Some((x, y)) => {
                if mouse_mode == MOUSE_MODE_SERVER {
                    if let Some(motion) = self.motion(mouse_mode, x, y) {
                        events.push(motion);
                    }
                } else {
                    self.last_pos = Some((x, y));
                }
                (x, y)
            }
            None => self.last_pos.unwrap_or((0, 0)),
        };
        events.push(if down {
            InputEvent::MouseDown { button, x, y }
        } else {
            InputEvent::MouseUp { button, x, y }
        });
        events
    }

    /// Turn signed wheel `clicks` (positive is up) into button 4 or 5
    /// press-release pairs at the last position, one pair per click.
    pub fn wheel(&self, clicks: i32) -> Vec<InputEvent> {
        let button = if clicks > 0 {
            mouse_buttons::UP
        } else {
            mouse_buttons::DOWN
        };
        let (x, y) = self.last_pos.unwrap_or((0, 0));
        (0..clicks.unsigned_abs())
            .flat_map(|_| {
                [
                    InputEvent::MouseDown { button, x, y },
                    InputEvent::MouseUp { button, x, y },
                ]
            })
            .collect()
    }
}

/// Most wheel clicks one frame or one browser event may send. A
/// free-spinning wheel or a page-sized step would otherwise send a
/// burst big enough to fill the input channel; the excess is dropped,
/// not carried, so letting go of a spun wheel does not keep scrolling
/// the guest.
pub const MAX_WHEEL_CLICKS_PER_FRAME: i32 = 10;

/// Largest single delta, in clicks, that one call may contribute.
/// Four frames' worth of the clamp: enough that no real gesture
/// reaches it, small enough that no number of such deltas can sum to
/// an infinity.
const CLICK_INPUT_LIMIT: f32 = (MAX_WHEEL_CLICKS_PER_FRAME * 4) as f32;

/// Accumulates fractional wheel movement and hands out whole SPICE
/// wheel clicks.
///
/// SPICE has only up and down wheel buttons, so a frontend sends one
/// press and release per notch ([`PointerTranslator::wheel`]) and has
/// to decide how many notches an input gesture is worth. A mouse
/// wheel reports whole notches; a trackpad or a smooth-scrolling
/// browser reports many small deltas that individually round to
/// nothing. Both are summed here in clicks, whole clicks are taken,
/// and the fraction stays for the next call — so a slow trackpad drag
/// eventually scrolls instead of being discarded a sliver at a time.
///
/// The unit is the click, which is what makes this frontend-agnostic:
/// each frontend converts its own scroll unit (egui points and lines,
/// a browser's `WheelEvent.deltaMode`) to clicks before adding it.
/// Positive is up, matching [`PointerTranslator::wheel`].
#[derive(Debug, Default)]
pub struct WheelAccumulator {
    /// Scroll not yet handed out, in clicks. Positive is up.
    clicks: f32,
}

impl WheelAccumulator {
    /// An accumulator with nothing pending.
    pub fn new() -> Self {
        Self::default()
    }

    /// Begin a fresh gesture, discarding any pending fraction, so the
    /// tail of the last trackpad swipe cannot tip this one over into
    /// an extra click.
    pub fn start_gesture(&mut self) {
        self.clicks = 0.0;
    }

    /// Add scroll, in clicks.
    ///
    /// A non-finite delta is ignored and a huge one is clamped before
    /// it is added, rather than being allowed to poison the pending
    /// fraction: in web mode these values are parsed from a browser's
    /// JSON, so `NaN` and `1e30` are reachable from outside. Without
    /// the clamp two such deltas sum to an infinity, whose fraction
    /// is `NaN`, and every later click is swallowed for the life of
    /// the session.
    pub fn add_clicks(&mut self, clicks: f32) {
        if clicks.is_finite() {
            self.clicks += clicks.clamp(-CLICK_INPUT_LIMIT, CLICK_INPUT_LIMIT);
        }
    }

    /// Take the whole clicks accumulated so far, keeping the
    /// fraction for the next call. Positive is up. Clamped to
    /// [`MAX_WHEEL_CLICKS_PER_FRAME`], and the excess beyond the
    /// clamp is dropped rather than carried.
    pub fn take_clicks(&mut self) -> i32 {
        let whole = self.clicks.trunc();
        self.clicks -= whole;
        (whole as i32).clamp(-MAX_WHEEL_CLICKS_PER_FRAME, MAX_WHEEL_CLICKS_PER_FRAME)
    }

    /// Forget scroll not yet handed out, e.g. when the pointer leaves
    /// the surface.
    pub fn reset(&mut self) {
        self.clicks = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shakenfist_spice_protocol::MOUSE_MODE_CLIENT;

    const SERVER: u32 = MOUSE_MODE_SERVER;
    const CLIENT: u32 = MOUSE_MODE_CLIENT;

    #[test]
    fn client_mode_sends_absolute_positions() {
        let mut p = PointerTranslator::new();
        assert!(matches!(
            p.motion(CLIENT, 10, 20),
            Some(InputEvent::MouseMove { x: 10, y: 20 })
        ));
        assert!(matches!(
            p.motion(CLIENT, 15, 5),
            Some(InputEvent::MouseMove { x: 15, y: 5 })
        ));
        assert_eq!(p.last_pos(), Some((15, 5)));
    }

    #[test]
    fn a_repeated_position_sends_nothing_in_client_mode() {
        let mut p = PointerTranslator::new();
        assert!(p.motion(CLIENT, 10, 20).is_some());
        assert!(p.motion(CLIENT, 10, 20).is_none());
    }

    #[test]
    fn a_repeated_position_sends_nothing_in_server_mode() {
        let mut p = PointerTranslator::new();
        p.motion(SERVER, 10, 20);
        assert!(p.motion(SERVER, 12, 20).is_some());
        assert!(p.motion(SERVER, 12, 20).is_none());
    }

    #[test]
    fn the_first_server_mode_move_sends_nothing() {
        let mut p = PointerTranslator::new();
        assert!(p.motion(SERVER, 100, 200).is_none());
        assert_eq!(p.last_pos(), Some((100, 200)));
    }

    #[test]
    fn server_mode_sends_deltas_from_the_last_position() {
        let mut p = PointerTranslator::new();
        p.motion(SERVER, 100, 200);
        assert!(matches!(
            p.motion(SERVER, 150, 180),
            Some(InputEvent::MouseMotion { dx: 50, dy: -20 })
        ));
        assert!(matches!(
            p.motion(SERVER, 140, 190),
            Some(InputEvent::MouseMotion { dx: -10, dy: 10 })
        ));
    }

    #[test]
    fn a_mode_change_keeps_the_reference_point() {
        let mut p = PointerTranslator::new();
        p.motion(CLIENT, 500, 500);
        assert!(matches!(
            p.motion(SERVER, 600, 500),
            Some(InputEvent::MouseMotion { dx: 100, dy: 0 })
        ));
    }

    #[test]
    fn a_server_mode_button_elsewhere_is_preceded_by_the_delta_to_it() {
        let mut p = PointerTranslator::new();
        p.motion(SERVER, 100, 100);
        let events = p.button(SERVER, mouse_buttons::LEFT, true, Some((130, 90)));
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            InputEvent::MouseMotion { dx: 30, dy: -10 }
        ));
        assert!(matches!(
            events[1],
            InputEvent::MouseDown {
                button: mouse_buttons::LEFT,
                x: 130,
                y: 90
            }
        ));
        assert_eq!(p.last_pos(), Some((130, 90)));
    }

    #[test]
    fn a_server_mode_button_in_place_sends_only_the_button() {
        let mut p = PointerTranslator::new();
        p.motion(SERVER, 100, 100);
        let events = p.button(SERVER, mouse_buttons::LEFT, false, Some((100, 100)));
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            InputEvent::MouseUp {
                button: mouse_buttons::LEFT,
                x: 100,
                y: 100
            }
        ));
    }

    #[test]
    fn a_server_mode_button_before_any_move_sends_only_the_button() {
        let mut p = PointerTranslator::new();
        let events = p.button(SERVER, mouse_buttons::LEFT, true, Some((40, 50)));
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            InputEvent::MouseDown { x: 40, y: 50, .. }
        ));
        assert_eq!(p.last_pos(), Some((40, 50)));
    }

    #[test]
    fn a_client_mode_button_elsewhere_has_no_catch_up() {
        let mut p = PointerTranslator::new();
        p.motion(CLIENT, 100, 100);
        let events = p.button(CLIENT, mouse_buttons::RIGHT, true, Some((130, 90)));
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            InputEvent::MouseDown {
                button: mouse_buttons::RIGHT,
                x: 130,
                y: 90
            }
        ));
        // Recorded all the same, so a later move is measured from it.
        assert_eq!(p.last_pos(), Some((130, 90)));
        assert!(p.motion(CLIENT, 130, 90).is_none());
    }

    #[test]
    fn a_button_without_a_position_uses_the_last_one() {
        let mut p = PointerTranslator::new();
        p.motion(SERVER, 70, 80);
        let events = p.button(SERVER, mouse_buttons::MIDDLE, true, None);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            events[0],
            InputEvent::MouseDown {
                button: mouse_buttons::MIDDLE,
                x: 70,
                y: 80
            }
        ));
    }

    #[test]
    fn a_button_without_any_position_lands_at_the_origin() {
        let mut p = PointerTranslator::new();
        let events = p.button(CLIENT, mouse_buttons::LEFT, false, None);
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], InputEvent::MouseUp { x: 0, y: 0, .. }));
        assert_eq!(p.last_pos(), None);
    }

    #[test]
    fn wheel_up_sends_button_four_pairs_at_the_last_position() {
        let mut p = PointerTranslator::new();
        p.motion(CLIENT, 5, 6);
        let events = p.wheel(2);
        assert_eq!(events.len(), 4);
        for pair in events.chunks(2) {
            assert!(matches!(
                pair[0],
                InputEvent::MouseDown {
                    button: mouse_buttons::UP,
                    x: 5,
                    y: 6
                }
            ));
            assert!(matches!(
                pair[1],
                InputEvent::MouseUp {
                    button: mouse_buttons::UP,
                    x: 5,
                    y: 6
                }
            ));
        }
    }

    #[test]
    fn wheel_down_sends_button_five_pairs() {
        let p = PointerTranslator::new();
        let events = p.wheel(-1);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            InputEvent::MouseDown {
                button: mouse_buttons::DOWN,
                ..
            }
        ));
        assert!(matches!(
            events[1],
            InputEvent::MouseUp {
                button: mouse_buttons::DOWN,
                ..
            }
        ));
    }

    #[test]
    fn no_wheel_clicks_send_nothing() {
        assert!(PointerTranslator::new().wheel(0).is_empty());
    }

    #[test]
    fn reset_forgets_the_reference_point() {
        let mut p = PointerTranslator::new();
        p.motion(SERVER, 100, 100);
        p.reset();
        assert_eq!(p.last_pos(), None);
        // A fresh first move, not a delta from before the reset.
        assert!(p.motion(SERVER, 300, 300).is_none());
    }

    /// Whole clicks come straight out, and the sign is preserved.
    #[test]
    fn whole_clicks_pass_through() {
        let mut acc = WheelAccumulator::new();
        acc.add_clicks(3.0);
        assert_eq!(acc.take_clicks(), 3);
        acc.add_clicks(-2.0);
        assert_eq!(acc.take_clicks(), -2);
    }

    /// The point of the accumulator: deltas smaller than a click are
    /// kept until they make one, instead of each rounding to nothing.
    #[test]
    fn fractions_accumulate_and_the_remainder_carries() {
        let mut acc = WheelAccumulator::new();
        for _ in 0..3 {
            acc.add_clicks(0.3);
            assert_eq!(acc.take_clicks(), 0, "0.3 of a click is not a click yet");
        }
        acc.add_clicks(0.3);
        assert_eq!(acc.take_clicks(), 1, "1.2 of a click is one click");
        // The 0.2 left over is still there.
        acc.add_clicks(0.8);
        assert_eq!(acc.take_clicks(), 1, "the carried 0.2 completes this one");
    }

    /// A burst is clamped, and the excess beyond the clamp is dropped
    /// rather than dribbling out over later calls.
    #[test]
    fn a_burst_is_clamped_and_the_excess_is_not_carried() {
        let mut acc = WheelAccumulator::new();
        acc.add_clicks(500.0);
        assert_eq!(acc.take_clicks(), MAX_WHEEL_CLICKS_PER_FRAME);
        assert_eq!(acc.take_clicks(), 0, "the excess must not keep scrolling");
    }

    /// A new gesture starts from zero, so the tail of the last
    /// trackpad swipe cannot tip this one into an extra click.
    #[test]
    fn starting_a_gesture_drops_the_pending_fraction() {
        let mut acc = WheelAccumulator::new();
        acc.add_clicks(0.9);
        assert_eq!(acc.take_clicks(), 0);
        acc.start_gesture();
        acc.add_clicks(0.2);
        assert_eq!(acc.take_clicks(), 0, "0.9 + 0.2 must not become a click");
    }

    #[test]
    fn reset_forgets_the_pending_fraction() {
        let mut acc = WheelAccumulator::new();
        acc.add_clicks(0.9);
        acc.reset();
        acc.add_clicks(0.2);
        assert_eq!(acc.take_clicks(), 0);
    }

    /// In web mode these deltas are parsed from a browser's JSON, so
    /// NaN and absurd magnitudes are reachable from outside. A single
    /// one must not wedge the wheel for the rest of the session.
    #[test]
    fn non_finite_and_absurd_deltas_do_not_wedge_the_accumulator() {
        let mut acc = WheelAccumulator::new();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            acc.add_clicks(bad);
            assert_eq!(acc.take_clicks(), 0, "{} should contribute nothing", bad);
        }
        // Two enormous deltas would sum to an infinity without the
        // input clamp, leaving a NaN fraction behind.
        acc.add_clicks(f32::MAX);
        acc.add_clicks(f32::MAX);
        let _ = acc.take_clicks();
        acc.add_clicks(1.0);
        assert_eq!(acc.take_clicks(), 1, "an ordinary click must still work");
    }
}
