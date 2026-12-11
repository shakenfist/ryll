//! Reading the host keyboard's lock state, per platform.
//!
//! The SPICE inputs channel tells the guest which locks are lit on the
//! client's keyboard, and the server toggles each one that differs
//! from its own record. ryll used to assert a fixed answer at every
//! connect -- Num Lock on, Caps and Scroll off -- which overwrote the
//! guest's locks with a guess about the client (#523). spice-gtk reads
//! the real state instead, and sends it again whenever its window
//! takes keyboard focus, so that Caps Lock pressed while another host
//! application had the keyboard carries over.
//!
//! winit reports key events and the Shift / Ctrl / Alt / Super
//! modifiers, but not which locks are on, so each platform needs its
//! own query. All of them are answered with the libraries winit
//! already links through eframe, so this adds no third-party code to
//! the build:
//!
//! | Platform | Query | Covers |
//! |----------|-------|--------|
//! | X11 (and XWayland) | `XkbGetIndicatorState` via `x11-dl` | all three |
//! | Windows | `GetKeyState` via `windows-sys` | all three |
//! | macOS | `NSEvent` modifier flags via `objc2-app-kit` | Caps Lock (Macs have no Num or Scroll Lock) |
//! | Wayland, anything else | none | nothing: reports `None` |
//!
//! Every path returns `Option<LockKeys>`, and `None` means "could not
//! find out", which the renderer answers with the old fixed
//! assertion. That is deliberate: a wrong answer inverts a lock in the
//! guest, so not answering is strictly better than guessing.
//!
//! Wayland has the state -- `wl_keyboard.modifiers` carries a locked
//! mask -- but winit does not surface it, so a native Wayland session
//! reports `None` and behaves as ryll always has. Under XWayland the
//! X11 path answers, because XWayland tracks the compositor's locks.

use shakenfist_spice_renderer::LockKeys;

/// The host keyboard's lock state, or `None` if this platform cannot
/// say.
///
/// Called at connect and whenever the window takes keyboard focus, so
/// it must be cheap and must never panic: a platform query that fails
/// is a `None`, not an error to propagate.
///
/// Call it from the UI thread, and hand the answer to a connection
/// thread rather than asking from there. Windows' `GetKeyState`
/// reports the calling thread's view of the keyboard, AppKit expects
/// the main thread, and the X11 connection is opened per thread.
pub fn host_lock_keys() -> Option<LockKeys> {
    platform::host_lock_keys()
}

#[cfg(all(
    unix,
    not(target_os = "macos"),
    not(target_os = "android"),
    feature = "gui"
))]
mod platform {
    use std::cell::OnceCell;

    use shakenfist_spice_renderer::LockKeys;
    use tracing::debug;
    use x11_dl::xlib::{Display, Xlib};

    /// XKB indicator mask bits, as `XkbGetIndicatorState` returns
    /// them. These are the positions the standard xkb keycodes files
    /// give the three locks, a convention rather than a guarantee: a
    /// keymap that numbered its indicators differently would be
    /// misread here.
    const CAPS_LOCK_BIT: u32 = 1 << 0;
    const NUM_LOCK_BIT: u32 = 1 << 1;
    const SCROLL_LOCK_BIT: u32 = 1 << 2;

    /// `XkbUseCoreKbd`: ask about whichever keyboard is the core one,
    /// rather than naming a device.
    const XKB_USE_CORE_KBD: u32 = 0x0100;

    /// An X connection, opened at most once per thread.
    ///
    /// Opening one per query would be a round trip and a file
    /// descriptor every time the window takes focus. The connection is
    /// never closed: it lives as long as the thread, which is the UI
    /// thread, like winit's own. `None` once an attempt has failed,
    /// which is the Wayland and headless case, so the failure is not
    /// retried on every focus change.
    ///
    /// Per thread because an Xlib `Display` may only be shared between
    /// threads after `XInitThreads`. winit calls it when it runs on
    /// X11, but in a Wayland session this can still reach XWayland
    /// with nobody having called it. The raw pointer keeps this
    /// `!Send`, so the compiler holds that line.
    struct XConnection {
        xlib: Xlib,
        display: *mut Display,
    }

    thread_local! {
        static CONNECTION: OnceCell<Option<XConnection>> = const { OnceCell::new() };
    }

    fn with_connection<T>(f: impl FnOnce(&XConnection) -> Option<T>) -> Option<T> {
        CONNECTION.with(|cell| {
            cell.get_or_init(|| {
                // `Xlib::open` dlopens libX11, which is absent on a
                // system with no X client libraries at all.
                let xlib = match Xlib::open() {
                    Ok(xlib) => xlib,
                    Err(e) => {
                        debug!("lock keys: no libX11 ({}); locks unknown", e);
                        return None;
                    }
                };
                // Safety: a null name asks for $DISPLAY, and the
                // result is checked for null below.
                let display = unsafe { (xlib.XOpenDisplay)(std::ptr::null()) };
                if display.is_null() {
                    debug!("lock keys: no X display; locks unknown");
                    return None;
                }
                Some(XConnection { xlib, display })
            })
            .as_ref()
            .and_then(f)
        })
    }

    pub(super) fn host_lock_keys() -> Option<LockKeys> {
        with_connection(|conn| {
            let mut state: u32 = 0;
            // Safety: `display` came from a successful XOpenDisplay on
            // this thread and is only used on it; `state` is a valid
            // out pointer for the call's lifetime.
            let ok = unsafe {
                (conn.xlib.XkbGetIndicatorState)(conn.display, XKB_USE_CORE_KBD, &mut state)
            };
            // Xlib returns Success (0) on success.
            if ok != 0 {
                debug!(
                    "lock keys: XkbGetIndicatorState failed ({}); locks unknown",
                    ok
                );
                return None;
            }
            Some(locks_from_indicator_state(state))
        })
    }

    /// Split out from the FFI call so the bit positions, which are
    /// the part that can be wrong without anything failing, are
    /// testable without an X server.
    fn locks_from_indicator_state(state: u32) -> LockKeys {
        LockKeys {
            caps_lock: state & CAPS_LOCK_BIT != 0,
            num_lock: state & NUM_LOCK_BIT != 0,
            scroll_lock: state & SCROLL_LOCK_BIT != 0,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The indicator positions, checked against a real X server:
        /// with Num Lock on and the others off, `xset q` on the
        /// development host reported `LED mask: 00000002` and
        /// `00: Caps Lock: off  01: Num Lock: on  02: Scroll Lock:
        /// off`, and this query reported the same. Toggling Caps Lock
        /// there moved both together, which is where these constants
        /// come from.
        #[test]
        fn the_indicator_bits_match_a_real_x_server() {
            assert_eq!(locks_from_indicator_state(0x0), LockKeys::default());
            assert_eq!(
                locks_from_indicator_state(0x2),
                LockKeys {
                    num_lock: true,
                    ..Default::default()
                },
                "LED mask 0x2 is Num Lock alone"
            );
            assert_eq!(
                locks_from_indicator_state(0x1),
                LockKeys {
                    caps_lock: true,
                    ..Default::default()
                },
                "LED mask 0x1 is Caps Lock alone"
            );
            assert_eq!(
                locks_from_indicator_state(0x4),
                LockKeys {
                    scroll_lock: true,
                    ..Default::default()
                },
                "LED mask 0x4 is Scroll Lock alone"
            );
            assert_eq!(
                locks_from_indicator_state(0x5),
                LockKeys {
                    caps_lock: true,
                    scroll_lock: true,
                    ..Default::default()
                }
            );
        }

        /// The indicators above bit 2 are Compose, Kana, Sleep and
        /// the rest, which say nothing about the three locks.
        #[test]
        fn other_indicators_are_ignored() {
            assert_eq!(
                locks_from_indicator_state(0xFFFF_FFF8),
                LockKeys::default(),
                "no lock is on, whatever else the keyboard lights"
            );
        }
    }
}

#[cfg(all(target_os = "windows", feature = "gui"))]
mod platform {
    use shakenfist_spice_renderer::LockKeys;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL,
    };

    /// `GetKeyState` returns the toggle state of a lock key in the low
    /// bit, and whether the key is physically down in the high bit.
    const TOGGLED: i16 = 0x0001;

    fn lit(vk: i32) -> bool {
        // Safety: GetKeyState takes a virtual-key code and touches no
        // memory of ours.
        (unsafe { GetKeyState(vk) } & TOGGLED) != 0
    }

    pub(super) fn host_lock_keys() -> Option<LockKeys> {
        Some(LockKeys {
            caps_lock: lit(VK_CAPITAL as i32),
            num_lock: lit(VK_NUMLOCK as i32),
            scroll_lock: lit(VK_SCROLL as i32),
        })
    }
}

#[cfg(all(target_os = "macos", feature = "gui"))]
mod platform {
    use objc2_app_kit::{NSEvent, NSEventModifierFlags};
    use shakenfist_spice_renderer::LockKeys;

    pub(super) fn host_lock_keys() -> Option<LockKeys> {
        // `modifierFlags` is the current state, not an event's. AppKit
        // wants the main thread, which is where this is called from.
        let flags = unsafe { NSEvent::modifierFlags_class() };
        Some(LockKeys {
            caps_lock: flags.contains(NSEventModifierFlags::NSEventModifierFlagCapsLock),
            // A Mac keyboard has neither, and reporting them as off is
            // the truth about that keyboard rather than a guess.
            num_lock: false,
            scroll_lock: false,
        })
    }
}

/// Every other configuration: a headless build with no `gui` feature,
/// Android, or a platform with no query implemented. The locks are
/// unknown, and the inputs channel asserts what ryll always did.
#[cfg(not(any(
    all(
        unix,
        not(target_os = "macos"),
        not(target_os = "android"),
        feature = "gui"
    ),
    all(target_os = "windows", feature = "gui"),
    all(target_os = "macos", feature = "gui")
)))]
mod platform {
    use shakenfist_spice_renderer::LockKeys;

    pub(super) fn host_lock_keys() -> Option<LockKeys> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The query must answer, or decline to, without panicking,
    /// whatever the test machine is: CI runs this on a Linux container
    /// with no X display, a Windows runner and a macOS runner.
    #[test]
    fn the_query_never_panics() {
        let first = host_lock_keys();
        // And it is stable across calls, which is what makes caching
        // the connection safe.
        let second = host_lock_keys();
        assert_eq!(
            first.is_some(),
            second.is_some(),
            "the platform should not change its mind about whether it can answer"
        );
    }
}

#[cfg(test)]
mod manual_probe {
    /// Prints what this machine reports, for a manual check against
    /// the keyboard's own LEDs. Ignored, because the answer depends on
    /// the machine and on which locks happen to be on.
    #[test]
    #[ignore = "manual: run with --ignored --nocapture against a real display"]
    fn print_host_lock_keys() {
        println!("host_lock_keys() = {:?}", super::host_lock_keys());
    }
}
