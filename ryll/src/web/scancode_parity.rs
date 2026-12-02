//! The browser's scancode table, checked against the renderer's.
//!
//! `ryll/src/web/assets/app.js` holds a hand-written port of
//! [`scancode_for_logical_key`], because a browser has no way to call
//! it: the page maps `KeyboardEvent.code` to a scancode itself and
//! sends the number. Two tables, one of them in another language,
//! with nothing comparing them -- and the last time they drifted,
//! every extended key was dead in web mode.
//!
//! This module is the comparison. It is `#[cfg(test)]` in its
//! entirety, and lives beside the relay that consumes those
//! scancodes rather than inside it, because what it tests is the
//! asset rather than the relay.
//!
//! [`scancode_for_logical_key`]: shakenfist_spice_renderer::channels::inputs::scancode_for_logical_key

use std::collections::{BTreeMap, BTreeSet, HashMap};

use shakenfist_spice_renderer::channels::inputs::{
    scancode_for_logical_key, Direction, LogicalKey, NavKey, PunctKey, WSKey,
};
use shakenfist_spice_renderer::make_scancode;

/// Every `KeyboardEvent.code` in `app.js`'s `SCANCODE_TABLE` that
/// the renderer's `LogicalKey` table also names, and the key it
/// means.
///
/// This is a classification of browser key *names*, not a third
/// copy of the scancodes: the numbers still live in exactly two
/// places, and the tests below assert those two agree. Its other
/// job is to be exhaustive, so a code added to `app.js` without a
/// decision about which side owns it fails
/// `app_js_table_is_fully_classified` rather than going
/// unchecked.
fn browser_codes_with_a_logical_key() -> Vec<(&'static str, LogicalKey)> {
    let mut out: Vec<(&'static str, LogicalKey)> = Vec::new();

    for (code, letter) in [
        ("KeyA", 'A'),
        ("KeyB", 'B'),
        ("KeyC", 'C'),
        ("KeyD", 'D'),
        ("KeyE", 'E'),
        ("KeyF", 'F'),
        ("KeyG", 'G'),
        ("KeyH", 'H'),
        ("KeyI", 'I'),
        ("KeyJ", 'J'),
        ("KeyK", 'K'),
        ("KeyL", 'L'),
        ("KeyM", 'M'),
        ("KeyN", 'N'),
        ("KeyO", 'O'),
        ("KeyP", 'P'),
        ("KeyQ", 'Q'),
        ("KeyR", 'R'),
        ("KeyS", 'S'),
        ("KeyT", 'T'),
        ("KeyU", 'U'),
        ("KeyV", 'V'),
        ("KeyW", 'W'),
        ("KeyX", 'X'),
        ("KeyY", 'Y'),
        ("KeyZ", 'Z'),
    ] {
        out.push((code, LogicalKey::Letter(letter)));
    }

    for (code, digit) in [
        ("Digit0", 0),
        ("Digit1", 1),
        ("Digit2", 2),
        ("Digit3", 3),
        ("Digit4", 4),
        ("Digit5", 5),
        ("Digit6", 6),
        ("Digit7", 7),
        ("Digit8", 8),
        ("Digit9", 9),
    ] {
        out.push((code, LogicalKey::Digit(digit)));
    }

    for (code, n) in [
        ("F1", 1),
        ("F2", 2),
        ("F3", 3),
        ("F4", 4),
        ("F5", 5),
        ("F6", 6),
        ("F7", 7),
        ("F8", 8),
        ("F9", 9),
        ("F10", 10),
        ("F11", 11),
        ("F12", 12),
    ] {
        out.push((code, LogicalKey::Function(n)));
    }

    for (code, key) in [
        ("Space", WSKey::Space),
        ("Tab", WSKey::Tab),
        ("Enter", WSKey::Enter),
        ("Backspace", WSKey::Backspace),
    ] {
        // An exhaustive match, so adding a `WSKey` variant is a
        // compile error here rather than a key the browser
        // silently cannot send.
        match key {
            WSKey::Space | WSKey::Tab | WSKey::Enter | WSKey::Backspace => {}
        }
        out.push((code, LogicalKey::Whitespace(key)));
    }

    for (code, key) in [
        ("Home", NavKey::Home),
        ("End", NavKey::End),
        ("PageUp", NavKey::PageUp),
        ("PageDown", NavKey::PageDown),
        ("Insert", NavKey::Insert),
        ("Delete", NavKey::Delete),
    ] {
        match key {
            NavKey::Home
            | NavKey::End
            | NavKey::PageUp
            | NavKey::PageDown
            | NavKey::Insert
            | NavKey::Delete => {}
        }
        out.push((code, LogicalKey::Navigation(key)));
    }

    for (code, dir) in [
        ("ArrowUp", Direction::Up),
        ("ArrowDown", Direction::Down),
        ("ArrowLeft", Direction::Left),
        ("ArrowRight", Direction::Right),
    ] {
        match dir {
            Direction::Up | Direction::Down | Direction::Left | Direction::Right => {}
        }
        out.push((code, LogicalKey::Arrow(dir)));
    }

    for (code, key) in [
        ("Minus", PunctKey::Minus),
        ("Equal", PunctKey::Equals),
        ("BracketLeft", PunctKey::OpenBracket),
        ("BracketRight", PunctKey::CloseBracket),
        ("Backslash", PunctKey::Backslash),
        ("Semicolon", PunctKey::Semicolon),
        ("Quote", PunctKey::Quote),
        ("Backquote", PunctKey::Backtick),
        ("Comma", PunctKey::Comma),
        ("Period", PunctKey::Period),
        ("Slash", PunctKey::Slash),
    ] {
        match key {
            PunctKey::Minus
            | PunctKey::Equals
            | PunctKey::OpenBracket
            | PunctKey::CloseBracket
            | PunctKey::Backslash
            | PunctKey::Semicolon
            | PunctKey::Quote
            | PunctKey::Backtick
            | PunctKey::Comma
            | PunctKey::Period
            | PunctKey::Slash => {}
        }
        out.push((code, LogicalKey::Punctuation(key)));
    }

    out.push(("Escape", LogicalKey::Escape));

    out
}

/// Codes `app.js` sends that the renderer's `LogicalKey` table
/// deliberately does not name, with the reason.
///
/// The GUI reaches these keys another way -- egui delivers the
/// modifiers as modifier state riding along with the key event,
/// rather than as keys of their own -- while the browser has to
/// send them as scancodes, which the SPICE inputs channel accepts
/// (see `app.js`'s own comment above the table). Nothing can
/// cross-check their values, so they are listed here to be
/// excluded knowingly rather than by omission.
const BROWSER_ONLY_CODES: &[&str] = &[
    // Modifiers and menu keys: no `LogicalKey` variant exists.
    "CapsLock",
    "ShiftLeft",
    "ShiftRight",
    "ControlLeft",
    "ControlRight",
    "AltLeft",
    "AltRight",
    "MetaLeft",
    "MetaRight",
    "ContextMenu",
    // The 102-key layouts' extra key, which egui does not report.
    "IntlBackslash",
    // The numpad, which egui reports as the digits and
    // punctuation it produces rather than as its own keys.
    "Numpad0",
    "Numpad1",
    "Numpad2",
    "Numpad3",
    "Numpad4",
    "Numpad5",
    "Numpad6",
    "Numpad7",
    "Numpad8",
    "Numpad9",
    "NumpadDecimal",
    "NumpadAdd",
    "NumpadSubtract",
    "NumpadMultiply",
    "NumpadDivide",
    "NumpadEnter",
    // Lock and system keys.
    "NumLock",
    "ScrollLock",
    "Pause",
    "PrintScreen",
];

/// `app.js`'s `SCANCODE_TABLE`, parsed out of the asset the
/// binary embeds.
///
/// Reads `assets::APP_JS` rather than the file on disk, so the
/// test checks the table that actually ships.
fn app_js_scancode_table() -> BTreeMap<String, u32> {
    const OPENER: &str = "const SCANCODE_TABLE = {";
    let js = crate::web::assets::APP_JS;
    let start = js
        .find(OPENER)
        .expect("app.js declares `const SCANCODE_TABLE = {`")
        + OPENER.len();
    let len = js[start..]
        .find("\n    };")
        .expect("app.js's SCANCODE_TABLE is closed by `    };`");
    let body = &js[start..start + len];

    let mut table = BTreeMap::new();
    for line in body.lines() {
        // Strip a trailing line comment before splitting on
        // commas, so a comment's prose cannot be read as entries.
        let code = line.split("//").next().unwrap_or("");
        for entry in code.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (name, value) = entry
                .split_once(':')
                .unwrap_or_else(|| panic!("`{}` is not a `Name: 0xNN` entry", entry));
            let value = value.trim();
            let hex = value
                .strip_prefix("0x")
                .unwrap_or_else(|| panic!("`{}` is not a hex literal", value));
            let parsed = u32::from_str_radix(hex, 16)
                .unwrap_or_else(|e| panic!("`{}` does not parse as hex: {}", value, e));
            assert!(
                table.insert(name.trim().to_string(), parsed).is_none(),
                "`{}` appears twice in SCANCODE_TABLE",
                name.trim()
            );
        }
    }
    table
}

/// The parser above finds every entry and nothing else.
///
/// Without this the two tests below are vacuous: a parser that
/// silently returns an empty table makes "every entry agrees"
/// true. It is also what fails when a key is added to `app.js`
/// and nowhere else -- the new code is neither classified as
/// having a `LogicalKey` nor as browser-only, so someone has to
/// decide which it is.
#[test]
fn app_js_table_is_fully_classified() {
    let table = app_js_scancode_table();
    let mapped = browser_codes_with_a_logical_key();

    let classified: BTreeSet<&str> = mapped
        .iter()
        .map(|(code, _)| *code)
        .chain(BROWSER_ONLY_CODES.iter().copied())
        .collect();

    let parsed: BTreeSet<&str> = table.keys().map(String::as_str).collect();

    let unclassified: Vec<&&str> = parsed.difference(&classified).collect();
    assert!(
        unclassified.is_empty(),
        "app.js sends these codes and nothing checks them: {:?}. Give each one a \
         LogicalKey in browser_codes_with_a_logical_key, or list it in \
         BROWSER_ONLY_CODES with the reason it cannot be cross-checked.",
        unclassified
    );

    let vanished: Vec<&&str> = classified.difference(&parsed).collect();
    assert!(
        vanished.is_empty(),
        "these codes are classified here but no longer in app.js's table: {:?}",
        vanished
    );

    // Belt and braces: a parse that found a plausible table.
    assert_eq!(
        table.len(),
        classified.len(),
        "parsed {} entries but classified {}",
        table.len(),
        classified.len()
    );
}

/// `app.js`'s table and the renderer's agree, through the wire
/// conversion both sides' values pass through.
///
/// The comparison is on `make_scancode`'s output rather than on
/// the raw table values, because the two tables write an extended
/// key differently and both are correct: `app.js` writes Up as
/// `0xE048` (the prefix in the high byte, as keyboard tables
/// normally print it) and the renderer writes it as `0x148` (bit
/// 8 as the "extended" flag). `make_scancode` maps both to the
/// one wire value, `0x48E0`, so comparing wire values is the
/// comparison that matters and the only one that is encoding-blind.
///
/// This is the check the web frontend shipped without. A drift
/// between these two tables left every extended key -- all four
/// arrows, Home, End, PageUp/Down, Insert, Delete and the
/// right-side modifiers -- dead in web mode, because `app.js`
/// held wire values where the renderer holds logical ones, and
/// nothing compared them.
#[test]
fn app_js_scancode_table_matches_the_renderer() {
    let table = app_js_scancode_table();

    for (code, key) in browser_codes_with_a_logical_key() {
        let browser = *table
            .get(code)
            .unwrap_or_else(|| panic!("app.js has no entry for `{}`", code));
        let (press, release) = scancode_for_logical_key(key).unwrap_or_else(|| {
            panic!(
                "the renderer's table has no scancode for {:?}, which `{}` is mapped to",
                key, code
            )
        });

        assert_eq!(
            make_scancode(browser, false),
            press,
            "`{}` ({:?}): app.js's {:#x} presses as {:#x}, the renderer's table presses \
             as {:#x}",
            code,
            key,
            browser,
            make_scancode(browser, false),
            press
        );
        assert_eq!(
            make_scancode(browser, true),
            release,
            "`{}` ({:?}): app.js's {:#x} releases as {:#x}, the renderer's table releases \
             as {:#x}",
            code,
            key,
            browser,
            make_scancode(browser, true),
            release
        );
    }
}

/// Nothing the renderer can map is missing from `app.js`.
///
/// The test above walks the classification, so on its own it
/// would pass happily while a key the GUI can send stayed
/// unreachable in a browser. This walks the renderer's domain
/// instead -- every letter, digit and function number it could
/// name, and every variant of its four key enums -- and requires
/// a browser code for each one it answers for.
///
/// The ranges run past what the table holds today (`F13`,
/// `Digit`s beyond 9) so that widening the renderer's table is
/// caught here rather than in front of a guest.
#[test]
fn every_key_the_renderer_maps_has_a_browser_code() {
    let classified: HashMap<LogicalKey, &str> = browser_codes_with_a_logical_key()
        .into_iter()
        .map(|(code, key)| (key, code))
        .collect();

    let mut candidates: Vec<LogicalKey> = Vec::new();
    for letter in 'A'..='Z' {
        candidates.push(LogicalKey::Letter(letter));
    }
    for digit in 0..=12u8 {
        candidates.push(LogicalKey::Digit(digit));
    }
    for n in 1..=24u8 {
        candidates.push(LogicalKey::Function(n));
    }
    candidates.extend(
        [WSKey::Space, WSKey::Tab, WSKey::Enter, WSKey::Backspace].map(LogicalKey::Whitespace),
    );
    candidates.extend(
        [
            NavKey::Home,
            NavKey::End,
            NavKey::PageUp,
            NavKey::PageDown,
            NavKey::Insert,
            NavKey::Delete,
        ]
        .map(LogicalKey::Navigation),
    );
    candidates.extend(
        [
            Direction::Up,
            Direction::Down,
            Direction::Left,
            Direction::Right,
        ]
        .map(LogicalKey::Arrow),
    );
    candidates.extend(
        [
            PunctKey::Minus,
            PunctKey::Equals,
            PunctKey::OpenBracket,
            PunctKey::CloseBracket,
            PunctKey::Backslash,
            PunctKey::Semicolon,
            PunctKey::Quote,
            PunctKey::Backtick,
            PunctKey::Comma,
            PunctKey::Period,
            PunctKey::Slash,
        ]
        .map(LogicalKey::Punctuation),
    );
    candidates.push(LogicalKey::Escape);

    let mut unreachable_keys = Vec::new();
    for key in candidates {
        if scancode_for_logical_key(key).is_some() && !classified.contains_key(&key) {
            unreachable_keys.push(key);
        }
    }
    assert!(
        unreachable_keys.is_empty(),
        "the renderer maps these keys but no `KeyboardEvent.code` in app.js reaches \
         them, so they are dead in web mode: {:?}",
        unreachable_keys
    );
}
