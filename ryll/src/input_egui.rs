/// egui-to-substrate adapter for keyboard and mouse input.
///
/// This module is the only place in the ryll binary that converts
/// egui input types to the substrate's neutral `LogicalKey` /
/// SPICE-button representations.  A future web-frontend adapter
/// will provide the same conversions for `KeyboardEvent.code` /
/// browser mouse-button values without touching this file.
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

use eframe::egui;

use shakenfist_spice_renderer::channels::inputs::{
    scancode_for_logical_key, Direction, LogicalKey, NavKey, PunctKey, WSKey,
};
use shakenfist_spice_renderer::channels::InputEvent;
use shakenfist_spice_renderer::WheelAccumulator as RendererWheelAccumulator;

use crate::bugreport::{
    HeldKeyRecord, KeyLogEntry, KeyLogEvent, KeyModifiers, KeyOutcome, KeyboardSnapshot,
    SentScancodes,
};

/// How many recent keyboard events `HeldKeys` keeps for bug reports.
const KEY_LOG_CAPACITY: usize = 256;

/// Convert an egui key event to the substrate-neutral `LogicalKey`.
///
/// Returns `None` for any key that has no scancode mapping (e.g.
/// `egui::Key::F13`, modifier keys reported via this path, etc.).
pub fn egui_key_to_logical(key: egui::Key) -> Option<LogicalKey> {
    match key {
        // Letters
        egui::Key::A => Some(LogicalKey::Letter('A')),
        egui::Key::B => Some(LogicalKey::Letter('B')),
        egui::Key::C => Some(LogicalKey::Letter('C')),
        egui::Key::D => Some(LogicalKey::Letter('D')),
        egui::Key::E => Some(LogicalKey::Letter('E')),
        egui::Key::F => Some(LogicalKey::Letter('F')),
        egui::Key::G => Some(LogicalKey::Letter('G')),
        egui::Key::H => Some(LogicalKey::Letter('H')),
        egui::Key::I => Some(LogicalKey::Letter('I')),
        egui::Key::J => Some(LogicalKey::Letter('J')),
        egui::Key::K => Some(LogicalKey::Letter('K')),
        egui::Key::L => Some(LogicalKey::Letter('L')),
        egui::Key::M => Some(LogicalKey::Letter('M')),
        egui::Key::N => Some(LogicalKey::Letter('N')),
        egui::Key::O => Some(LogicalKey::Letter('O')),
        egui::Key::P => Some(LogicalKey::Letter('P')),
        egui::Key::Q => Some(LogicalKey::Letter('Q')),
        egui::Key::R => Some(LogicalKey::Letter('R')),
        egui::Key::S => Some(LogicalKey::Letter('S')),
        egui::Key::T => Some(LogicalKey::Letter('T')),
        egui::Key::U => Some(LogicalKey::Letter('U')),
        egui::Key::V => Some(LogicalKey::Letter('V')),
        egui::Key::W => Some(LogicalKey::Letter('W')),
        egui::Key::X => Some(LogicalKey::Letter('X')),
        egui::Key::Y => Some(LogicalKey::Letter('Y')),
        egui::Key::Z => Some(LogicalKey::Letter('Z')),

        // Digits
        egui::Key::Num0 => Some(LogicalKey::Digit(0)),
        egui::Key::Num1 => Some(LogicalKey::Digit(1)),
        egui::Key::Num2 => Some(LogicalKey::Digit(2)),
        egui::Key::Num3 => Some(LogicalKey::Digit(3)),
        egui::Key::Num4 => Some(LogicalKey::Digit(4)),
        egui::Key::Num5 => Some(LogicalKey::Digit(5)),
        egui::Key::Num6 => Some(LogicalKey::Digit(6)),
        egui::Key::Num7 => Some(LogicalKey::Digit(7)),
        egui::Key::Num8 => Some(LogicalKey::Digit(8)),
        egui::Key::Num9 => Some(LogicalKey::Digit(9)),

        // Function keys
        egui::Key::F1 => Some(LogicalKey::Function(1)),
        egui::Key::F2 => Some(LogicalKey::Function(2)),
        egui::Key::F3 => Some(LogicalKey::Function(3)),
        egui::Key::F4 => Some(LogicalKey::Function(4)),
        egui::Key::F5 => Some(LogicalKey::Function(5)),
        egui::Key::F6 => Some(LogicalKey::Function(6)),
        egui::Key::F7 => Some(LogicalKey::Function(7)),
        egui::Key::F8 => Some(LogicalKey::Function(8)),
        egui::Key::F9 => Some(LogicalKey::Function(9)),
        egui::Key::F10 => Some(LogicalKey::Function(10)),
        egui::Key::F11 => Some(LogicalKey::Function(11)),
        egui::Key::F12 => Some(LogicalKey::Function(12)),

        // Whitespace-adjacent
        egui::Key::Space => Some(LogicalKey::Whitespace(WSKey::Space)),
        egui::Key::Enter => Some(LogicalKey::Whitespace(WSKey::Enter)),
        egui::Key::Backspace => Some(LogicalKey::Whitespace(WSKey::Backspace)),
        egui::Key::Tab => Some(LogicalKey::Whitespace(WSKey::Tab)),

        // Escape
        egui::Key::Escape => Some(LogicalKey::Escape),

        // Navigation cluster
        egui::Key::Delete => Some(LogicalKey::Navigation(NavKey::Delete)),
        egui::Key::Insert => Some(LogicalKey::Navigation(NavKey::Insert)),
        egui::Key::Home => Some(LogicalKey::Navigation(NavKey::Home)),
        egui::Key::End => Some(LogicalKey::Navigation(NavKey::End)),
        egui::Key::PageUp => Some(LogicalKey::Navigation(NavKey::PageUp)),
        egui::Key::PageDown => Some(LogicalKey::Navigation(NavKey::PageDown)),

        // Arrow keys
        egui::Key::ArrowUp => Some(LogicalKey::Arrow(Direction::Up)),
        egui::Key::ArrowDown => Some(LogicalKey::Arrow(Direction::Down)),
        egui::Key::ArrowLeft => Some(LogicalKey::Arrow(Direction::Left)),
        egui::Key::ArrowRight => Some(LogicalKey::Arrow(Direction::Right)),

        // Punctuation
        egui::Key::Minus => Some(LogicalKey::Punctuation(PunctKey::Minus)),
        egui::Key::Equals => Some(LogicalKey::Punctuation(PunctKey::Equals)),
        egui::Key::OpenBracket => Some(LogicalKey::Punctuation(PunctKey::OpenBracket)),
        egui::Key::CloseBracket => Some(LogicalKey::Punctuation(PunctKey::CloseBracket)),
        egui::Key::Backslash => Some(LogicalKey::Punctuation(PunctKey::Backslash)),
        egui::Key::Semicolon => Some(LogicalKey::Punctuation(PunctKey::Semicolon)),
        egui::Key::Quote => Some(LogicalKey::Punctuation(PunctKey::Quote)),
        egui::Key::Backtick => Some(LogicalKey::Punctuation(PunctKey::Backtick)),
        egui::Key::Comma => Some(LogicalKey::Punctuation(PunctKey::Comma)),
        egui::Key::Period => Some(LogicalKey::Punctuation(PunctKey::Period)),
        egui::Key::Slash => Some(LogicalKey::Punctuation(PunctKey::Slash)),

        // All other egui keys have no scancode mapping.
        _ => None,
    }
}

/// ryll's own single-key shortcuts.
///
/// This is the one list of keys ryll keeps for itself. `RyllApp::ui`
/// reads it to decide which key opens what, and `translate_key_events`
/// reads it to keep those keys from the guest, so a new shortcut added
/// here is withheld from the guest without anyone having to remember a
/// second list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostShortcut {
    /// Save the current display as PNG(s).
    Screenshot,
    /// Toggle the live traffic viewer side panel.
    TrafficViewer,
    /// Open or close the bug report dialog.
    BugReport,
    /// Open the `☰` menu and hand it the keyboard.
    ///
    /// This is a mnemonic for the menu rather than a shortcut for one
    /// of its entries, because the menu has grown from five entries to
    /// eight since it was introduced and a per-entry key has to be
    /// added again for each new one (#693). F10 is what a GTK or Qt
    /// application opens its menu bar with.
    Menu,
    /// Hand the host pointer back when server mouse mode has grabbed
    /// and hidden it (#592).
    ///
    /// Ctrl+Alt does the same, because that is what spice-gtk users
    /// reach for, but this is the documented route: it cannot collide
    /// with a chord that merely starts with the same modifiers, and
    /// it is consistent with every other key ryll keeps.
    ReleasePointer,
}

impl HostShortcut {
    pub const ALL: [HostShortcut; 5] = [
        HostShortcut::Screenshot,
        HostShortcut::TrafficViewer,
        HostShortcut::BugReport,
        HostShortcut::Menu,
        HostShortcut::ReleasePointer,
    ];

    /// The key that triggers this shortcut.
    pub const fn key(self) -> egui::Key {
        match self {
            HostShortcut::Screenshot => egui::Key::F8,
            HostShortcut::TrafficViewer => egui::Key::F11,
            HostShortcut::BugReport => egui::Key::F12,
            HostShortcut::Menu => egui::Key::F10,
            HostShortcut::ReleasePointer => egui::Key::F9,
        }
    }

    /// Whether `key` belongs to one of ryll's shortcuts.
    pub fn is_shortcut_key(key: egui::Key) -> bool {
        Self::ALL.iter().any(|shortcut| shortcut.key() == key)
    }
}

/// A clipboard chord whose press egui-winit reports as a clipboard event
/// instead of as a key press.
///
/// egui-winit (`State::on_keyboard_input`) turns the press into
/// `Event::Cut`, `Event::Copy` or `Event::Paste` and emits no
/// `Event::Key` for it, but the release still arrives as an ordinary
/// key event. The chords are the command modifier (Ctrl, or Cmd on
/// macOS) with X, C or V; on Windows also Shift+Delete, Ctrl+Insert and
/// Shift+Insert; and the dedicated Cut / Copy / Paste keys. For a paste
/// it emits `Event::Paste` only when the host clipboard holds text, and
/// otherwise nothing at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ClipboardChord {
    Cut,
    Copy,
    Paste,
}

impl ClipboardChord {
    const ALL: [ClipboardChord; 3] = [
        ClipboardChord::Cut,
        ClipboardChord::Copy,
        ClipboardChord::Paste,
    ];

    /// The key whose press egui-winit replaced, judged from the
    /// modifiers held when it did, or `None` for a dedicated Cut / Copy
    /// / Paste key (which has no scancode).
    ///
    /// The modifiers cannot tell two of the Windows variants apart:
    /// Ctrl+Insert arrives exactly like Ctrl+C, and Ctrl+Shift+Delete
    /// like Ctrl+Shift+X. The key is needed when the press happens, a
    /// release later, so those two are sent as C and X.
    fn replaced_key(self, modifiers: egui::Modifiers) -> Option<egui::Key> {
        match (self, modifiers.command, modifiers.shift) {
            (ClipboardChord::Cut, true, _) => Some(egui::Key::X),
            (ClipboardChord::Copy, true, _) => Some(egui::Key::C),
            (ClipboardChord::Paste, true, _) => Some(egui::Key::V),
            (ClipboardChord::Cut, false, true) => Some(egui::Key::Delete),
            (ClipboardChord::Paste, false, true) => Some(egui::Key::Insert),
            _ => None,
        }
    }

    /// Whether a release of `key` (the logical key, which is what
    /// egui-winit matched the chord on) can end a press reported as
    /// this chord.
    fn released_by(self, key: egui::Key) -> bool {
        match self {
            ClipboardChord::Cut => matches!(key, egui::Key::X | egui::Key::Delete | egui::Key::Cut),
            ClipboardChord::Copy => {
                matches!(key, egui::Key::C | egui::Key::Insert | egui::Key::Copy)
            }
            ClipboardChord::Paste => {
                matches!(key, egui::Key::V | egui::Key::Insert | egui::Key::Paste)
            }
        }
    }

    /// Whether egui-winit treats a press of `key` with `modifiers` as a
    /// paste chord that should reach the guest (so not a macOS Cmd
    /// chord). `Event::Paste` is only emitted for one when the host
    /// clipboard holds text.
    fn is_guest_paste(key: egui::Key, modifiers: egui::Modifiers) -> bool {
        !modifiers.mac_cmd
            && ((modifiers.command && key == egui::Key::V)
                || (modifiers.shift && !modifiers.ctrl && key == egui::Key::Insert))
    }
}

/// The keys ryll has forwarded to the guest as pressed, keyed by the
/// same key used for the scancode lookup.
///
/// egui's own `repeat` flag cannot be trusted for this. egui decides a
/// press is a repeat by looking its *logical* key up in
/// `InputState::keys_down`, and a key's logical identity can change
/// between press and release: Shift+; arrives as `Key::Colon` but, if
/// Shift is let go first, leaves as `Key::Semicolon`. `Colon` is then
/// never removed, and every later `:` is flagged as a repeat (and was
/// dropped) until the window lost focus. Tracking presses here, by the
/// physical key, keeps each press paired with its release.
///
/// It also remembers presses that were deliberately *not* forwarded
/// because they were part of a host Cmd chord, so that their releases
/// are withheld too and the guest never sees half of a key stroke, and
/// presses egui-winit reported as clipboard events, so their releases
/// can be paired up.
///
/// Finally, it keeps a log of the recent events it was handed and what
/// it did with each, which bug reports carry so that a key left held in
/// the guest can be traced to the host event behind it (#536).
#[derive(Debug)]
pub struct HeldKeys {
    /// Held key -> the wire scancode that releases it.
    held: HashMap<egui::Key, u32>,
    /// Keys whose press was withheld from the guest as part of a host
    /// Cmd chord, so their release must be withheld as well.
    suppressed: HashSet<egui::Key>,
    /// Clipboard chords whose press egui-winit reported as a clipboard
    /// event and whose release has not arrived yet. The value is the
    /// key pressed in the guest in its place (also in `held`), or
    /// `None` if the press was withheld.
    clipboard: HashMap<ClipboardChord, Option<egui::Key>>,
    /// The modifiers as of the latest event, because egui attaches none
    /// to clipboard events. egui-winit decides a press is a clipboard
    /// chord from its own copy of the modifiers, which it reports in
    /// `Event::ModifiersChanged` whenever it changes, except on focus
    /// loss; this follows those events, and `end_frame` keeps it
    /// current across frames whose events are never translated.
    modifiers: egui::Modifiers,
    /// Session start on the traffic buffers' clock, so the log's
    /// timestamps line up with the pcap and the inputs channel's own
    /// event ring.
    start: Instant,
    /// The most recent events, oldest first.
    log: VecDeque<KeyLogEntry>,
    /// Events logged since `start`, including those dropped from `log`.
    events_seen: u64,
}

impl Default for HeldKeys {
    fn default() -> Self {
        HeldKeys::new(Instant::now())
    }
}

impl HeldKeys {
    /// Track keys for a session that started at `session_start`, the
    /// `Instant` its `TrafficBuffers` measure time from.
    pub fn new(session_start: Instant) -> Self {
        HeldKeys {
            held: HashMap::new(),
            suppressed: HashSet::new(),
            clipboard: HashMap::new(),
            modifiers: egui::Modifiers::default(),
            start: session_start,
            log: VecDeque::with_capacity(KEY_LOG_CAPACITY),
            events_seen: 0,
        }
    }

    /// Release every held key, returning the key-up events to send so
    /// the guest does not see a key stuck down while ryll is not
    /// forwarding input to it.
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        // A withheld press whose release goes elsewhere must not
        // swallow the next, unrelated release of the same key.
        self.suppressed.clear();
        self.clipboard.clear();
        let released: Vec<(egui::Key, u32)> = self.held.drain().collect();
        released
            .into_iter()
            .map(|(key, up_code)| {
                self.log_entry(
                    KeyLogEvent::ReleaseAll,
                    Some(key),
                    KeyOutcome::Forwarded,
                    SentScancodes::new([up_code]),
                );
                InputEvent::KeyUp(up_code)
            })
            .collect()
    }

    /// Events logged so far. It changes whenever the snapshot would.
    pub fn events_seen(&self) -> u64 {
        self.events_seen
    }

    /// The held keys and the recent event log, for a bug report.
    pub fn snapshot(&self) -> KeyboardSnapshot {
        let mut held: Vec<HeldKeyRecord> = self
            .held
            .iter()
            .map(|(key, up_code)| HeldKeyRecord {
                key: key.name(),
                release_scancode: *up_code,
            })
            .collect();
        held.sort_by_key(|record| record.key);
        let mut withheld: Vec<&'static str> =
            self.suppressed.iter().map(|key| key.name()).collect();
        withheld.sort_unstable();
        KeyboardSnapshot {
            events_seen: self.events_seen,
            held,
            withheld,
            recent_events: self.log.iter().copied().collect(),
        }
    }

    /// Log an event that is not a key event of egui's: `key` names the
    /// key it concerns, if any.
    fn log_entry(
        &mut self,
        event: KeyLogEvent,
        key: Option<egui::Key>,
        outcome: KeyOutcome,
        sent: SentScancodes,
    ) {
        let mut entry = self.new_entry(event, outcome, sent);
        entry.key = key.map(egui::Key::name);
        self.push_log(entry);
    }

    /// An entry stamped now, with the current modifiers.
    fn new_entry(
        &self,
        event: KeyLogEvent,
        outcome: KeyOutcome,
        sent: SentScancodes,
    ) -> KeyLogEntry {
        KeyLogEntry {
            at_secs: self.start.elapsed().as_secs_f64(),
            event,
            key: None,
            physical_key: None,
            pressed: None,
            repeat: None,
            modifiers: key_modifiers(self.modifiers),
            outcome,
            sent,
        }
    }

    fn push_log(&mut self, entry: KeyLogEntry) {
        if self.log.len() == KEY_LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(entry);
        self.events_seen += 1;
    }

    /// Record the modifiers a frame ended with (egui's `i.modifiers`).
    ///
    /// Call this once every frame, including the frames whose events
    /// are not passed to `translate_key_events` (a dialog is open, the
    /// session is not connected yet, ryll consumed the frame as its own
    /// paste shortcut). A modifier change in one of those frames would
    /// otherwise be missed, and a later Ctrl+C judged as if Ctrl were
    /// not held, which drops the press.
    pub fn end_frame(&mut self, modifiers: egui::Modifiers) {
        self.modifiers = modifiers;
    }

    /// Withhold the release of the paste chord ryll has just consumed as
    /// its own Ctrl+Alt+V shortcut. ryll does not forward that frame's
    /// input, so without this the V release would reach the guest on
    /// its own, or, with no `Event::Paste` recorded for it, be taken
    /// for a paste chord the guest never saw pressed.
    pub fn withhold_paste_release(&mut self) {
        self.clipboard.insert(ClipboardChord::Paste, None);
    }

    /// Handle a press egui-winit reported as a clipboard event.
    ///
    /// Off macOS the command modifier is Ctrl, so this is Ctrl+C, Ctrl+X
    /// or Ctrl+V meant for the guest (Ctrl has already been forwarded),
    /// and the key press it replaced is sent in its place. On macOS it
    /// is a Cmd chord, which belongs to the host and is withheld like
    /// any other (see `translate_key_events`).
    fn press_clipboard_chord(
        &mut self,
        chord: ClipboardChord,
        out: &mut Vec<InputEvent>,
    ) -> KeyOutcome {
        if self.modifiers.mac_cmd {
            self.clipboard.insert(chord, None);
            return KeyOutcome::Withheld;
        }
        let Some(key) = chord.replaced_key(self.modifiers) else {
            return KeyOutcome::Unmapped;
        };
        let Some((down_code, up_code)) =
            egui_key_to_logical(key).and_then(scancode_for_logical_key)
        else {
            return KeyOutcome::Unmapped;
        };
        if self.held.contains_key(&key) {
            // Auto-repeat: egui-winit reports every repeat of the chord
            // as another clipboard event. Sent on, like any other key's.
            out.push(InputEvent::KeyDown(down_code));
            return KeyOutcome::Repeat;
        }
        self.suppressed.remove(&key);
        self.held.insert(key, up_code);
        self.clipboard.insert(chord, Some(key));
        out.push(InputEvent::KeyDown(down_code));
        KeyOutcome::Forwarded
    }

    /// Take the outstanding clipboard chord, if any, that a release of
    /// logical `key` ends.
    fn take_clipboard_chord(&mut self, key: egui::Key) -> Option<Option<egui::Key>> {
        let chord = ClipboardChord::ALL
            .into_iter()
            .find(|chord| chord.released_by(key) && self.clipboard.contains_key(chord))?;
        self.clipboard.remove(&chord)
    }
}

/// Translate one frame's egui events into the key events to forward to
/// the guest.
///
/// A press of a key that is already held is an auto-repeat, and is sent
/// as another press of the same key, as spice-gtk does and as a PS/2
/// keyboard does while a key is held. The guest can't be left to repeat
/// the key itself: a QEMU guest's kernel or X server does, but a server
/// that injects keys through XTest, such as andris, gets no repeats
/// unless the client sends them (#561). Releases are always forwarded,
/// even for a key not recorded as held. Losing window focus releases
/// every held key, because the matching key-ups will be delivered to
/// another window.
/// Keys in [`HostShortcut`] are ryll's own and are never forwarded.
///
/// On macOS a key pressed while Cmd is held is a host shortcut (Cmd+Q,
/// Cmd+W, Cmd+Tab and so on). egui reports no key event for Cmd
/// itself, so forwarding the rest of the chord would type a bare
/// letter in the guest; those presses are withheld, and so are their
/// releases. A key that was already held when Cmd went down is still
/// released normally. `mac_cmd` is only ever set on macOS, so this
/// costs nothing elsewhere.
///
/// egui-winit reports the press of Ctrl+C, Ctrl+X and Ctrl+V (Cmd on
/// macOS) as `Event::Copy` / `Cut` / `Paste` rather than as a key press
/// (see [`ClipboardChord`]). Off macOS those are turned back into the
/// key press they replaced, so the guest gets the whole chord; the
/// pasted text is the host clipboard and is never typed. The press is
/// sent as the key in the US-QWERTY position, so on a layout that moves
/// C, X or V (Dvorak, say) the guest sees the key at that position; the
/// release is still paired with it. When a paste chord's press left
/// no event at all because the host clipboard had no text, the press is
/// sent together with the release; if Ctrl was let go before V that
/// release looks like any stray one, so only the V release is sent and
/// the stroke is lost. ryll's own Ctrl+Alt+V is never sent this way.
pub fn translate_key_events(events: &[egui::Event], held: &mut HeldKeys) -> Vec<InputEvent> {
    let mut out = Vec::new();
    for event in events {
        if let egui::Event::WindowFocused(false) = event {
            held.log_entry(
                KeyLogEvent::FocusLost,
                None,
                KeyOutcome::State,
                SentScancodes::default(),
            );
            out.extend(held.release_all());
            // egui-winit forgets its modifiers on focus loss without
            // emitting `ModifiersChanged`; do the same.
            held.modifiers = egui::Modifiers::default();
            continue;
        }
        let first_sent = out.len();
        let Some((kind, outcome)) = translate_key_event(event, held, &mut out) else {
            continue;
        };
        let sent = SentScancodes::new(out[first_sent..].iter().filter_map(|ev| match ev {
            InputEvent::KeyDown(code) | InputEvent::KeyUp(code) => Some(*code),
            _ => None,
        }));
        let mut entry = held.new_entry(kind, outcome, sent);
        if let egui::Event::Key {
            key,
            physical_key,
            pressed,
            repeat,
            ..
        } = event
        {
            entry.key = Some(key.name());
            entry.physical_key = physical_key.map(egui::Key::name);
            entry.pressed = Some(*pressed);
            entry.repeat = Some(*repeat);
        }
        held.push_log(entry);
    }
    out
}

/// Translate one event other than focus loss, pushing what it sends to
/// `out`. Returns the kind of event and what was done with it, or `None`
/// for an event that is not about the keyboard.
fn translate_key_event(
    event: &egui::Event,
    held: &mut HeldKeys,
    out: &mut Vec<InputEvent>,
) -> Option<(KeyLogEvent, KeyOutcome)> {
    let (key, physical_key, pressed, modifiers) = match event {
        egui::Event::ModifiersChanged(modifiers) => {
            held.modifiers = *modifiers;
            return Some((KeyLogEvent::Modifiers, KeyOutcome::State));
        }
        egui::Event::Cut => {
            let outcome = held.press_clipboard_chord(ClipboardChord::Cut, out);
            return Some((KeyLogEvent::Cut, outcome));
        }
        egui::Event::Copy => {
            let outcome = held.press_clipboard_chord(ClipboardChord::Copy, out);
            return Some((KeyLogEvent::Copy, outcome));
        }
        egui::Event::Paste(_) => {
            let outcome = held.press_clipboard_chord(ClipboardChord::Paste, out);
            return Some((KeyLogEvent::Paste, outcome));
        }
        egui::Event::Key {
            key,
            physical_key,
            pressed,
            modifiers,
            ..
        } => (key, physical_key, pressed, modifiers),
        _ => return None,
    };
    let key_outcome = |outcome| Some((KeyLogEvent::Key, outcome));

    held.modifiers = *modifiers;
    let lookup_key = physical_key.unwrap_or(*key);
    if HostShortcut::is_shortcut_key(lookup_key) {
        return key_outcome(KeyOutcome::HostShortcut);
    }
    if !*pressed {
        if let Some(up_code) = held.held.remove(&lookup_key) {
            held.clipboard.retain(|_, sent| *sent != Some(lookup_key));
            out.push(InputEvent::KeyUp(up_code));
            return key_outcome(KeyOutcome::Forwarded);
        }
        if let Some(sent) = held.take_clipboard_chord(*key) {
            // The release of a clipboard chord whose press was sent as a
            // different physical key, or withheld. Release whatever was
            // sent.
            if let Some(up_code) = sent.and_then(|k| held.held.remove(&k)) {
                out.push(InputEvent::KeyUp(up_code));
                return key_outcome(KeyOutcome::Forwarded);
            }
            return key_outcome(KeyOutcome::Withheld);
        }
    }
    let Some((down_code, up_code)) =
        egui_key_to_logical(lookup_key).and_then(scancode_for_logical_key)
    else {
        return key_outcome(KeyOutcome::Unmapped);
    };
    if *pressed {
        if held.held.contains_key(&lookup_key) {
            if modifiers.mac_cmd {
                // Cmd went down after the key did: a repeat now is a
                // host chord, withheld like a fresh press would be. The
                // guest still holds the key, and its release is sent.
                return key_outcome(KeyOutcome::Withheld);
            }
            // Auto-repeat of a key the guest already holds: another
            // press, with no release in between.
            out.push(InputEvent::KeyDown(down_code));
            return key_outcome(KeyOutcome::Repeat);
        }
        if modifiers.mac_cmd {
            held.suppressed.insert(lookup_key);
            return key_outcome(KeyOutcome::Withheld);
        }
        held.suppressed.remove(&lookup_key);
        held.held.insert(lookup_key, up_code);
        out.push(InputEvent::KeyDown(down_code));
        key_outcome(KeyOutcome::Forwarded)
    } else if held.suppressed.remove(&lookup_key)
        || modifiers.mac_cmd
        || (is_paste_shortcut_modifiers(*modifiers) && *key == egui::Key::V)
    {
        // The release of a withheld Cmd chord press. The other two arms
        // cover a Cmd+V, or ryll's own Ctrl+Alt+V, whose press left no
        // event at all because the host clipboard held no text.
        key_outcome(KeyOutcome::Withheld)
    } else {
        if ClipboardChord::is_guest_paste(*key, *modifiers) {
            // A paste chord whose press egui-winit swallowed without an
            // `Event::Paste`, because the host clipboard held no text.
            // The guest's clipboard may well hold some, so send the
            // whole stroke.
            out.push(InputEvent::KeyDown(down_code));
        }
        out.push(InputEvent::KeyUp(up_code));
        key_outcome(KeyOutcome::UnheldRelease)
    }
}

/// The modifiers worth recording in the key log.
fn key_modifiers(modifiers: egui::Modifiers) -> KeyModifiers {
    KeyModifiers {
        alt: modifiers.alt,
        ctrl: modifiers.ctrl,
        shift: modifiers.shift,
        mac_cmd: modifiers.mac_cmd,
    }
}

/// Whether this frame's input holds ryll's paste-as-keystrokes chord,
/// Ctrl+Alt+V.
///
/// Off macOS Ctrl is egui's command modifier, so egui-winit reports the
/// V press of Ctrl+Alt+V as `Event::Paste` rather than as a key press,
/// and looking for the key press alone never sees it. (When the host
/// clipboard holds no text it reports nothing, but then there is
/// nothing to paste either, and `translate_key_events` withholds the V
/// release from the guest.)
pub fn paste_shortcut_pressed(modifiers: egui::Modifiers, events: &[egui::Event]) -> bool {
    is_paste_shortcut_modifiers(modifiers)
        && events.iter().any(|event| {
            matches!(
                event,
                egui::Event::Paste(_)
                    | egui::Event::Key {
                        key: egui::Key::V,
                        pressed: true,
                        ..
                    }
            )
        })
}

/// Whether `modifiers` are those of ryll's paste-as-keystrokes chord,
/// Ctrl+Alt+V.
fn is_paste_shortcut_modifiers(modifiers: egui::Modifiers) -> bool {
    modifiers.ctrl && modifiers.alt
}

/// Whether one modifier is held in a set of egui modifiers.
type ModifierHeld = fn(egui::Modifiers) -> bool;

/// The modifiers egui reports as state rather than as key events, with
/// the left-hand key's press scancode that stands in for each in the
/// guest. A release is the same code with 0x80 set.
const GUEST_MODIFIERS: [(ModifierHeld, u32); 3] = [
    (|m| m.ctrl, 0x1D),  // Left Ctrl
    (|m| m.shift, 0x2A), // Left Shift
    (|m| m.alt, 0x38),   // Left Alt
];

/// The key events that take the guest from modifiers `prev` to `now`.
///
/// egui sends no key events for the modifier keys themselves, so
/// `RyllApp::handle_input` presses and releases them from the change in
/// state between frames. Passing `egui::Modifiers::default()` as `now`
/// releases every modifier the guest was told is held.
pub fn modifier_events(prev: egui::Modifiers, now: egui::Modifiers) -> Vec<InputEvent> {
    GUEST_MODIFIERS
        .iter()
        .filter(|(held, _)| held(prev) != held(now))
        .map(|(held, code)| {
            if held(now) {
                InputEvent::KeyDown(*code)
            } else {
                InputEvent::KeyUp(*code | 0x80)
            }
        })
        .collect()
}

/// Points of pixel-precise (trackpad) scroll that make one wheel click.
/// This matches egui's native `line_scroll_speed`, so a trackpad scrolls
/// the guest about as far as it would scroll an egui scroll area.
const POINTS_PER_WHEEL_CLICK: f32 = 40.0;

/// Turns egui's raw wheel events into whole SPICE wheel clicks.
///
/// The counting, the carried fraction and the per-frame clamp are
/// [`shakenfist_spice_renderer::WheelAccumulator`]'s, shared with web
/// mode so a scroll means the same number of notches in both. This
/// type is only the egui adapter: it decides what one egui event is
/// worth in clicks.
///
/// egui's `smooth_scroll_delta` is not used: it spreads one notch
/// over several frames, and egui also folds Shift and Ctrl scrolling
/// into horizontal scroll and zoom, which the guest should see as
/// plain vertical scrolling with the modifier held. Horizontal deltas
/// are ignored, as SPICE has no horizontal wheel.
#[derive(Debug, Default)]
pub struct WheelAccumulator {
    inner: RendererWheelAccumulator,
}

impl WheelAccumulator {
    /// Fold one frame's events into wheel clicks: positive for up, negative
    /// for down. `page_points` is the height a page-unit step scrolls,
    /// normally the surface's height.
    pub fn clicks(&mut self, events: &[egui::Event], page_points: f32) -> i32 {
        for event in events {
            if let egui::Event::MouseWheel {
                unit, delta, phase, ..
            } = event
            {
                // A new trackpad gesture starts from zero, so the end of the
                // last one cannot tip this one over into an extra click.
                if *phase == egui::TouchPhase::Start {
                    self.inner.start_gesture();
                }
                // egui's positive y moves the content down, which is
                // scrolling up. A `Line` delta is already in clicks.
                self.inner.add_clicks(match unit {
                    egui::MouseWheelUnit::Line => delta.y,
                    egui::MouseWheelUnit::Point => delta.y / POINTS_PER_WHEEL_CLICK,
                    egui::MouseWheelUnit::Page => delta.y * page_points / POINTS_PER_WHEEL_CLICK,
                });
            }
        }
        self.inner.take_clicks()
    }

    /// Forget scroll not yet sent, e.g. when the pointer leaves the surface.
    pub fn reset(&mut self) {
        self.inner.reset();
    }
}

/// Convert an egui pointer button to the SPICE wire button flag.
///
/// This was previously in `channels::inputs` alongside the scancode
/// table.  It is an egui adapter, so it lives here now.
pub fn mouse_button_to_spice(button: egui::PointerButton) -> u32 {
    match button {
        egui::PointerButton::Primary => shakenfist_spice_protocol::mouse_buttons::LEFT,
        egui::PointerButton::Secondary => shakenfist_spice_protocol::mouse_buttons::RIGHT,
        egui::PointerButton::Middle => shakenfist_spice_protocol::mouse_buttons::MIDDLE,
        egui::PointerButton::Extra1 => shakenfist_spice_protocol::mouse_buttons::UP,
        egui::PointerButton::Extra2 => shakenfist_spice_protocol::mouse_buttons::DOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(logical: egui::Key, physical: egui::Key, pressed: bool, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key: logical,
            physical_key: Some(physical),
            pressed,
            repeat,
            modifiers: egui::Modifiers::default(),
        }
    }

    /// Ctrl as egui-winit reports it off macOS, where Ctrl is the
    /// command modifier.
    const CTRL: egui::Modifiers = egui::Modifiers {
        alt: false,
        ctrl: true,
        shift: false,
        mac_cmd: false,
        command: true,
    };

    /// Cmd as egui-winit reports it on macOS.
    const CMD: egui::Modifiers = egui::Modifiers {
        alt: false,
        ctrl: false,
        shift: false,
        mac_cmd: true,
        command: true,
    };

    fn key_with(
        logical: egui::Key,
        physical: egui::Key,
        pressed: bool,
        modifiers: egui::Modifiers,
    ) -> egui::Event {
        egui::Event::Key {
            key: logical,
            physical_key: Some(physical),
            pressed,
            repeat: false,
            modifiers,
        }
    }

    /// A key event with the macOS Cmd key held, as egui-winit reports
    /// it on macOS (`command` mirrors `mac_cmd` there).
    fn cmd_key(k: egui::Key, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key: k,
            physical_key: Some(k),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers {
                mac_cmd: true,
                command: true,
                ..Default::default()
            },
        }
    }

    /// Reduce events to (is_down, scancode) pairs for comparison.
    fn wire(events: Vec<InputEvent>) -> Vec<(bool, u32)> {
        events
            .into_iter()
            .map(|e| match e {
                InputEvent::KeyDown(code) => (true, code),
                InputEvent::KeyUp(code) => (false, code),
                other => panic!("unexpected event {other:?}"),
            })
            .collect()
    }

    #[test]
    fn colon_released_after_shift_is_not_stuck() {
        // What egui hands ryll when `:` is typed twice, releasing
        // Shift before ; each time. The first release arrives as
        // logical Semicolon, so egui never clears Colon from
        // keys_down and flags the second press as a repeat.
        let mut held = HeldKeys::default();
        let first = translate_key_events(
            &[
                key(egui::Key::Colon, egui::Key::Semicolon, true, false),
                key(egui::Key::Semicolon, egui::Key::Semicolon, false, false),
            ],
            &mut held,
        );
        let second = translate_key_events(
            &[
                key(egui::Key::Colon, egui::Key::Semicolon, true, true),
                key(egui::Key::Semicolon, egui::Key::Semicolon, false, false),
            ],
            &mut held,
        );
        assert_eq!(wire(first), vec![(true, 0x27), (false, 0xA7)]);
        assert_eq!(wire(second), vec![(true, 0x27), (false, 0xA7)]);
    }

    #[test]
    fn auto_repeat_of_held_key_is_forwarded_as_presses() {
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                key(egui::Key::A, egui::Key::A, true, false),
                key(egui::Key::A, egui::Key::A, true, true),
                key(egui::Key::A, egui::Key::A, true, true),
                key(egui::Key::A, egui::Key::A, false, false),
            ],
            &mut held,
        );
        assert_eq!(
            wire(events),
            vec![(true, 0x1E), (true, 0x1E), (true, 0x1E), (false, 0x9E)]
        );
    }

    #[test]
    fn auto_repeat_is_judged_by_held_keys_not_egui_flag() {
        // egui can flag a fresh press as a repeat (its logical key was
        // never removed from keys_down); only ryll's own record of what
        // is held decides, and one release still ends the stroke.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                key(egui::Key::A, egui::Key::A, true, true),
                key(egui::Key::A, egui::Key::A, true, false),
                key(egui::Key::A, egui::Key::A, false, false),
            ],
            &mut held,
        );
        assert_eq!(
            wire(events),
            vec![(true, 0x1E), (true, 0x1E), (false, 0x9E)]
        );
        assert!(held.snapshot().held.is_empty());
    }

    #[test]
    fn auto_repeat_of_extended_key_repeats_its_extended_press() {
        // An E0-prefixed key repeats with its prefix, and one release
        // ends it.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                key(egui::Key::ArrowUp, egui::Key::ArrowUp, true, false),
                key(egui::Key::ArrowUp, egui::Key::ArrowUp, true, true),
                key(egui::Key::ArrowUp, egui::Key::ArrowUp, false, false),
            ],
            &mut held,
        );
        let sent = wire(events);
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0], sent[1]);
        assert!(sent[0].0 && !sent[2].0);
    }

    #[test]
    fn focus_loss_releases_held_keys() {
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                key(egui::Key::Escape, egui::Key::Escape, true, false),
                egui::Event::WindowFocused(false),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x01), (false, 0x81)]);

        // The release went to another window; pressing the key again
        // after refocusing must still be forwarded.
        let events = translate_key_events(
            &[key(egui::Key::Escape, egui::Key::Escape, true, false)],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x01)]);
    }

    #[test]
    fn release_all_empties_the_set() {
        let mut held = HeldKeys::default();
        translate_key_events(&[key(egui::Key::A, egui::Key::A, true, false)], &mut held);
        assert_eq!(wire(held.release_all()), vec![(false, 0x9E)]);
        assert!(held.release_all().is_empty());
    }

    #[test]
    fn ryll_shortcuts_are_not_forwarded() {
        for shortcut in HostShortcut::ALL {
            let mut held = HeldKeys::default();
            let k = shortcut.key();
            let events = translate_key_events(
                &[key(k, k, true, false), key(k, k, false, false)],
                &mut held,
            );
            assert!(events.is_empty(), "{shortcut:?} ({k:?}) was forwarded");
        }
    }

    /// Pin the release key by name as well as through
    /// `HostShortcut::ALL`, the way F8 is: the shortcut is documented
    /// in docs/configuration.md and in the menu, and a silent change
    /// would leave both lying.
    #[test]
    fn the_release_key_is_f9() {
        assert_eq!(HostShortcut::ReleasePointer.key(), egui::Key::F9);
    }

    #[test]
    fn screenshot_key_is_not_forwarded() {
        // F8 became a shortcut after the original exclusion list was
        // written and was forwarded to the guest (#481). Pin it by
        // name, not just through HostShortcut::ALL.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                key(egui::Key::F8, egui::Key::F8, true, false),
                key(egui::Key::F8, egui::Key::F8, false, false),
            ],
            &mut held,
        );
        assert!(events.is_empty());
        assert!(held.release_all().is_empty());
    }

    #[test]
    fn non_shortcut_function_key_is_forwarded() {
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                key(egui::Key::F7, egui::Key::F7, true, false),
                key(egui::Key::F7, egui::Key::F7, false, false),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x41), (false, 0xC1)]);
    }

    #[test]
    fn cmd_chord_is_not_forwarded() {
        // Cmd+Q, as captured in #480: Q down and up, both with Cmd
        // held. The guest used to see a bare `q`.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[cmd_key(egui::Key::Q, true), cmd_key(egui::Key::Q, false)],
            &mut held,
        );
        assert!(events.is_empty());
        assert!(held.release_all().is_empty());
    }

    #[test]
    fn cmd_released_before_chord_key_withholds_the_release() {
        // Cmd+W, letting go of Cmd first: the W release arrives with
        // no modifiers but must still be withheld, because its press
        // never reached the guest.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                cmd_key(egui::Key::W, true),
                key(egui::Key::W, egui::Key::W, false, false),
            ],
            &mut held,
        );
        assert!(events.is_empty());

        // The next, ordinary W is forwarded as a full key stroke.
        let events = translate_key_events(
            &[
                key(egui::Key::W, egui::Key::W, true, false),
                key(egui::Key::W, egui::Key::W, false, false),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x11), (false, 0x91)]);
    }

    #[test]
    fn cmd_copy_release_is_not_forwarded() {
        // egui-winit turns the Cmd+C press into Event::Copy, so only
        // the release reaches us as a key event. Cmd+C is the host's
        // copy, not a chord for the guest.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                egui::Event::ModifiersChanged(CMD),
                egui::Event::Copy,
                cmd_key(egui::Key::C, false),
            ],
            &mut held,
        );
        assert!(events.is_empty());
        assert!(held.release_all().is_empty());
    }

    #[test]
    fn cmd_copy_with_cmd_released_first_is_not_forwarded() {
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                egui::Event::ModifiersChanged(CMD),
                egui::Event::Copy,
                egui::Event::ModifiersChanged(egui::Modifiers::default()),
                key(egui::Key::C, egui::Key::C, false, false),
            ],
            &mut held,
        );
        assert!(events.is_empty());
    }

    #[test]
    fn ctrl_clipboard_chords_reach_the_guest() {
        // Ctrl+C, Ctrl+X and Ctrl+V as egui-winit reports them off
        // macOS: Ctrl changes, the press becomes a clipboard event, and
        // only the release is a key event (#494). Ctrl itself is
        // forwarded by `RyllApp::handle_input`.
        for (event, k, codes) in [
            (
                egui::Event::Copy,
                egui::Key::C,
                [(true, 0x2E), (false, 0xAE)],
            ),
            (
                egui::Event::Cut,
                egui::Key::X,
                [(true, 0x2D), (false, 0xAD)],
            ),
            (
                egui::Event::Paste("host clipboard".to_string()),
                egui::Key::V,
                [(true, 0x2F), (false, 0xAF)],
            ),
        ] {
            let mut held = HeldKeys::default();
            let events = translate_key_events(
                &[
                    egui::Event::ModifiersChanged(CTRL),
                    event.clone(),
                    key_with(k, k, false, CTRL),
                ],
                &mut held,
            );
            // Only the chord key: the pasted text is the host's
            // clipboard and is never typed.
            assert_eq!(wire(events), codes.to_vec(), "{event:?}");
            assert!(held.release_all().is_empty(), "{event:?}");
        }
    }

    #[test]
    fn ctrl_clipboard_chord_auto_repeat_is_forwarded() {
        // Each auto-repeat of a held Ctrl+C is another Event::Copy, and
        // repeats C in the guest as a held key would.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                egui::Event::ModifiersChanged(CTRL),
                egui::Event::Copy,
                egui::Event::Copy,
                egui::Event::Copy,
                key_with(egui::Key::C, egui::Key::C, false, CTRL),
            ],
            &mut held,
        );
        assert_eq!(
            wire(events),
            vec![(true, 0x2E), (true, 0x2E), (true, 0x2E), (false, 0xAE)]
        );
    }

    #[test]
    fn ctrl_clipboard_chord_with_ctrl_released_first_pairs_up() {
        // The press is judged by the modifiers when it happened, not
        // when the key comes up; the next Ctrl+C must still work.
        let mut held = HeldKeys::default();
        let sequence = [
            egui::Event::ModifiersChanged(CTRL),
            egui::Event::Copy,
            egui::Event::ModifiersChanged(egui::Modifiers::default()),
            key(egui::Key::C, egui::Key::C, false, false),
        ];
        let first = translate_key_events(&sequence, &mut held);
        let second = translate_key_events(&sequence, &mut held);
        assert_eq!(wire(first), vec![(true, 0x2E), (false, 0xAE)]);
        assert_eq!(wire(second), vec![(true, 0x2E), (false, 0xAE)]);
    }

    #[test]
    fn ctrl_clipboard_chord_on_moved_layout_releases_what_was_sent() {
        // On Dvorak, logical C is the physical I key. egui-winit
        // matches the chord on the logical key; the press is sent as
        // the US-QWERTY C position and the release must undo exactly
        // that, not release I.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                egui::Event::ModifiersChanged(CTRL),
                egui::Event::Copy,
                key_with(egui::Key::C, egui::Key::I, false, CTRL),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x2E), (false, 0xAE)]);
        assert!(held.release_all().is_empty());
    }

    #[test]
    fn windows_insert_and_delete_clipboard_chords() {
        // Windows only: Shift+Delete is a Cut and Shift+Insert a
        // Paste, told apart from Ctrl+X / Ctrl+V by Ctrl not being
        // held.
        let shift = egui::Modifiers {
            shift: true,
            ..Default::default()
        };
        for (event, k) in [
            (egui::Event::Cut, egui::Key::Delete),
            (egui::Event::Paste("x".to_string()), egui::Key::Insert),
        ] {
            let (down, up) = egui_key_to_logical(k)
                .and_then(scancode_for_logical_key)
                .unwrap();
            let mut held = HeldKeys::default();
            let events = translate_key_events(
                &[
                    egui::Event::ModifiersChanged(shift),
                    event.clone(),
                    key_with(k, k, false, shift),
                ],
                &mut held,
            );
            assert_eq!(wire(events), vec![(true, down), (false, up)], "{event:?}");
        }

        // Ctrl+Insert arrives exactly like Ctrl+C, so it is sent as
        // Ctrl+C. The release must still pair with it.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                egui::Event::ModifiersChanged(CTRL),
                egui::Event::Copy,
                key_with(egui::Key::Insert, egui::Key::Insert, false, CTRL),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x2E), (false, 0xAE)]);
    }

    #[test]
    fn ctrl_v_with_empty_host_clipboard_is_sent_on_release() {
        // With no text on the host clipboard egui-winit reports nothing
        // for the Ctrl+V press. The guest's own clipboard may still
        // hold something, so the stroke is sent when V comes up.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                egui::Event::ModifiersChanged(CTRL),
                key_with(egui::Key::V, egui::Key::V, false, CTRL),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x2F), (false, 0xAF)]);
    }

    #[test]
    fn consumed_paste_shortcut_release_is_withheld() {
        // ryll consumed Ctrl+Alt+V as paste-as-keystrokes and did not
        // forward that frame. The V release that follows must not
        // reach the guest, whichever modifier is let go first.
        let ctrl_alt = egui::Modifiers { alt: true, ..CTRL };
        for release_mods in [ctrl_alt, CTRL, egui::Modifiers::default()] {
            let mut held = HeldKeys::default();
            held.withhold_paste_release();
            let events = translate_key_events(
                &[key_with(egui::Key::V, egui::Key::V, false, release_mods)],
                &mut held,
            );
            assert!(events.is_empty(), "{release_mods:?}");
        }
    }

    #[test]
    fn ctrl_alt_v_with_empty_host_clipboard_is_not_forwarded() {
        // Ctrl+Alt+V is ryll's own paste shortcut. With no text on the
        // host clipboard egui-winit reports nothing for the press, and
        // the release must not be mistaken for the guest's Ctrl+V.
        let ctrl_alt = egui::Modifiers { alt: true, ..CTRL };
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                egui::Event::ModifiersChanged(ctrl_alt),
                key_with(egui::Key::V, egui::Key::V, false, ctrl_alt),
            ],
            &mut held,
        );
        assert!(events.is_empty());
    }

    #[test]
    fn clipboard_chord_after_untranslated_frame_sees_its_modifiers() {
        // Ctrl went down in a frame whose events ryll never translated
        // (a dialog was open), so no ModifiersChanged reaches
        // translate_key_events before the Ctrl+C press.
        let mut held = HeldKeys::default();
        held.end_frame(CTRL);
        let events = translate_key_events(
            &[
                egui::Event::Copy,
                key_with(egui::Key::C, egui::Key::C, false, CTRL),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x2E), (false, 0xAE)]);
    }

    #[test]
    fn focus_loss_forgets_modifiers() {
        // egui-winit clears its modifiers on focus loss without a
        // ModifiersChanged; the tracked copy must follow.
        let mut held = HeldKeys::default();
        translate_key_events(
            &[
                egui::Event::ModifiersChanged(CTRL),
                egui::Event::WindowFocused(false),
            ],
            &mut held,
        );
        assert_eq!(held.modifiers, egui::Modifiers::default());
    }

    #[test]
    fn modifier_events_follow_the_change_in_state() {
        let ctrl_shift = egui::Modifiers {
            shift: true,
            ..CTRL
        };
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        let none = egui::Modifiers::default();
        assert_eq!(
            wire(modifier_events(none, ctrl_shift)),
            vec![(true, 0x1D), (true, 0x2A)]
        );
        assert_eq!(
            wire(modifier_events(ctrl_shift, alt)),
            vec![(false, 0x9D), (false, 0xAA), (true, 0x38)]
        );
        assert!(modifier_events(alt, alt).is_empty());
        // Releasing everything, as RyllApp::release_guest_keys does.
        let all = egui::Modifiers {
            alt: true,
            ..ctrl_shift
        };
        assert_eq!(
            wire(modifier_events(all, none)),
            vec![(false, 0x9D), (false, 0xAA), (false, 0xB8)]
        );
    }

    #[test]
    fn paste_shortcut_is_seen_as_a_paste_event() {
        let ctrl_alt = egui::Modifiers { alt: true, ..CTRL };
        let paste = [egui::Event::Paste("text".to_string())];
        let v_press = [key_with(egui::Key::V, egui::Key::V, true, ctrl_alt)];
        // Off macOS egui-winit reports the press as Event::Paste.
        assert!(paste_shortcut_pressed(ctrl_alt, &paste));
        // On macOS Ctrl is not the command modifier, so V is a key.
        assert!(paste_shortcut_pressed(ctrl_alt, &v_press));
        // Ctrl+V on its own is the guest's.
        assert!(!paste_shortcut_pressed(CTRL, &paste));
        assert!(!paste_shortcut_pressed(ctrl_alt, &[]));
    }

    #[test]
    fn focus_loss_releases_a_clipboard_chord_key() {
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                egui::Event::ModifiersChanged(CTRL),
                egui::Event::Copy,
                egui::Event::WindowFocused(false),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x2E), (false, 0xAE)]);
    }

    #[test]
    fn key_held_before_cmd_is_still_released() {
        // A is held and forwarded, then Cmd goes down. A's
        // auto-repeat and release now carry Cmd. The repeat is a host
        // chord and is withheld, but the guest holds A and must be told
        // when it comes up.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                key(egui::Key::A, egui::Key::A, true, false),
                cmd_key(egui::Key::A, true),
                cmd_key(egui::Key::A, false),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x1E), (false, 0x9E)]);
    }

    #[test]
    fn repeat_is_forwarded_again_once_cmd_is_released() {
        // A is held, Cmd goes down and comes back up while A stays
        // held. The repeat under Cmd is withheld; the next one, with
        // Cmd up, is a plain auto-repeat again and reaches the guest.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                key(egui::Key::A, egui::Key::A, true, false),
                cmd_key(egui::Key::A, true),
                key(egui::Key::A, egui::Key::A, true, true),
                key(egui::Key::A, egui::Key::A, false, false),
            ],
            &mut held,
        );
        assert_eq!(
            wire(events),
            vec![(true, 0x1E), (true, 0x1E), (false, 0x9E)]
        );
    }

    #[test]
    fn suppressed_press_without_release_does_not_eat_next_stroke() {
        // A Cmd chord press whose release never reaches ryll (Cmd+Tab
        // hands the release to another app) must not cause the next
        // ordinary stroke of that key to be dropped or half-sent.
        let mut held = HeldKeys::default();
        let events = translate_key_events(
            &[
                cmd_key(egui::Key::Tab, true),
                key(egui::Key::Tab, egui::Key::Tab, true, false),
                key(egui::Key::Tab, egui::Key::Tab, false, false),
            ],
            &mut held,
        );
        assert_eq!(wire(events), vec![(true, 0x0F), (false, 0x8F)]);
    }

    // ── Key log for bug reports (#536) ──────────────────────────────

    /// The outcome and scancodes of each logged entry, oldest first.
    fn logged(held: &HeldKeys) -> Vec<(KeyLogEvent, KeyOutcome, Vec<u32>)> {
        held.snapshot()
            .recent_events
            .iter()
            .map(|e| (e.event, e.outcome, e.sent.as_slice().to_vec()))
            .collect()
    }

    #[test]
    fn key_log_records_each_key_event_and_its_scancodes() {
        let mut held = HeldKeys::default();
        translate_key_events(
            &[
                key(egui::Key::Slash, egui::Key::Slash, true, false),
                key(egui::Key::Slash, egui::Key::Slash, true, true),
                key(egui::Key::Slash, egui::Key::Slash, false, false),
                key(egui::Key::F12, egui::Key::F12, true, false),
                key(egui::Key::F13, egui::Key::F13, true, false),
            ],
            &mut held,
        );
        assert_eq!(
            logged(&held),
            vec![
                (KeyLogEvent::Key, KeyOutcome::Forwarded, vec![0x35]),
                (KeyLogEvent::Key, KeyOutcome::Repeat, vec![0x35]),
                (KeyLogEvent::Key, KeyOutcome::Forwarded, vec![0xB5]),
                (KeyLogEvent::Key, KeyOutcome::HostShortcut, vec![]),
                (KeyLogEvent::Key, KeyOutcome::Unmapped, vec![]),
            ]
        );
        let first = held.snapshot().recent_events[0];
        assert_eq!(first.key, Some("Slash"));
        assert_eq!(first.physical_key, Some("Slash"));
        assert_eq!(first.pressed, Some(true));
        assert_eq!(first.repeat, Some(false));
        assert_eq!(held.events_seen(), 5);
    }

    #[test]
    fn key_log_shows_a_release_whose_key_differs_from_its_press() {
        // A press and a release that map to different keys leave the
        // first held: the log shows the stray release and the held set
        // shows the key the guest still holds down.
        let mut held = HeldKeys::default();
        translate_key_events(
            &[
                key(egui::Key::Slash, egui::Key::Slash, true, false),
                key(egui::Key::Questionmark, egui::Key::Period, false, false),
            ],
            &mut held,
        );
        let snap = held.snapshot();
        assert_eq!(snap.recent_events[1].outcome, KeyOutcome::UnheldRelease);
        assert_eq!(snap.recent_events[1].key, Some("Questionmark"));
        assert_eq!(snap.recent_events[1].physical_key, Some("Period"));
        assert_eq!(
            snap.held,
            vec![HeldKeyRecord {
                key: "Slash",
                release_scancode: 0xB5
            }]
        );
    }

    #[test]
    fn key_log_records_withheld_cmd_chords_and_modifier_changes() {
        let mut held = HeldKeys::default();
        translate_key_events(
            &[
                egui::Event::ModifiersChanged(CMD),
                cmd_key(egui::Key::Q, true),
                egui::Event::Copy,
            ],
            &mut held,
        );
        assert_eq!(
            logged(&held),
            vec![
                (KeyLogEvent::Modifiers, KeyOutcome::State, vec![]),
                (KeyLogEvent::Key, KeyOutcome::Withheld, vec![]),
                (KeyLogEvent::Copy, KeyOutcome::Withheld, vec![]),
            ]
        );
        let snap = held.snapshot();
        assert!(snap.recent_events[0].modifiers.mac_cmd);
        assert_eq!(snap.withheld, vec!["Q"]);
    }

    #[test]
    fn key_log_records_a_forwarded_clipboard_chord() {
        let mut held = HeldKeys::default();
        translate_key_events(
            &[
                egui::Event::ModifiersChanged(CTRL),
                egui::Event::Copy,
                key_with(egui::Key::C, egui::Key::C, false, CTRL),
            ],
            &mut held,
        );
        assert_eq!(
            logged(&held),
            vec![
                (KeyLogEvent::Modifiers, KeyOutcome::State, vec![]),
                (KeyLogEvent::Copy, KeyOutcome::Forwarded, vec![0x2E]),
                (KeyLogEvent::Key, KeyOutcome::Forwarded, vec![0xAE]),
            ]
        );
    }

    #[test]
    fn key_log_records_each_key_released_on_focus_loss() {
        let mut held = HeldKeys::default();
        translate_key_events(
            &[
                key(egui::Key::A, egui::Key::A, true, false),
                egui::Event::WindowFocused(false),
            ],
            &mut held,
        );
        assert_eq!(
            logged(&held),
            vec![
                (KeyLogEvent::Key, KeyOutcome::Forwarded, vec![0x1E]),
                (KeyLogEvent::FocusLost, KeyOutcome::State, vec![]),
                (KeyLogEvent::ReleaseAll, KeyOutcome::Forwarded, vec![0x9E]),
            ]
        );
        assert_eq!(held.snapshot().recent_events[2].key, Some("A"));
        assert!(held.snapshot().held.is_empty());
    }

    #[test]
    fn key_log_records_release_all_outside_translation() {
        // `RyllApp::release_guest_keys` calls this as a dialog opens; in
        // the stuck `/` report that was the only release the key got.
        let mut held = HeldKeys::default();
        translate_key_events(
            &[key(egui::Key::Slash, egui::Key::Slash, true, false)],
            &mut held,
        );
        held.release_all();
        let snap = held.snapshot();
        assert_eq!(snap.recent_events[1].event, KeyLogEvent::ReleaseAll);
        assert_eq!(snap.recent_events[1].key, Some("Slash"));
        assert_eq!(snap.recent_events[1].sent.as_slice(), &[0xB5]);
    }

    #[test]
    fn key_log_ignores_events_that_are_not_about_the_keyboard() {
        let mut held = HeldKeys::default();
        translate_key_events(
            &[
                egui::Event::PointerMoved(egui::pos2(1.0, 2.0)),
                egui::Event::Text("a".to_string()),
                egui::Event::WindowFocused(true),
            ],
            &mut held,
        );
        assert_eq!(held.events_seen(), 0);
    }

    #[test]
    fn key_log_keeps_the_most_recent_entries() {
        let mut held = HeldKeys::default();
        let stroke = [
            key(egui::Key::A, egui::Key::A, true, false),
            key(egui::Key::A, egui::Key::A, false, false),
        ];
        for _ in 0..KEY_LOG_CAPACITY {
            translate_key_events(&stroke, &mut held);
        }
        let snap = held.snapshot();
        assert_eq!(snap.recent_events.len(), KEY_LOG_CAPACITY);
        assert_eq!(snap.events_seen, 2 * KEY_LOG_CAPACITY as u64);
        assert_eq!(snap.recent_events.last().unwrap().sent.as_slice(), &[0x9E]);
    }

    #[test]
    fn key_log_times_are_since_the_session_start() {
        let start = Instant::now() - std::time::Duration::from_secs(100);
        let mut held = HeldKeys::new(start);
        translate_key_events(&[key(egui::Key::A, egui::Key::A, true, false)], &mut held);
        let at = held.snapshot().recent_events[0].at_secs;
        assert!((100.0..200.0).contains(&at), "at_secs = {at}");
    }

    fn wheel(unit: egui::MouseWheelUnit, y: f32, phase: egui::TouchPhase) -> egui::Event {
        egui::Event::MouseWheel {
            unit,
            delta: egui::vec2(0.0, y),
            phase,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::default(),
        }
    }

    fn line(y: f32) -> egui::Event {
        wheel(egui::MouseWheelUnit::Line, y, egui::TouchPhase::Move)
    }

    fn points(y: f32) -> egui::Event {
        wheel(egui::MouseWheelUnit::Point, y, egui::TouchPhase::Move)
    }

    #[test]
    fn wheel_notch_is_one_click() {
        // One notch is one click however many frames follow it (#527).
        let mut acc = WheelAccumulator::default();
        assert_eq!(acc.clicks(&[line(1.0)], 600.0), 1);
        assert_eq!(acc.clicks(&[], 600.0), 0);
        assert_eq!(acc.clicks(&[], 600.0), 0);
        assert_eq!(acc.clicks(&[line(-1.0)], 600.0), -1);
        assert_eq!(acc.clicks(&[line(1.0), line(1.0), line(1.0)], 600.0), 3);
    }

    #[test]
    fn trackpad_points_accumulate_across_frames() {
        // Ten frames of 6 points are 60 points: one click once 40 is
        // reached, with the 20 left over carried, not lost or rounded up.
        let mut acc = WheelAccumulator::default();
        let sent: Vec<i32> = (0..10).map(|_| acc.clicks(&[points(6.0)], 600.0)).collect();
        assert_eq!(sent.iter().sum::<i32>(), 1);
        assert_eq!(sent.iter().position(|&c| c != 0), Some(6));
        assert_eq!(acc.clicks(&[points(24.0)], 600.0), 1);
        // Small deltas below the old 0.5-point threshold still count.
        let mut acc = WheelAccumulator::default();
        let sent: i32 = (0..110).map(|_| acc.clicks(&[points(-0.4)], 600.0)).sum();
        assert_eq!(sent, -1);
    }

    #[test]
    fn reversing_cancels_unsent_scroll() {
        let mut acc = WheelAccumulator::default();
        assert_eq!(acc.clicks(&[points(30.0)], 600.0), 0);
        assert_eq!(acc.clicks(&[points(-30.0)], 600.0), 0);
        assert_eq!(acc.clicks(&[points(-30.0)], 600.0), 0);
        assert_eq!(acc.clicks(&[points(-20.0)], 600.0), -1);
    }

    #[test]
    fn new_gesture_drops_the_last_ones_remainder() {
        let mut acc = WheelAccumulator::default();
        assert_eq!(acc.clicks(&[points(35.0)], 600.0), 0);
        let start = wheel(egui::MouseWheelUnit::Point, 10.0, egui::TouchPhase::Start);
        assert_eq!(acc.clicks(&[start], 600.0), 0);
        assert_eq!(acc.clicks(&[points(32.0)], 600.0), 1);
    }

    #[test]
    fn reset_drops_unsent_scroll() {
        let mut acc = WheelAccumulator::default();
        assert_eq!(acc.clicks(&[points(35.0)], 600.0), 0);
        acc.reset();
        assert_eq!(acc.clicks(&[points(10.0)], 600.0), 0);
    }

    #[test]
    fn horizontal_scroll_is_ignored() {
        let mut acc = WheelAccumulator::default();
        let sideways = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(5.0, 0.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::default(),
        };
        assert_eq!(acc.clicks(&[sideways], 600.0), 0);
        assert_eq!(acc.clicks(&[line(1.0)], 600.0), 1);
    }

    #[test]
    fn modified_scroll_stays_vertical() {
        // egui turns Shift+wheel into horizontal scroll and Ctrl+wheel into
        // zoom; the guest wants the vertical click with the modifier held.
        let mut acc = WheelAccumulator::default();
        for modifiers in [egui::Modifiers::SHIFT, egui::Modifiers::CTRL] {
            let event = egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -1.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers,
            };
            assert_eq!(acc.clicks(&[event], 600.0), -1);
        }
    }

    #[test]
    fn page_steps_scale_and_are_capped() {
        let mut acc = WheelAccumulator::default();
        let page = wheel(egui::MouseWheelUnit::Page, 1.0, egui::TouchPhase::Move);
        // 200 points is 5 clicks.
        assert_eq!(acc.clicks(std::slice::from_ref(&page), 200.0), 5);
        // 2000 points would be 50; the excess is dropped, not carried.
        assert_eq!(
            acc.clicks(&[page], 2000.0),
            shakenfist_spice_renderer::MAX_WHEEL_CLICKS_PER_FRAME
        );
        assert_eq!(acc.clicks(&[], 2000.0), 0);
    }

    #[test]
    fn other_events_are_ignored() {
        let mut acc = WheelAccumulator::default();
        let events = [
            egui::Event::PointerMoved(egui::pos2(1.0, 2.0)),
            egui::Event::Text("a".to_string()),
        ];
        assert_eq!(acc.clicks(&events, 600.0), 0);
    }
}
