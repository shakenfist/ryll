//! The client keyboard's lock state, as the inputs channel reports it
//! to the guest.
//!
//! The SPICE inputs channel carries the locks as a bitmask in
//! `KEY_MODIFIERS`, and the server toggles each lock that differs from
//! its own record. That makes the message a statement about the
//! client's physical keyboard, not a request: send the wrong one and
//! the guest's Caps Lock ends up inverted.
//!
//! ryll cannot read the locks itself. egui and winit report key events
//! and the Shift / Ctrl / Alt / Super modifiers, but not which locks
//! are lit, so the answer needs a per-platform query. That query
//! belongs to the frontend -- a browser has
//! `KeyboardEvent.getModifierState`, a headless session has no
//! keyboard at all -- so this crate takes the answer as a value and
//! never looks for it. `None` means "could not find out", which is why
//! [`LockKeys`] is always handled as an `Option`.

use shakenfist_spice_protocol::keyboard_modifiers;

/// Which lock keys are on, on the client's keyboard.
///
/// Absent locks are `false` rather than unknown: a platform that can
/// answer for Caps Lock but has no Num Lock at all, as a Mac does,
/// reports `num_lock: false`, which is the truth about that keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LockKeys {
    pub caps_lock: bool,
    pub num_lock: bool,
    pub scroll_lock: bool,
}

impl LockKeys {
    /// The `KEY_MODIFIERS` bitmask for this state.
    pub fn to_modifiers(self) -> u16 {
        let mut modifiers = 0;
        if self.caps_lock {
            modifiers |= keyboard_modifiers::CAPS_LOCK;
        }
        if self.num_lock {
            modifiers |= keyboard_modifiers::NUM_LOCK;
        }
        if self.scroll_lock {
            modifiers |= keyboard_modifiers::SCROLL_LOCK;
        }
        modifiers
    }

    /// What ryll asserted at every connect before it could read the
    /// host's locks, and still asserts when the platform cannot say:
    /// Num Lock on, the other two off. It is the common state of a PC
    /// keyboard rather than a known one.
    pub fn assumed() -> Self {
        Self {
            caps_lock: false,
            num_lock: true,
            scroll_lock: false,
        }
    }

    /// The bitmask to send at channel open for `locks`, falling back
    /// to [`LockKeys::assumed`] when the frontend could not find out.
    pub fn initial_modifiers(locks: Option<Self>) -> u16 {
        locks.unwrap_or_else(Self::assumed).to_modifiers()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_lock_maps_to_its_own_bit() {
        assert_eq!(LockKeys::default().to_modifiers(), 0);
        assert_eq!(
            LockKeys {
                caps_lock: true,
                ..Default::default()
            }
            .to_modifiers(),
            keyboard_modifiers::CAPS_LOCK
        );
        assert_eq!(
            LockKeys {
                num_lock: true,
                ..Default::default()
            }
            .to_modifiers(),
            keyboard_modifiers::NUM_LOCK
        );
        assert_eq!(
            LockKeys {
                scroll_lock: true,
                ..Default::default()
            }
            .to_modifiers(),
            keyboard_modifiers::SCROLL_LOCK
        );
        assert_eq!(
            LockKeys {
                caps_lock: true,
                num_lock: true,
                scroll_lock: true,
            }
            .to_modifiers(),
            keyboard_modifiers::CAPS_LOCK
                | keyboard_modifiers::NUM_LOCK
                | keyboard_modifiers::SCROLL_LOCK
        );
    }

    /// A frontend that cannot read the locks must leave the guest
    /// exactly as ryll used to: this is the one behaviour every
    /// existing session depends on.
    #[test]
    fn an_unknown_lock_state_keeps_the_old_assertion() {
        assert_eq!(
            LockKeys::initial_modifiers(None),
            keyboard_modifiers::NUM_LOCK
        );
    }

    #[test]
    fn a_known_lock_state_is_sent_as_it_is() {
        let locks = LockKeys {
            caps_lock: true,
            num_lock: false,
            scroll_lock: false,
        };
        assert_eq!(
            LockKeys::initial_modifiers(Some(locks)),
            keyboard_modifiers::CAPS_LOCK,
            "a host with Caps on and Num off must not have Num asserted for it"
        );
    }
}
