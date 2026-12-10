//! Keyboard access to the `☰` menu.
//!
//! `ui.menu_button` opens on a click only, and four of the menu's
//! entries -- **Obey guest size hints**, **USB**, **Folders** and
//! **Protocol gaps** -- have no shortcut of their own, so a
//! keyboard-only operator could not reach them at all (#693). A
//! mnemonic for the menu is the fix rather than a key per entry,
//! because the menu has grown from five entries to eight since it was
//! introduced and a per-entry key has to be added again for each new
//! one.
//!
//! The state lives here, rather than as two fields on `RyllApp`,
//! because `RyllApp` cannot be built in a test: `RyllApp::new` takes
//! an `eframe::CreationContext`, which needs a window and a renderer.
//! Everything this type does can therefore be driven through real
//! egui passes by the tests below, which is what stops the mnemonic
//! being a key that opens a menu nobody can move around in.

use eframe::egui;

/// Tracks the `☰` menu's popup so the keyboard can reach it.
#[derive(Debug, Default)]
pub(in crate::app) struct MenuKeyboard {
    /// The popup's id, recorded each pass from the menu button's
    /// response.
    ///
    /// egui derives it from the button, so there is nowhere to read it
    /// before the button has been drawn once; `None` only until then,
    /// when no menu can be open either.
    popup_id: Option<egui::Id>,

    /// Set when the mnemonic is pressed and consumed by the next
    /// [`MenuKeyboard::attach`], which is the only place that holds
    /// the response the popup id comes from.
    open_requested: bool,
}

impl MenuKeyboard {
    /// Ask for the menu on the next pass. Called from the host
    /// shortcut handler, which is the one place that decides what a
    /// key means.
    pub(in crate::app) fn request_open(&mut self) {
        self.open_requested = true;
    }

    /// Whether the menu is open and so owns the keyboard.
    ///
    /// While it does, `gate_keyboard_focus` leaves egui's focus alone
    /// -- egui walks a menu's entries with the arrow keys and
    /// activates one with Enter or Space, and the guard drops the
    /// focus those need -- and `handle_input` stops forwarding keys to
    /// the guest, so the navigation keys are not typed into it as
    /// well.
    pub(in crate::app) fn has_keyboard(&self, ctx: &egui::Context) -> bool {
        self.popup_id
            .is_some_and(|id| egui::Popup::is_id_open(ctx, id))
    }

    /// Record the menu button's popup id, and open it if the mnemonic
    /// asked. Called every pass with the response from
    /// `ui.menu_button`.
    ///
    /// The menu appears on the next pass, and focus goes to the
    /// button so that the first arrow key steps into the entries
    /// rather than being swallowed.
    ///
    /// Focusing the button matters only when something else holds
    /// focus: with focus clear, egui's own "no focus inside the
    /// deepest open menu" path takes the first arrow key into the
    /// entries anyway, and `keep_keyboard_for_guest` leaves focus
    /// clear almost always. The exception is a widget that takes
    /// focus on the same pass, too late for the guard to clear it --
    /// so without this the mnemonic would work except when it did
    /// not.
    pub(in crate::app) fn attach(&mut self, ctx: &egui::Context, response: &egui::Response) {
        let popup_id = egui::Popup::menu(response).get_id();
        self.popup_id = Some(popup_id);
        if std::mem::take(&mut self.open_requested) {
            egui::Popup::open_id(ctx, popup_id);
            response.request_focus();
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ui::keys::keep_keyboard_for_guest;
    use crate::input_egui::HostShortcut;

    fn key_press(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        }
    }

    /// Settling passes, so a focus request and the popup's own sizing
    /// pass have landed before the next key is pressed.
    fn settle(passes: &mut Vec<Vec<egui::Event>>) {
        passes.extend([vec![], vec![], vec![]]);
    }

    /// Drive the real wiring over a menu with one entry: this calls
    /// `MenuKeyboard`'s own methods and the real focus guard, in the
    /// order `RyllApp` calls them, so breaking any of them shows up
    /// here.
    ///
    /// Returns how many times the entry was activated, and whether the
    /// menu ended up open.
    fn run(passes: &[Vec<egui::Event>]) -> (usize, bool) {
        run_with_rival_focus(passes, false)
    }

    /// `rival_focus` has a second widget take focus on the pass the
    /// mnemonic is pressed, after the focus guard has already run and
    /// so too late for it to be cleared.
    fn run_with_rival_focus(passes: &[Vec<egui::Event>], rival_focus: bool) -> (usize, bool) {
        let ctx = egui::Context::default();
        let mut menu_keyboard = MenuKeyboard::default();
        let mut clicks = 0;
        for events in passes {
            let input = egui::RawInput {
                events: events.clone(),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                // `RyllApp::gate_keyboard_focus`.
                if !menu_keyboard.has_keyboard(ui.ctx()) {
                    keep_keyboard_for_guest(ui.ctx());
                }
                // `RyllApp::handle_hotkeys`.
                let mnemonic = ui.ctx().input(|i| i.key_pressed(HostShortcut::Menu.key()));
                if mnemonic {
                    menu_keyboard.request_open();
                }
                // `RyllApp::draw_panel_menu`.
                egui::Panel::bottom("stats").show(ui, |ui| {
                    let rival = ui.button("bell");
                    if rival_focus && mnemonic {
                        rival.request_focus();
                    }
                    let menu = ui.menu_button("☰", |ui| {
                        if ui.button("USB").clicked() {
                            clicks += 1;
                        }
                    });
                    menu_keyboard.attach(ui.ctx(), &menu.response);
                });
            })
            .drop_without_applying_deltas();
        }
        let open = menu_keyboard.has_keyboard(&ctx);
        (clicks, open)
    }

    #[test]
    fn the_mnemonic_is_f10() {
        // The key itself, so that changing it is a deliberate edit:
        // the navigation tests below pass for any key the guard lets
        // through.
        assert_eq!(HostShortcut::Menu.key(), egui::Key::F10);
        assert!(HostShortcut::is_shortcut_key(egui::Key::F10));
        assert!(HostShortcut::ALL.contains(&HostShortcut::Menu));
    }

    #[test]
    fn the_mnemonic_opens_the_menu() {
        let mut passes = vec![];
        settle(&mut passes);
        passes.push(vec![key_press(HostShortcut::Menu.key())]);
        settle(&mut passes);
        assert!(run(&passes).1, "F10 should open the ☰ menu");
    }

    #[test]
    fn the_menu_stays_shut_without_the_mnemonic() {
        let mut passes = vec![];
        settle(&mut passes);
        // The keys the focus guard exists to swallow (#535): typed at
        // the guest, they used to drive the status bar's widgets.
        for key in [
            egui::Key::Tab,
            egui::Key::Space,
            egui::Key::Enter,
            egui::Key::ArrowDown,
        ] {
            passes.push(vec![key_press(key)]);
        }
        settle(&mut passes);
        let (clicks, open) = run(&passes);
        assert!(!open, "only the mnemonic should open the menu");
        assert_eq!(clicks, 0, "guest keys must not activate a menu entry");
    }

    /// The point of the change: once open, the entries can be reached
    /// with the keyboard and activated. This is what fails if the
    /// focus guard does not stand down, or if opening the menu does
    /// not also focus its button.
    #[test]
    fn an_open_menu_can_be_walked_and_activated_by_keyboard() {
        let mut passes = vec![];
        settle(&mut passes);
        passes.push(vec![key_press(HostShortcut::Menu.key())]);
        settle(&mut passes);
        passes.push(vec![key_press(egui::Key::ArrowDown)]);
        settle(&mut passes);
        passes.push(vec![key_press(egui::Key::Enter)]);
        settle(&mut passes);
        assert_eq!(
            run(&passes).0,
            1,
            "Down then Enter should activate the first menu entry"
        );
    }

    /// The mnemonic has to work even when another widget took focus
    /// on the same pass, which is why opening the menu also focuses
    /// its button. Without that, egui finds focus elsewhere and the
    /// arrow key neither moves within the menu nor enters it.
    #[test]
    fn the_menu_can_be_walked_even_if_another_widget_grabbed_focus() {
        let mut passes = vec![];
        settle(&mut passes);
        passes.push(vec![key_press(HostShortcut::Menu.key())]);
        settle(&mut passes);
        passes.push(vec![key_press(egui::Key::ArrowDown)]);
        settle(&mut passes);
        passes.push(vec![key_press(egui::Key::Enter)]);
        settle(&mut passes);
        assert_eq!(
            run_with_rival_focus(&passes, true).0,
            1,
            "the menu should still take the keyboard from a rival widget"
        );
    }

    /// Before the button has been drawn there is no popup id, and the
    /// answer must be "the guest has the keyboard" rather than a panic
    /// or a yes that would strand the guest without input.
    #[test]
    fn nothing_owns_the_keyboard_before_the_first_pass() {
        let ctx = egui::Context::default();
        assert!(!MenuKeyboard::default().has_keyboard(&ctx));
    }
}
