//! Keeping the host pointer inside the window in server mouse mode.
//!
//! In server (relative) mouse mode the guest has no absolute pointing
//! device, so ryll sends deltas derived from where the host pointer
//! moved inside the window, and the guest applies its own pointer
//! acceleration to them. The two cursors therefore drift apart, and
//! once the host cursor reaches the window edge it stops producing
//! deltas in that direction while the guest cursor is still short of
//! the target: parts of the guest display cannot be reached at all
//! (#592). Measured against a `debian-xfce:13` guest with server mode
//! forced, a closed pointer path moved the guest cursor about 50 px
//! left per lap.
//!
//! spice-gtk's answer, which this follows, is to grab the pointer
//! while it is over the surface, hide the host cursor so there is only
//! one to watch, and warp it back to the middle before it can reach an
//! edge. The warp is the part that actually fixes the drift: the
//! pointer is kept away from the edges, so deltas keep flowing in
//! every direction however far the two cursors have diverged. The grab
//! stops the pointer leaving the window between warps, and is
//! best-effort -- `Confined` is not supported on every platform, and
//! egui logs and ignores a grab the platform refuses, which is why
//! nothing here depends on it.
//!
//! The warp is not optional, so where the platform cannot do it -- a
//! native Wayland session -- the pointer is not grabbed at all; see
//! [`can_warp`].
//!
//! Client mode is untouched. There the guest has a vdagent and ryll
//! sends absolute positions, which cannot drift.

use eframe::egui;
use raw_window_handle::RawWindowHandle;
use shakenfist_spice_renderer::PointerTranslator;

/// How close to the surface edge, in egui points, the pointer may get
/// before it is warped back to the centre.
///
/// Wide enough that a fast flick cannot cross it between two passes at
/// any sane frame rate, and narrow enough to leave the pointer a large
/// free area in the middle, so warps are occasional rather than
/// constant.
const EDGE_MARGIN: f32 = 64.0;

/// How the Ctrl+Alt hold is going.
///
/// The chord fires on the hold's *release*, not while it is down, and
/// only if nothing else was pressed during it. Checking the modifiers
/// each pass instead would fire on the way into every Ctrl+Alt chord:
/// Ctrl+Alt+V is ryll's own paste-as-keystrokes, so holding the
/// modifiers on the way to a paste would hand the pointer back every
/// time. This is also what spice-gtk does, and why.
#[derive(Debug, Default, PartialEq, Eq)]
enum Chord {
    /// Ctrl+Alt are not both down.
    #[default]
    Idle,

    /// Both are down and nothing else has been pressed, so letting go
    /// means the pointer back.
    Clean,

    /// Both are down, but something else was pressed during the hold,
    /// so this is a chord of its own -- a ryll shortcut or the guest's
    /// -- and letting go means nothing.
    Dirty,
}

/// Whether `key` is a modifier in its own right.
///
/// egui emits `Event::Key` presses for the modifier keys themselves,
/// so without this every Ctrl+Alt hold would be dirty from the moment
/// it began and the chord would never fire at all.
fn is_modifier(key: egui::Key) -> bool {
    matches!(
        key,
        egui::Key::ShiftLeft
            | egui::Key::ShiftRight
            | egui::Key::ControlLeft
            | egui::Key::ControlRight
            | egui::Key::AltLeft
            | egui::Key::AltRight
            | egui::Key::SuperLeft
            | egui::Key::SuperRight
    )
}

/// Whether anything was pressed this pass that makes a Ctrl+Alt hold
/// into a chord of its own rather than a request for the pointer.
///
/// Shift counts: Ctrl+Alt+Shift is somebody else's chord, and treating
/// it as ending the hold rather than dirtying it would fire the
/// release the moment Shift went down.
pub(in crate::app) fn hold_dirtied(input: &egui::InputState) -> bool {
    input.modifiers.shift
        || input.events.iter().any(|event| {
            matches!(event, egui::Event::Key { key, pressed: true, .. } if !is_modifier(*key))
        })
}

/// Whether the windowing system behind `handle` lets ryll move the
/// pointer, which the grab depends on.
///
/// Native Wayland does not: winit warps the pointer there only while
/// it is locked, not merely confined. A refused warp leaves the pointer
/// inside the margin, where `after_motion` drops its reference on every
/// pass, so the outer `EDGE_MARGIN` of the surface would send the guest
/// no motion at all -- the drift stays, and the pointer is hidden and
/// trapped as well. Not grabbing there is strictly better; a locked
/// pointer and raw motion would fix Wayland properly (ryll#905).
/// XWayland is X11 as far as ryll can see, and warps.
///
/// A window with no handle to ask is assumed to warp: Wayland is the
/// only platform known not to.
pub(in crate::app) fn can_warp(handle: Option<RawWindowHandle>) -> bool {
    !matches!(handle, Some(RawWindowHandle::Wayland(_)))
}

/// The pointer grab's state across passes.
#[derive(Debug)]
pub(in crate::app) struct PointerGrab {
    /// Whether the platform can warp the pointer, from [`can_warp`].
    /// Without the warp the grab only does harm, so it is never taken.
    can_warp: bool,

    /// What the platform was last told, so the viewport commands are
    /// sent on a change rather than every pass.
    active: bool,

    /// Whether this pass wants the grab, as the surface reported it.
    ///
    /// Taken by [`PointerGrab::apply`] at the end of every pass, so a
    /// pass in which nothing asks -- disconnected, waiting for the
    /// first surface, the reconnect modal up -- lets the pointer go.
    /// Holding it is opt-in each pass because the surface code that
    /// knows whether to hold it is the code those passes skip.
    wanted: bool,

    /// Set when the user asks for the pointer back with the release
    /// chord, and cleared when they click on the surface again.
    ///
    /// Without a way out, a grab plus a hidden cursor takes the
    /// pointer away from the rest of the desktop for as long as ryll
    /// is focused, which is the behaviour people complain about in
    /// other clients.
    released: bool,

    /// How the Ctrl+Alt hold is going, so the chord can fire on its
    /// release rather than on the way into a longer one.
    chord: Chord,
}

impl PointerGrab {
    pub(in crate::app) fn new(can_warp: bool) -> Self {
        Self {
            can_warp,
            active: false,
            wanted: false,
            released: false,
            chord: Chord::default(),
        }
    }

    /// Give the pointer back until the next click on the surface.
    pub(in crate::app) fn release(&mut self) {
        self.released = true;
    }

    /// Feed the Ctrl+Alt hold its state once per pass, and give the
    /// pointer back on the pass where a clean hold is let go.
    ///
    /// `held` is both modifiers down; `dirtied` is whatever
    /// `hold_dirtied` saw this pass.
    pub(in crate::app) fn track_chord(&mut self, held: bool, dirtied: bool) {
        if !held {
            // Letting go. Only a hold that stayed clean the whole way
            // through was a request for the pointer.
            if std::mem::take(&mut self.chord) == Chord::Clean {
                self.release();
            }
            return;
        }
        if dirtied {
            self.chord = Chord::Dirty;
        } else if self.chord == Chord::Idle {
            self.chord = Chord::Clean;
        }
    }

    /// Take it again, on a click on the surface.
    pub(in crate::app) fn regrab(&mut self) {
        self.released = false;
    }

    /// Whether the user has asked for the pointer back.
    pub(in crate::app) fn released(&self) -> bool {
        self.released
    }

    /// Ask for the grab this pass. Called by the surface when it is
    /// drawn; a pass that does not call it lets the pointer go.
    pub(in crate::app) fn want(&mut self, want: bool) {
        self.wanted = want && self.can_warp;
    }

    /// Grab and hide the pointer, or let it go, to match what this
    /// pass asked for through [`PointerGrab::want`]. Called once at the
    /// end of every drawn pass, whatever was drawn.
    ///
    /// Sends the viewport commands only when the answer changes:
    /// re-asserting a grab every pass is a platform call per frame,
    /// and on X11 re-confining can move the pointer.
    pub(in crate::app) fn apply(&mut self, ctx: &egui::Context) {
        let want = std::mem::take(&mut self.wanted);
        if want == self.active {
            return;
        }
        self.active = want;
        let grab = if want {
            egui::viewport::CursorGrab::Confined
        } else {
            egui::viewport::CursorGrab::None
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(grab));
        // With the guest drawing its own cursor, a visible host cursor
        // is a second one in a different place, which is the drift
        // made visible rather than anything useful.
        ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(!want));
    }

    /// Whether `pos` is close enough to `rect`'s edge that the pointer
    /// should be warped back to the middle.
    ///
    /// A surface smaller than twice the margin has no interior left,
    /// so anywhere in it counts as the edge; warping to the centre is
    /// still the right answer there.
    fn needs_warp(rect: egui::Rect, pos: egui::Pos2) -> bool {
        let safe = rect.shrink(EDGE_MARGIN);
        if safe.width() <= 0.0 || safe.height() <= 0.0 {
            return true;
        }
        !safe.contains(pos)
    }

    /// Called with each pointer position once its motion has been
    /// sent: warps the pointer back to the middle of `rect` if it is
    /// nearing an edge, and forgets `pointer`'s reference position so
    /// that the warp is not itself read as motion.
    ///
    /// The order matters and is the whole reason this is one function
    /// rather than two calls at the call site. The warp is reported as
    /// a pointer move of its own, so with the reference left in place
    /// it would send the guest a delta equal and opposite to the one
    /// the user just made -- the pointer would fight itself and the
    /// guest cursor would sit still. With no reference,
    /// `PointerTranslator::motion` records the position and sends
    /// nothing, so the warp becomes the new origin. An occasional
    /// refused warp therefore costs one delta; a platform that refuses
    /// every one is kept out by [`can_warp`].
    pub(in crate::app) fn after_motion(
        &self,
        ctx: &egui::Context,
        rect: egui::Rect,
        pos: egui::Pos2,
        pointer: &mut PointerTranslator,
    ) {
        // This pass's answer rather than `active`, which `apply` has
        // not brought up to date yet: the pass that releases the grab
        // must not warp on its way out.
        if !self.wanted || !Self::needs_warp(rect, pos) {
            return;
        }
        pointer.reset();
        ctx.send_viewport_cmd(egui::ViewportCommand::CursorPosition(rect.center()));
    }
}

#[cfg(test)]
mod tests {
    use shakenfist_spice_protocol::MOUSE_MODE_SERVER;
    use shakenfist_spice_renderer::InputEvent;

    use super::*;

    fn rect(w: f32, h: f32) -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(w, h))
    }

    #[test]
    fn the_middle_of_a_large_surface_needs_no_warp() {
        let r = rect(800.0, 600.0);
        assert!(!PointerGrab::needs_warp(r, r.center()));
    }

    /// The whole point: the pointer must be moved before it can reach
    /// an edge and stop producing deltas.
    #[test]
    fn every_edge_warps() {
        let r = rect(800.0, 600.0);
        for (pos, what) in [
            (egui::pos2(r.min.x + 1.0, r.center().y), "left"),
            (egui::pos2(r.max.x - 1.0, r.center().y), "right"),
            (egui::pos2(r.center().x, r.min.y + 1.0), "top"),
            (egui::pos2(r.center().x, r.max.y - 1.0), "bottom"),
            (r.min, "top-left corner"),
            (r.max, "bottom-right corner"),
        ] {
            assert!(
                PointerGrab::needs_warp(r, pos),
                "{} should warp: the pointer is about to run out of deltas",
                what
            );
        }
    }

    /// Just inside the margin is safe, just inside it is not, so the
    /// margin is doing the work rather than the rect's own bounds.
    #[test]
    fn the_margin_is_where_the_warp_starts() {
        let r = rect(800.0, 600.0);
        let inside = egui::pos2(r.min.x + EDGE_MARGIN + 1.0, r.center().y);
        let outside = egui::pos2(r.min.x + EDGE_MARGIN - 1.0, r.center().y);
        assert!(!PointerGrab::needs_warp(r, inside));
        assert!(PointerGrab::needs_warp(r, outside));

        // A fixed distance as well as a relative one. Positions
        // derived from `EDGE_MARGIN` hold for any margin, zero
        // included, and a zero margin is the bug: the pointer would
        // only be warped once it had already reached the edge and
        // stopped producing deltas.
        // The fixed distance is the load-bearing half: it says the
        // margin must outrun a fast flick between two passes, which
        // positions derived from `EDGE_MARGIN` cannot say.
        assert!(
            PointerGrab::needs_warp(r, egui::pos2(r.min.x + 32.0, r.center().y)),
            "32 points from the edge is too close to leave the pointer"
        );
    }

    /// A surface with no interior left must not be treated as "always
    /// safe", which is what an unchecked `shrink` would give: `Rect`
    /// inverts when shrunk past its own size, and an inverted rect
    /// contains nothing, so the answer would be right by accident.
    /// Pinned because the accident is the kind that stops being true.
    #[test]
    fn a_surface_smaller_than_the_margin_always_warps() {
        for (w, h) in [(10.0, 10.0), (1.0, 1.0), (0.0, 0.0), (100.0, 10.0)] {
            let r = rect(w, h);
            assert!(
                PointerGrab::needs_warp(r, r.center()),
                "a {}x{} surface has no safe interior",
                w,
                h
            );
        }
    }

    /// Walk a hold through `track_chord` one pass at a time, as the
    /// keyboard handler does, and say whether the pointer came back.
    fn hold(passes: &[(bool, bool)]) -> bool {
        let mut grab = PointerGrab::new(true);
        for (held, dirtied) in passes {
            grab.track_chord(*held, *dirtied);
        }
        grab.released()
    }

    #[test]
    fn letting_go_of_a_clean_ctrl_alt_hands_the_pointer_back() {
        assert!(hold(&[(true, false), (true, false), (false, false)]));
    }

    /// The reason the chord fires on the release edge at all. Ctrl+Alt+V
    /// is ryll's paste-as-keystrokes, and the modifiers are held for
    /// several passes before the V arrives, so a check that looked at
    /// the modifiers alone handed the pointer back on every paste.
    #[test]
    fn a_paste_during_the_hold_keeps_the_pointer() {
        assert!(!hold(&[
            (true, false),  // Ctrl+Alt go down.
            (true, false),  // Still held, nothing else yet.
            (true, true),   // V arrives: this is Ctrl+Alt+V.
            (true, false),  // V is up again, but the hold stays dirty.
            (false, false), // Let go: nothing happens.
        ]));
    }

    /// A hold that is dirty from its very first pass -- the other key
    /// landing in the same pass as the modifiers -- must not fire
    /// either, which an `Idle`-only dirty check would get wrong.
    #[test]
    fn a_hold_that_starts_dirty_keeps_the_pointer() {
        assert!(!hold(&[(true, true), (false, false)]));
    }

    #[test]
    fn holding_ctrl_alt_does_not_hand_the_pointer_back_until_it_is_let_go() {
        assert!(!hold(&[(true, false); 10]), "still held, so still grabbed");
    }

    /// A dirty hold must not poison the next one.
    #[test]
    fn a_clean_hold_after_a_dirty_one_still_works() {
        assert!(hold(&[
            (true, true),
            (false, false), // Dirty hold, no release.
            (true, false),
            (false, false), // Clean one: the pointer comes back.
        ]));
    }

    #[test]
    fn shift_makes_it_somebody_elses_chord() {
        // `hold_dirtied` reports Shift, so the hold goes dirty rather
        // than ending -- ending it would fire the release the moment
        // Shift went down.
        assert!(!hold(&[(true, false), (true, true), (false, false)]));
    }

    /// egui emits `Event::Key` presses for the modifier keys
    /// themselves, so a dirty check that counted every key press would
    /// find each hold dirty from its first pass and the chord would
    /// never fire.
    #[test]
    fn the_modifiers_themselves_do_not_dirty_the_hold() {
        for key in [
            egui::Key::ControlLeft,
            egui::Key::ControlRight,
            egui::Key::AltLeft,
            egui::Key::AltRight,
            egui::Key::ShiftLeft,
            egui::Key::SuperLeft,
        ] {
            assert!(is_modifier(key), "{key:?} is a modifier");
        }
        for key in [egui::Key::V, egui::Key::F9, egui::Key::A, egui::Key::Enter] {
            assert!(!is_modifier(key), "{key:?} is not a modifier");
        }
    }

    /// Drive the real `hold_dirtied` through egui passes, so what the
    /// keyboard handler feeds `track_chord` is tested too, rather than
    /// only the state machine behind it.
    fn dirtied_by(events: Vec<egui::Event>) -> bool {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut dirtied = false;
        let output = ctx.run_ui(raw, |ui| {
            dirtied = ui.ctx().input(hold_dirtied);
        });
        output.drop_without_applying_deltas();
        dirtied
    }

    fn key_press(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// Modifier state reaches egui as an event of its own, the way
    /// winit delivers it, rather than as a field on `RawInput`.
    fn modifiers_changed(modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::ModifiersChanged(modifiers)
    }

    fn ctrl_alt() -> egui::Modifiers {
        egui::Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        }
    }

    /// Pressing Ctrl and Alt themselves must not dirty their own
    /// hold, or the chord could never fire at all.
    #[test]
    fn a_bare_ctrl_alt_hold_is_not_dirtied_by_its_own_keys() {
        assert!(!dirtied_by(vec![
            modifiers_changed(ctrl_alt()),
            key_press(egui::Key::ControlLeft, ctrl_alt()),
            key_press(egui::Key::AltLeft, ctrl_alt()),
        ]));
    }

    #[test]
    fn a_paste_keystroke_dirties_the_hold() {
        assert!(dirtied_by(vec![
            modifiers_changed(ctrl_alt()),
            key_press(egui::Key::V, ctrl_alt()),
        ]));
    }

    /// Shift dirties the hold through the modifier state rather than
    /// through its key event: `ShiftLeft` is a modifier and is ignored
    /// as an event, so a Shift already down when the hold starts, or a
    /// right-hand one, has to count too.
    #[test]
    fn shift_dirties_the_hold() {
        let with_shift = egui::Modifiers {
            ctrl: true,
            alt: true,
            shift: true,
            ..Default::default()
        };
        assert!(dirtied_by(vec![modifiers_changed(with_shift)]));
    }

    /// A pass where the hold is merely being held dirties nothing.
    #[test]
    fn a_quiet_pass_dirties_nothing() {
        assert!(!dirtied_by(vec![modifiers_changed(ctrl_alt())]));
    }

    /// Letting a key go during the hold does not dirty it. Only a
    /// press makes the hold somebody else's chord: a key that was
    /// already down when the modifiers arrived -- a letter still held
    /// from typing into the guest -- would otherwise dirty the hold on
    /// its way up and swallow the release.
    #[test]
    fn a_key_release_during_the_hold_does_not_dirty_it() {
        assert!(!dirtied_by(vec![
            modifiers_changed(ctrl_alt()),
            egui::Event::Key {
                key: egui::Key::A,
                physical_key: Some(egui::Key::A),
                pressed: false,
                repeat: false,
                modifiers: ctrl_alt(),
            },
        ]));
    }

    #[test]
    fn the_release_chord_hands_the_pointer_back_until_the_next_click() {
        let mut grab = PointerGrab::new(true);
        assert!(!grab.released(), "the pointer starts grabbable");
        grab.release();
        assert!(grab.released());
        grab.regrab();
        assert!(!grab.released());
    }

    /// Drive `want` and `apply` through real egui passes, in the order
    /// `RyllApp` calls them, and read the viewport commands emitted, so
    /// this tests what the window is actually told rather than the
    /// struct's own bookkeeping.
    ///
    /// `None` is a pass in which the surface was not drawn, so nothing
    /// called `want` -- but `apply` still runs, as it does every pass.
    fn commands_for(can_warp: bool, wants: &[Option<bool>]) -> Vec<Vec<egui::ViewportCommand>> {
        let ctx = egui::Context::default();
        let mut grab = PointerGrab::new(can_warp);
        let mut per_pass = Vec::new();
        for want in wants {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                if let Some(want) = want {
                    grab.want(*want);
                }
                grab.apply(ui.ctx());
            });
            let commands = output
                .viewport_output
                .values()
                .flat_map(|viewport| viewport.commands.clone())
                .collect();
            output.drop_without_applying_deltas();
            per_pass.push(commands);
        }
        per_pass
    }

    #[test]
    fn taking_the_grab_confines_and_hides_the_pointer() {
        let passes = commands_for(true, &[Some(true)]);
        assert!(
            passes[0].contains(&egui::ViewportCommand::CursorGrab(
                egui::viewport::CursorGrab::Confined
            )),
            "expected a confine, got {:?}",
            passes[0]
        );
        assert!(
            passes[0].contains(&egui::ViewportCommand::CursorVisible(false)),
            "the host cursor must be hidden, got {:?}",
            passes[0]
        );
    }

    #[test]
    fn releasing_the_grab_restores_the_pointer() {
        let passes = commands_for(true, &[Some(true), Some(false)]);
        assert!(
            passes[1].contains(&egui::ViewportCommand::CursorGrab(
                egui::viewport::CursorGrab::None
            )),
            "expected the grab to be dropped, got {:?}",
            passes[1]
        );
        assert!(
            passes[1].contains(&egui::ViewportCommand::CursorVisible(true)),
            "the host cursor must come back, got {:?}",
            passes[1]
        );
    }

    /// Re-asserting the grab every pass is a platform call per frame,
    /// and on X11 re-confining can itself move the pointer.
    #[test]
    fn an_unchanged_grab_sends_nothing() {
        let passes = commands_for(true, &[Some(true), Some(true), Some(true)]);
        assert!(!passes[0].is_empty(), "the first pass takes the grab");
        assert!(
            passes[1].is_empty() && passes[2].is_empty(),
            "later passes should be silent, got {:?} then {:?}",
            passes[1],
            passes[2]
        );
    }

    /// The pointer must come back whenever the surface is not drawn --
    /// disconnected, waiting for the first display, behind the
    /// reconnect modal. Those passes skip the surface code that asks
    /// for the grab, so a grab that had to be dropped explicitly would
    /// stay, leaving the pointer invisible and trapped in the window
    /// for the whole outage.
    #[test]
    fn a_pass_without_the_surface_lets_the_pointer_go() {
        let passes = commands_for(true, &[Some(true), None, None]);
        assert!(
            passes[1].contains(&egui::ViewportCommand::CursorGrab(
                egui::viewport::CursorGrab::None
            )) && passes[1].contains(&egui::ViewportCommand::CursorVisible(true)),
            "a pass with no surface must release and show the pointer, got {:?}",
            passes[1]
        );
        assert!(passes[2].is_empty(), "and say so once, got {:?}", passes[2]);
    }

    /// Where the warp cannot work, asking for the grab must change
    /// nothing at all: the pointer is neither confined nor hidden.
    #[test]
    fn a_platform_that_cannot_warp_is_never_grabbed() {
        let passes = commands_for(false, &[Some(true), Some(true)]);
        // Not simply "no commands": egui sends its own on a first pass.
        let pointer_commands: Vec<_> = passes
            .iter()
            .flatten()
            .filter(|command| {
                matches!(
                    command,
                    egui::ViewportCommand::CursorGrab(_) | egui::ViewportCommand::CursorVisible(_)
                )
            })
            .collect();
        assert!(
            pointer_commands.is_empty(),
            "the pointer should be left alone, got {:?}",
            pointer_commands
        );
    }

    #[test]
    fn only_native_wayland_cannot_warp() {
        use raw_window_handle::{WaylandWindowHandle, XcbWindowHandle, XlibWindowHandle};
        use std::num::NonZeroU32;
        use std::ptr::NonNull;

        let wayland = RawWindowHandle::Wayland(WaylandWindowHandle::new(NonNull::dangling()));
        assert!(
            !can_warp(Some(wayland)),
            "Wayland only warps a locked pointer"
        );

        let xlib = RawWindowHandle::Xlib(XlibWindowHandle::new(1));
        let xcb = RawWindowHandle::Xcb(XcbWindowHandle::new(NonZeroU32::new(1).unwrap()));
        assert!(can_warp(Some(xlib)), "X11, and XWayland, warp");
        assert!(can_warp(Some(xcb)), "X11, and XWayland, warp");
        assert!(can_warp(None), "no handle is not evidence of Wayland");
    }

    /// The pass that drops the grab must not warp on its way out, even
    /// though `apply` has not yet told the platform: the user asked for
    /// the pointer back, or moved focus away, and it must stay where
    /// they put it.
    #[test]
    fn the_pass_that_releases_the_grab_does_not_warp() {
        let ctx = egui::Context::default();
        let r = rect(800.0, 600.0);
        let near_edge = egui::pos2(r.min.x + 1.0, r.center().y);
        let mut grab = PointerGrab::new(true);
        let mut pointer = PointerTranslator::new();

        let mut warps = Vec::new();
        for want in [true, false] {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                grab.want(want);
                grab.after_motion(ui.ctx(), r, near_edge, &mut pointer);
                grab.apply(ui.ctx());
            });
            warps.push(
                output
                    .viewport_output
                    .values()
                    .flat_map(|viewport| viewport.commands.clone())
                    .any(|command| matches!(command, egui::ViewportCommand::CursorPosition(_))),
            );
            output.drop_without_applying_deltas();
        }
        assert_eq!(warps, vec![true, false], "only the grabbed pass may warp");
    }

    /// Replay a drag through the real `after_motion` and a real
    /// `PointerTranslator`, in the order `handle_surface_input` uses
    /// them, and model the window's side of it: each of the user's
    /// movements moves the host pointer, and a warp the grab asks for
    /// actually moves it and is reported back as another move.
    ///
    /// Movements are given as deltas, not positions, because that is
    /// what the user controls: after a warp the pointer is physically
    /// back in the middle, and the next movement starts from there.
    ///
    /// Returns the deltas the guest would have been sent, and the
    /// warps that were asked for.
    fn replay(
        grabbed: bool,
        r: egui::Rect,
        movements: &[(f32, f32)],
    ) -> (Vec<(i32, i32)>, Vec<egui::Pos2>) {
        let ctx = egui::Context::default();
        let mut grab = PointerGrab::new(true);
        let mut pointer = PointerTranslator::new();
        let mut deltas = Vec::new();
        let mut warps = Vec::new();
        let mut pos = r.center();

        // One pass per host pointer position, including the position
        // a warp puts it at. Returns the warp target, if one was
        // asked for.
        let pass = |pos: egui::Pos2,
                    grab: &mut PointerGrab,
                    pointer: &mut PointerTranslator,
                    deltas: &mut Vec<(i32, i32)>| {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                grab.want(grabbed);
                // Surface-relative coordinates, as the surface
                // computes them.
                let x = (pos.x - r.min.x).max(0.0) as u32;
                let y = (pos.y - r.min.y).max(0.0) as u32;
                if let Some(InputEvent::MouseMotion { dx, dy }) =
                    pointer.motion(MOUSE_MODE_SERVER, x, y)
                {
                    deltas.push((dx, dy));
                }
                grab.after_motion(ui.ctx(), r, pos, pointer);
                grab.apply(ui.ctx());
            });
            let target = output
                .viewport_output
                .values()
                .flat_map(|viewport| viewport.commands.clone())
                .find_map(|command| match command {
                    egui::ViewportCommand::CursorPosition(target) => Some(target),
                    _ => None,
                });
            output.drop_without_applying_deltas();
            target
        };

        // The first position is the reference point and sends nothing.
        pass(pos, &mut grab, &mut pointer, &mut deltas);

        for (dx, dy) in movements {
            pos = egui::pos2(pos.x + dx, pos.y + dy);
            if let Some(target) = pass(pos, &mut grab, &mut pointer, &mut deltas) {
                warps.push(target);
                // The platform moves the pointer there and reports it,
                // which is the move that must not reach the guest.
                pos = target;
                pass(pos, &mut grab, &mut pointer, &mut deltas);
            }
        }
        (deltas, warps)
    }

    /// The bug, and the fix. Dragging left far enough to cross the
    /// margin used to run the host pointer into the window edge,
    /// where it stopped producing deltas while the guest cursor was
    /// still short of the target. Now the pointer is warped back to
    /// the middle, and the guest must see exactly the movement the
    /// user made -- no more, from a warp counted as motion, and no
    /// less, from a delta lost to one.
    #[test]
    fn the_guest_sees_the_whole_drag_however_often_the_pointer_is_warped() {
        let r = rect(800.0, 600.0);
        // Six 100-point steps left: 600 points in all, which is more
        // than the 800-point surface has to the left of its centre,
        // so this cannot be done without warping.
        let movements = [(-100.0, 0.0); 6];
        let (deltas, warps) = replay(true, r, &movements);

        assert!(!warps.is_empty(), "the drag should have needed a warp");
        assert!(
            warps.iter().all(|target| *target == r.center()),
            "every warp goes to the centre, got {:?}",
            warps
        );
        assert!(
            deltas.iter().all(|(dx, _)| *dx <= 0),
            "a leftward drag must never send a rightward delta: {:?}",
            deltas
        );
        assert_eq!(
            deltas.iter().map(|(dx, _)| dx).sum::<i32>(),
            -600,
            "the guest should see the whole 600-point drag: {:?}",
            deltas
        );
        assert_eq!(
            deltas.iter().map(|(_, dy)| dy).sum::<i32>(),
            0,
            "a horizontal drag must not move the guest cursor vertically: {:?}",
            deltas
        );
    }

    /// Ungrabbed -- client mode, an unfocused window, the pointer off
    /// the surface -- nothing is warped at all.
    #[test]
    fn nothing_is_warped_without_the_grab() {
        let r = rect(800.0, 600.0);
        let movements = [(-100.0, 0.0); 6];
        let (_, warps) = replay(false, r, &movements);
        assert!(warps.is_empty(), "no grab, no warp: {:?}", warps);
    }
}
