//! items.id=1076: the only app code inside a Cloud Chat page's process. It says
//! whether the box that has the focus is ordinary or sensitive, so that a
//! password is not typed through a field an input method may learn from.
//!
//! WHAT IT MAY DO, and tests/pane_field_scan.rs holds it to: read the focused
//! node's kind, form control type, editable flag and its `autocomplete`, `id`
//! and `name`; never a value, text, markup, address, title, selection or
//! position, never another node; run no script, change nothing, add no
//! listener. What leaves this process is one of the three message names below:
//! no argument. `id` and `name` stay here, in memory, until the page goes.
//!
//! Compiled into qr-cef-helper by path (cef_helper.rs), which links CEF only:
//! this file uses nothing but `cef` and the standard library.

use cef::*;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

/// The focused box takes text an input method may help with.
pub const ORDINARY: &str = "qr.field.ordinary";
/// A password or sign-in code box, or anything that is not a box for text.
pub const SENSITIVE: &str = "qr.field.sensitive";
/// This frame no longer has a focused node. Routing only: the app counts it
/// only from the frame whose box it last heard of.
pub const LEFT: &str = "qr.field.left";

/// `autocomplete` tokens that make a box sensitive whatever its type, so a
/// password shown by the page's eye button stays one.
const SECRET_TOKENS: [&str; 3] = ["current-password", "new-password", "one-time-code"];

/// Password boxes remembered per frame. A frame with more is sensitive
/// throughout.
const REMEMBERED_PER_FRAME: usize = 64;

/// What is read off the focused box.
pub struct BoxFacts<'a> {
    pub editable: bool,
    pub password: bool,
    pub autocomplete: &'a str,
    /// This box was a password box earlier in this page.
    pub remembered: bool,
}

/// Whether the box's own marks make it a password or sign-in code box.
pub fn is_secret(password: bool, autocomplete: &str) -> bool {
    password
        || autocomplete
            .split_ascii_whitespace()
            .any(|token| SECRET_TOKENS.iter().any(|t| token.eq_ignore_ascii_case(t)))
}

/// Ordinary only for an editable box with no secret mark, now or earlier.
pub fn is_ordinary(facts: &BoxFacts) -> bool {
    facts.editable && !facts.remembered && !is_secret(facts.password, facts.autocomplete)
}

#[derive(Default)]
struct Frames {
    /// Per frame identifier: the (`id`, `name`) of its password boxes.
    boxes: HashMap<String, HashSet<(String, String)>>,
}

impl Frames {
    /// True if this box is, or was, a password box. A box with neither `id`
    /// nor `name` cannot be told apart later and is not remembered.
    fn remember(&mut self, frame: &str, id: String, name: String, secret_now: bool) -> bool {
        if id.is_empty() && name.is_empty() {
            return false;
        }
        let boxes = self.boxes.get(frame);
        let full = boxes.is_some_and(|b| b.len() >= REMEMBERED_PER_FRAME);
        let key = (id, name);
        let seen = boxes.is_some_and(|b| b.contains(&key));
        if secret_now && !full {
            self.boxes.entry(frame.to_owned()).or_default().insert(key);
        }
        seen || full
    }

    fn forget(&mut self, frame: &str) {
        self.boxes.remove(frame);
    }
}

fn frame_id(frame: &Frame) -> String {
    CefString::from(&frame.identifier()).to_string()
}

fn attribute(node: &Domnode, name: &str) -> String {
    CefString::from(&node.element_attribute(Some(&CefString::from(name)))).to_string()
}

fn word_for(node: &Domnode, frame: &str, frames: &Mutex<Frames>) -> &'static str {
    if node.is_element() == 0 {
        return SENSITIVE;
    }
    let password = node.form_control_element_type() == DomFormControlType::INPUT_PASSWORD;
    let autocomplete = attribute(node, "autocomplete");
    let remembered = frames
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remember(
            frame,
            attribute(node, "id"),
            attribute(node, "name"),
            is_secret(password, &autocomplete),
        );
    let facts = BoxFacts {
        editable: node.is_editable() != 0,
        password,
        autocomplete: &autocomplete,
        remembered,
    };
    if is_ordinary(&facts) {
        ORDINARY
    } else {
        SENSITIVE
    }
}

#[derive(Clone, Default)]
pub struct PageField {
    frames: Arc<Mutex<Frames>>,
}

wrap_render_process_handler! {
    pub struct PageFieldHandler {
        state: PageField,
    }

    impl RenderProcessHandler {
        fn on_focused_node_changed(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            node: Option<&mut Domnode>,
        ) {
            let Some(frame) = frame else {
                return;
            };
            let word = match node {
                Some(node) => word_for(node, &frame_id(frame), &self.state.frames),
                None => LEFT,
            };
            let mut message = process_message_create(Some(&CefString::from(word)));
            frame.send_process_message(ProcessId::BROWSER, message.as_mut());
        }

        fn on_context_released(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _context: Option<&mut V8Context>,
        ) {
            if let Some(frame) = frame {
                self.state
                    .frames
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .forget(&frame_id(frame));
            }
        }
    }
}

/// The handler an `App` returns from `render_process_handler`.
pub fn handler(state: &PageField) -> RenderProcessHandler {
    PageFieldHandler::new(state.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(editable: bool, password: bool, autocomplete: &str, remembered: bool) -> bool {
        is_ordinary(&BoxFacts {
            editable,
            password,
            autocomplete,
            remembered,
        })
    }

    #[test]
    fn only_a_plain_editable_box_is_ordinary() {
        assert!(facts(true, false, "", false));
        assert!(facts(true, false, "username email", false));
        assert!(!facts(false, false, "", false));
        assert!(!facts(true, true, "", false));
        assert!(!facts(true, false, "", true));
        for secret in [
            "current-password",
            "new-password",
            "one-time-code",
            "section-a  One-Time-Code",
        ] {
            assert!(!facts(true, false, secret, false), "{secret}");
        }
    }

    #[test]
    fn a_password_box_is_remembered_by_id_or_name_in_its_frame_only() {
        let mut frames = Frames::default();
        let mut see = |frame: &str, id: &str, name: &str, secret: bool| {
            frames.remember(frame, id.into(), name.into(), secret)
        };
        assert!(!see("a", "pw", "", true));
        assert!(see("a", "pw", "", false));
        assert!(!see("b", "pw", "", false));
        assert!(!see("a", "other", "", false));
        assert!(!see("a", "", "", true));
        assert!(
            !see("a", "", "", false),
            "an unnamed box marked the next one"
        );
        frames.forget("a");
        assert!(!frames.remember("a", "pw".into(), String::new(), false));
    }

    #[test]
    fn a_frame_with_more_boxes_than_are_remembered_is_sensitive_throughout() {
        let mut frames = Frames::default();
        for n in 0..REMEMBERED_PER_FRAME {
            frames.remember("a", n.to_string(), String::new(), true);
        }
        assert!(frames.remember("a", "new".into(), String::new(), false));
        assert_eq!(frames.boxes["a"].len(), REMEMBERED_PER_FRAME);
    }
}
