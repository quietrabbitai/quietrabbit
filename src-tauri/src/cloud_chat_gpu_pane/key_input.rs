//! A forwarded key: what it does to the OS clipboard, and the CEF event it
//! becomes (items.id=1026). Pure, so the rules are tested without a browser.
//!
//! # Paste happens once
//! Chromium runs its own Paste for a command+V key-down, and the items.id=547
//! bridge inserts the clipboard's text, so doing both pasted twice. The
//! key-down is therefore HELD while the clipboard's text is read: text is
//! inserted and the key is never sent; no text (an image, files, nothing) and
//! the key goes to CEF, whose own paste handles it. Keys typed in the meantime
//! wait behind it, so Enter cannot overtake the pasted text.
//!
//! A pending paste names its browser by target and render-handler generation,
//! so it reaches only the pane or popup that asked, and nothing once that one
//! is closed or replaced. Clipboard text is never stored or logged here.

use cef::{KeyEvent, KeyEventType};

use crate::commands::cloud_chat_pane::{PaneEventModifiers, PaneKeyEventType};

/// One key event as the frontend forwards it.
#[derive(Debug, Clone, Copy)]
pub struct KeyInput {
    pub event_type: PaneKeyEventType,
    pub windows_key_code: i32,
    /// The platform's code for the physical key (`PaneSurface::native_key_code`).
    pub native_key_code: i32,
    /// UTF-16 code unit, 0 for a key with no character.
    pub character: u16,
    pub modifiers: PaneEventModifiers,
}

/// What a forwarded key does besides, or instead of, reaching CEF.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chord {
    /// Forward it.
    Plain,
    /// Command+C or Command+X: forward it and write the cached selection
    /// (items.id=369).
    CopySelection,
    /// Command+V key-down: hold it and read the clipboard.
    Paste,
    /// The Char of a Command+V: not forwarded.
    PasteChar,
}

/// `command` is the platform's command key
/// (`PaneSurface::is_command_modifier`).
pub fn chord(event_type: PaneKeyEventType, command: bool, windows_key_code: i32) -> Chord {
    const VK_C: i32 = 0x43;
    const VK_V: i32 = 0x56;
    const VK_X: i32 = 0x58;
    if !command {
        return Chord::Plain;
    }
    match (event_type, windows_key_code) {
        (PaneKeyEventType::RawKeyDown, VK_C | VK_X) => Chord::CopySelection,
        (PaneKeyEventType::RawKeyDown, VK_V) => Chord::Paste,
        (PaneKeyEventType::Char, VK_V) => Chord::PasteChar,
        _ => Chord::Plain,
    }
}

/// What a paste does when the clipboard holds no text.
#[derive(Debug, Clone, Copy)]
pub enum Fallback {
    /// Send the held key-down; CEF's own paste takes it.
    Key(KeyInput),
    /// The context menu's Paste: the focused frame's own paste command.
    Menu,
}

struct Pending<T> {
    target: T,
    generation: u64,
    ticket: u64,
    fallback: Fallback,
    held: Vec<KeyInput>,
}

/// The pastes waiting for the clipboard, at most one per target. `T` names a
/// pane or a popup.
pub struct PendingPastes<T> {
    pending: Vec<Pending<T>>,
    next_ticket: u64,
}

impl<T> Default for PendingPastes<T> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            next_ticket: 0,
        }
    }
}

impl<T: PartialEq + Clone> PendingPastes<T> {
    /// Records a paste for the browser `target` has now. Returns the ticket
    /// the clipboard's answer must present.
    pub fn begin(&mut self, target: T, generation: u64, fallback: Fallback) -> u64 {
        self.pending.retain(|p| p.target != target);
        self.next_ticket += 1;
        self.pending.push(Pending {
            target,
            generation,
            ticket: self.next_ticket,
            fallback,
            held: Vec::new(),
        });
        self.next_ticket
    }

    /// Queues `input` behind `target`'s pending paste, or hands it back to be
    /// sent now. A paste left by an earlier browser of this target is dropped.
    pub fn hold(&mut self, target: &T, generation: u64, input: KeyInput) -> Option<KeyInput> {
        let Some(at) = self.pending.iter().position(|p| p.target == *target) else {
            return Some(input);
        };
        if self.pending[at].generation != generation {
            self.pending.remove(at);
            return Some(input);
        }
        self.pending[at].held.push(input);
        None
    }

    pub fn is_pending(&self, target: &T, generation: u64) -> bool {
        self.pending
            .iter()
            .any(|p| p.target == *target && p.generation == generation)
    }

    /// Whose paste `ticket` is, if it is still waiting.
    pub fn target_of(&self, ticket: u64) -> Option<T> {
        self.pending
            .iter()
            .find(|p| p.ticket == ticket)
            .map(|p| p.target.clone())
    }

    /// Takes the paste the clipboard answered. `current` is the generation its
    /// target has now. `None` if the paste was given up on, or its browser is
    /// closed or replaced: nothing may then be delivered.
    pub fn finish(
        &mut self,
        ticket: u64,
        current: Option<u64>,
    ) -> Option<(Fallback, Vec<KeyInput>)> {
        let at = self.pending.iter().position(|p| p.ticket == ticket)?;
        let pending = self.pending.remove(at);
        (current == Some(pending.generation)).then_some((pending.fallback, pending.held))
    }

    /// Gives up on `ticket` and the keys behind it. True if it was waiting.
    pub fn expire(&mut self, ticket: u64) -> bool {
        let before = self.pending.len();
        self.pending.retain(|p| p.ticket != ticket);
        before != self.pending.len()
    }
}

/// The CEF event for a forwarded key.
pub fn cef_key_event(input: &KeyInput) -> KeyEvent {
    let m = input.modifiers;
    KeyEvent {
        size: std::mem::size_of::<KeyEvent>(),
        type_: match input.event_type {
            PaneKeyEventType::RawKeyDown => KeyEventType::RAWKEYDOWN,
            PaneKeyEventType::Char => KeyEventType::CHAR,
            PaneKeyEventType::KeyUp => KeyEventType::KEYUP,
        },
        modifiers: crate::cloud_chat_gpu_pane::pane_host::cef_modifiers_from_dom(
            m.shift, m.ctrl, m.alt, m.meta, 0,
        ),
        windows_key_code: input.windows_key_code,
        native_key_code: input.native_key_code,
        is_system_key: 0,
        character: input.character,
        unmodified_character: input.character,
        focus_on_editable_field: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PaneKeyEventType::{Char, KeyUp, RawKeyDown};

    fn key(code: i32) -> KeyInput {
        KeyInput {
            event_type: RawKeyDown,
            windows_key_code: code,
            native_key_code: 0,
            character: 0,
            modifiers: PaneEventModifiers {
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
            },
        }
    }

    fn codes(held: &[KeyInput]) -> Vec<i32> {
        held.iter().map(|k| k.windows_key_code).collect()
    }

    #[test]
    fn a_paste_chord_never_reaches_cef_as_it_is() {
        assert_eq!(chord(RawKeyDown, true, 0x56), Chord::Paste);
        assert_eq!(chord(Char, true, 0x56), Chord::PasteChar);
        assert_eq!(chord(KeyUp, true, 0x56), Chord::Plain);
    }

    #[test]
    fn only_a_command_key_down_touches_the_clipboard() {
        assert_eq!(chord(RawKeyDown, true, 0x43), Chord::CopySelection);
        assert_eq!(chord(RawKeyDown, true, 0x58), Chord::CopySelection);
        for code in [0x43, 0x56, 0x58] {
            assert_eq!(chord(RawKeyDown, false, code), Chord::Plain);
            assert_eq!(chord(Char, false, code), Chord::Plain);
            assert_eq!(chord(KeyUp, true, code), Chord::Plain);
        }
        assert_eq!(chord(RawKeyDown, true, 0x41), Chord::Plain);
    }

    #[test]
    fn keys_typed_during_a_paste_wait_and_keep_their_order() {
        let mut p = PendingPastes::<&str>::default();
        let ticket = p.begin("a", 1, Fallback::Menu);
        assert!(p.hold(&"a", 1, key(13)).is_none());
        assert!(p.hold(&"a", 1, key(65)).is_none());
        // Another pane is not held up.
        assert!(p.hold(&"b", 2, key(66)).is_some());
        let (_, held) = p.finish(ticket, Some(1)).unwrap();
        assert_eq!(codes(&held), [13, 65]);
        assert!(p.hold(&"a", 1, key(13)).is_some());
    }

    #[test]
    fn a_paste_is_dropped_when_its_browser_closed() {
        let mut p = PendingPastes::<&str>::default();
        let ticket = p.begin("a", 1, Fallback::Menu);
        assert_eq!(p.target_of(ticket), Some("a"));
        assert!(p.finish(ticket, None).is_none());
        assert_eq!(p.target_of(ticket), None);
    }

    #[test]
    fn a_paste_never_reaches_a_replacement_of_its_target() {
        let mut p = PendingPastes::<&str>::default();
        // A second popup under the same pane, or the same provider reopened.
        let ticket = p.begin("a", 1, Fallback::Menu);
        assert!(p.finish(ticket, Some(2)).is_none());

        let stale = p.begin("a", 1, Fallback::Menu);
        // The replacement's keys are not held behind the old paste, which goes.
        assert!(!p.is_pending(&"a", 2));
        assert!(p.hold(&"a", 2, key(13)).is_some());
        assert!(p.finish(stale, Some(2)).is_none());
    }

    #[test]
    fn a_ticket_answers_only_its_own_paste() {
        let mut p = PendingPastes::<&str>::default();
        let a = p.begin("a", 1, Fallback::Menu);
        let b = p.begin("b", 2, Fallback::Menu);
        assert_eq!(p.target_of(b), Some("b"));
        assert!(p.expire(a));
        assert!(!p.expire(a));
        assert!(p.finish(a, Some(1)).is_none());
        assert!(p.finish(b, Some(2)).is_some());
    }

    /// Clipboard and selection text, and anything that names a typed key,
    /// must not reach a log line.
    #[test]
    fn no_log_line_of_the_pane_host_names_clipboard_text() {
        for (file, src) in [
            ("pane_host.rs", include_str!("pane_host.rs")),
            ("linux/surface.rs", include_str!("linux/surface.rs")),
            ("key_input.rs", include_str!("key_input.rs")),
            ("pane_command.rs", include_str!("pane_command.rs")),
            ("linux/keycodes.rs", include_str!("linux/keycodes.rs")),
        ] {
            let code = src.split("#[cfg(test)]").next().unwrap();
            for body in code.split("log::").skip(1) {
                let body = body.split(");").next().unwrap();
                let named = body
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|word| {
                        [
                            "text",
                            "selected",
                            "character",
                            "dom_code",
                            "windows_key_code",
                            "native_key_code",
                        ]
                        .contains(&word)
                    });
                assert!(!named, "{file}: log::{body}");
            }
        }
    }
}
