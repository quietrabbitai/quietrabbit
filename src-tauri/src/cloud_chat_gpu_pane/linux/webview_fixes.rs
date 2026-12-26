//! Fixes to QR's own webview widget that `install` applies before it moves the
//! widget into the overlay (items.id=227, items.id=1010).

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;

/// Synthesizes the `mousedown` half of a mouse back/forward (button 8/9)
/// browser-navigation JS event, ported line-for-line from wry's own
/// `webkitgtk::synthetic_mouse_events::create_js_mouse_event` (private to
/// wry's crate, source at wry-0.55.1/src/webkitgtk/synthetic_mouse_events.rs)
/// -- see `surface::install`'s doc comment for why this is reimplemented
/// here instead of reused. `held` is the BACK=0b01/FORWARD=0b10 bitmask
/// after this press is folded in, matching what wry's own `BackForwardState`
/// tracks; only the mousedown branch is needed since mouseup (and the real
/// `window.history.back()/forward()` trigger) still comes from wry's own
/// untouched button-release-event handler.
fn mouse_backforward_mousedown_js(event: &gtk::gdk::EventButton, held: u8) -> String {
    let button = if event.button() == 8 { 3 } else { 4 };
    let (x, y) = event.position();
    let (x, y) = (x as i32, y as i32);
    let modifiers_state = event.state();
    let mut buttons = 0;
    if modifiers_state.contains(gtk::gdk::ModifierType::BUTTON1_MASK) {
        buttons += 1;
    }
    if modifiers_state.contains(gtk::gdk::ModifierType::BUTTON3_MASK) {
        buttons += 2;
    }
    if modifiers_state.contains(gtk::gdk::ModifierType::BUTTON2_MASK) {
        buttons += 4;
    }
    if held & 0b01 != 0 {
        buttons += 8;
    }
    if held & 0b10 != 0 {
        buttons += 16;
    }
    format!(
        r#"(() => {{
        const el = document.elementFromPoint({x},{y});
        const ev = new MouseEvent('mousedown', {{
          view: window,
          button: {button},
          buttons: {buttons},
          x: {x},
          y: {y},
          bubbles: true,
          detail: {detail},
          cancelBubble: false,
          cancelable: true,
          clientX: {x},
          clientY: {y},
          composed: true,
          layerX: {x},
          layerY: {y},
          pageX: {x},
          pageY: {y},
          screenX: window.screenX + {x},
          screenY: window.screenY + {y},
          ctrlKey: {ctrl_key},
          metaKey: {meta_key},
          shiftKey: {shift_key},
          altKey: {alt_key},
        }});
        el.dispatchEvent(ev)
      }})()"#,
        x = x,
        y = y,
        detail = event.click_count().unwrap_or(1),
        ctrl_key = modifiers_state.contains(gtk::gdk::ModifierType::CONTROL_MASK),
        alt_key = modifiers_state.contains(gtk::gdk::ModifierType::MOD1_MASK),
        shift_key = modifiers_state.contains(gtk::gdk::ModifierType::SHIFT_MASK),
        meta_key = modifiers_state.contains(gtk::gdk::ModifierType::SUPER_MASK),
        button = button,
        buttons = buttons,
    )
}

/// One entry of the right-click menu of QR's own webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuEntry {
    Copy,
    Cut,
    Paste,
    SelectAll,
    Inspect,
}

/// items.id=1088: the entries for one right-click; none means no menu.
///
/// `proposed` is how many items WebKit put in its menu before QR changed it.
/// It is 0 when the page refused the menu (`preventDefault`, lib/contextMenu.ts).
/// WebKit sends the signal all the same, with the hit test and the place of the
/// last right-click the page let through, so a right-click anywhere after one in
/// a text box brought that box's menu back. `selection` and `editable` mean
/// nothing then.
///
/// A release build gives no menu outside a box that can be typed in, so no Copy
/// there: Copy outside those boxes has to go through the copy review.
fn menu_entries(proposed: u32, selection: bool, editable: bool, release: bool) -> Vec<MenuEntry> {
    let mut entries = Vec::new();
    if proposed == 0 || (release && !editable) {
        return entries;
    }
    if selection {
        entries.push(MenuEntry::Copy);
    }
    if editable {
        entries.extend([MenuEntry::Cut, MenuEntry::Paste, MenuEntry::SelectAll]);
    }
    if !release {
        entries.push(MenuEntry::Inspect);
    }
    entries
}

/// FIX (items.id=227, 2026-08-08): tauri-runtime-wry installs a
/// button-press-event AND a touch-event handler directly on this webview
/// widget during webview creation itself (tauri-runtime-wry-2.11.2/src/
/// lib.rs:5277, unconditional on Linux -- the only decorated/resizable
/// check is inside the handler, after the crash below). Both walk
/// `webview.parent().and_then(|w| w.parent())` expecting stock tao/wry's
/// fixed two-level webview -> GtkBox -> GtkWindow layout, then
/// `.downcast::<gtk::Window>().unwrap()` -- their own comment says "Safe
/// to unwrap unless this is not from tao". `surface::install` calls this
/// right after reparenting the webview one level deeper into its own
/// `gtk::Overlay`, which makes exactly that not-from-tao case real: the
/// "grandparent" becomes the host vbox (a GtkBox, not a GtkWindow), the
/// downcast returns Err, and the unwrap panics inside a GTK signal
/// callback -- which can't unwind across the C FFI boundary, so the whole
/// process aborts. This was never triggered before because the GLArea
/// pass-through fix (`handle_glarea_realize`) is what first let a real
/// click reach this widget at all; fixing that bug is what surfaced this
/// one. This app never uses undecorated/borderless windows
/// (tauri.conf.json has no `decorations` override), so the resize-drag
/// feature these handlers exist for is dead weight here even when it
/// doesn't crash.
///
/// Confirmed independently (WebKit's own source,
/// WebKitWebViewBase.cpp:2454 -- `widgetClass->button_press_event =
/// webkitWebViewBaseButtonPressEvent`) that WebKitGTK's actual page/DOM
/// click delivery is wired through the GtkWidgetClass vfunc slot at
/// class-init time, not a g_signal_connect() closure -- disconnecting
/// externally-connected handlers below cannot reach or affect it.
///
/// Neither gtk-rs nor tauri-runtime-wry ever hands back the
/// SignalHandlerId for either handler (both connected internally, opaque
/// to our code), so the only way to remove them is
/// finding each handler by signal id and disconnecting it by handler id
/// (signal_removal.rs, items.id=1010).
/// touch-event has no other consumer sharing it, so it comes off clean.
/// button-press-event does NOT: wry's own (not tauri-runtime-wry's)
/// synthetic_mouse_events.rs shares that exact signal on this exact
/// widget for mouse button 8/9 (back/forward) navigation, and a
/// signal-only match can't distinguish the two internal handlers from
/// each other (no exported symbol to tell gtk-rs's generic per-closure
/// trampolines apart, and that module is private to wry's own crate, so
/// we cannot just call its setup() again afterward). Reimplemented
/// immediately below instead, as code we own outright: a fresh closure
/// that shares no code path, and in particular never touches window
/// ancestry, with undecorated_resizing.rs's crashing handler.
///
/// External review caught a real gap here (2026-08-09): removing by signal
/// alone is a promise about how many handlers exist *right now*, on this exact
/// wry/tauri-runtime-wry version. Anything else that connects to these signals
/// on this widget would be swept up too, so the count removed is checked
/// against 2 for button-press-event and 1 for touch-event and logged at error
/// level if it drifts. A drift with nothing left connected is not fatal.
///
/// items.id=1010: returns `false`, with the pane host marked skipped and
/// nothing replaced, if a handler could not be removed. The caller must then
/// leave the webview where it is, where the handler is harmless.
pub(super) fn fix_webview_click_handlers(webview_widget: &gtk::Widget) -> bool {
    use gtk::glib::translate::ToGlibPtr;
    let object = webview_widget.upcast_ref::<gtk::glib::Object>();
    // SAFETY: `webview_widget` holds a reference for the whole call, and this
    // runs from `surface::install` on the GTK main thread.
    let clear = unsafe {
        crate::cloud_chat_gpu_pane::signal_removal::clear_signals(
            object.to_glib_none().0,
            &[(c"button-press-event", 2), (c"touch-event", 1)],
            crate::cloud_chat_gpu_pane::bootstrap::mark_pane_host_skipped,
        )
    };
    if !clear {
        return false;
    }
    // Reimplementation of wry's synthetic_mouse_events.rs mousedown half
    // (button 8/9 back/forward -> synthesized JS `mousedown`), ported
    // from that module's actual source rather than guessed -- the
    // mouseup half (and the real window.history.back()/forward()
    // trigger, which lives in ITS js string's mouseup branch) is
    // untouched, still wry's own original button-release-event handler,
    // since that signal was never disconnected above. This half's own
    // held-button state (`press_state`) is intentionally a fresh,
    // independent Rc from wry's own -- it does not observe what the
    // surviving release handler's state does or vice versa. The only
    // place that would matter is the `buttons` bitmask on a MouseEvent
    // if back AND forward were both already held when this fires, which
    // is not a real usage pattern for a back/forward side-button click;
    // accepted as-is rather than reaching into wry's private state to
    // unify it.
    if let Ok(webview) = webview_widget.clone().downcast::<webkit2gtk::WebView>() {
        use webkit2gtk::{ContextMenuExt, HitTestResultExt, WebViewExt};

        // items.id=379 follow-up: custom right-click menu for the main
        // chat UI -- mirrors the Cloud Chat pane behavior (Copy when
        // selected, Cut/Paste/Select-All when editable) by trimming
        // WebKit's own already-correctly-positioned/dismissed
        // `ContextMenu` in place, rather than reimplementing any of
        // that. Unlike the Cloud Chat CEF case (items.id=379's own
        // `run_context_menu`), this is a real windowed webview
        // receiving a real triggering `gdk::Event` synchronously, on
        // this same GTK main thread -- none of that item's async/OSR
        // workarounds (channel handoff, HiDPI scale-factor math,
        // deferring until no pointer button is held) apply here. Each
        // `ContextMenuItem::from_stock_action` is a genuine native
        // WebKit action -- picking one runs it directly (WebKit's own
        // Copy/Cut/Paste/Select-All/Inspect-Element implementations),
        // so no `connect_activate`/`execute_editing_command` wiring is
        // needed, unlike the hand-built `gtk::Menu` items.id=379 needed
        // for the CEF case. Returns `false` (not handled) when there are
        // entries, so WebKit still displays/positions/dismisses its own
        // menu, and `true` when there are none, so it shows nothing.
        // Back/Forward/Stop/Reload are dropped unconditionally (this is a
        // single-page app, no page-navigation model applies); Inspect
        // Element is debug-only, matching this codebase's existing
        // dev-only-surface convention (ipc.rs's specta_builder,
        // commands/messages.rs, commands/consent.rs). Which entries each
        // place gets is `menu_entries`.
        webview.connect_context_menu(|_webview, menu, _event, hit_test_result| {
            use webkit2gtk::ContextMenuAction as Action;
            // Read before remove_all: the empty menu is what tells.
            let proposed = menu.n_items();
            let entries = menu_entries(
                proposed,
                hit_test_result.context_is_selection(),
                hit_test_result.context_is_editable(),
                !cfg!(debug_assertions),
            );
            menu.remove_all();
            for entry in &entries {
                menu.append(&webkit2gtk::ContextMenuItem::from_stock_action(
                    match entry {
                        MenuEntry::Copy => Action::Copy,
                        MenuEntry::Cut => Action::Cut,
                        MenuEntry::Paste => Action::Paste,
                        MenuEntry::SelectAll => Action::SelectAll,
                        MenuEntry::Inspect => Action::InspectElement,
                    },
                ));
            }
            entries.is_empty()
        });

        webview_widget.add_events(
            gtk::gdk::EventMask::BUTTON1_MOTION_MASK | gtk::gdk::EventMask::BUTTON_PRESS_MASK,
        );
        let press_state: Rc<RefCell<u8>> = Rc::new(RefCell::new(0));
        webview_widget.connect_button_press_event(move |_widget, event: &gtk::gdk::EventButton| {
            match event.button() {
                8 | 9 => {
                    let held = {
                        let mut state = press_state.borrow_mut();
                        *state |= if event.button() == 8 { 0b01 } else { 0b10 };
                        *state
                    };
                    webview.evaluate_javascript(
                        &mouse_backforward_mousedown_js(event, held),
                        None,
                        None,
                        None::<&gtk::gio::Cancellable>,
                        |_| {},
                    );
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
    } else {
        log::warn!(
            "cloud_chat_gpu_pane::pane_host: main window's webview widget is not a \
             webkit2gtk::WebView -- items.id=227's mouse back/forward \
             reimplementation was not installed"
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::MenuEntry::{Copy, Cut, Inspect, Paste, SelectAll};
    use super::{menu_entries, MenuEntry};

    const NONE: [MenuEntry; 0] = [];

    /// items.id=1088: WebKit's menu is empty when the page refused it, and the
    /// hit test is then the one of an earlier right-click.
    #[test]
    fn a_menu_the_page_refused_gets_no_entry() {
        for release in [true, false] {
            for selection in [true, false] {
                for editable in [true, false] {
                    assert_eq!(menu_entries(0, selection, editable, release), NONE);
                }
            }
        }
    }

    #[test]
    fn a_release_build_has_a_menu_only_in_a_text_box() {
        assert_eq!(menu_entries(9, false, true, true), [Cut, Paste, SelectAll]);
        assert_eq!(
            menu_entries(7, true, true, true),
            [Copy, Cut, Paste, SelectAll]
        );
        assert_eq!(menu_entries(3, true, false, true), NONE);
        assert_eq!(menu_entries(3, false, false, true), NONE);
    }

    #[test]
    fn a_debug_build_keeps_copy_and_inspect() {
        assert_eq!(menu_entries(3, false, false, false), [Inspect]);
        assert_eq!(menu_entries(3, true, false, false), [Copy, Inspect]);
        assert_eq!(
            menu_entries(9, true, true, false),
            [Copy, Cut, Paste, SelectAll, Inspect]
        );
    }

    /// The count read after `remove_all` is always 0: no menu anywhere.
    #[test]
    fn the_proposed_items_are_counted_before_they_are_removed() {
        let src = include_str!("webview_fixes.rs");
        let handler = &src[src.find(concat!(".connect_context", "_menu(|")).unwrap()..];
        let count = handler.find(concat!("menu.n_", "items()")).unwrap();
        let removal = handler.find(concat!("menu.remove", "_all()")).unwrap();
        assert!(count < removal);
    }
}
