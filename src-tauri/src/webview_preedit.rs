//! Unfinished input-method text in QR's own boxes on X11 (items.id=1076). Linux only.
//!
//! wry switches preedit off on every webview it builds (so that Fcitx's window
//! sits at the cursor). On X11 the text being composed then stands only in the
//! input method's own window: no box gets it, a Cloud Chat pane gets none of
//! it, and a click elsewhere loses it. A Wayland window keeps wry's setting:
//! the text already stands in the box there.

use gtk::gdk::prelude::*;
use gtk::prelude::{IMContextExt, IMMulticontextExt, WidgetExt};
use webkit2gtk::{InputMethodContextExt, WebViewExt};

/// GDK's type name for an X11 display, XWayland included.
fn wants_preedit(display_type: &str) -> bool {
    display_type == "GdkX11Display"
}

/// Switches preedit back on for the window's webview if it is on X11. Call once,
/// after the webview is built.
pub fn restore_on_x11(window: &tauri::WebviewWindow) {
    let restored = window.with_webview(|webview| {
        let on_x11 = gtk::gdk::Display::default()
            .is_some_and(|display| wants_preedit(display.type_().name()));
        if !on_x11 {
            return;
        }
        match webview.inner().input_method_context() {
            Some(context) => context.set_enable_preedit(true),
            None => log::warn!("webview_preedit: the webview has no input method context"),
        }
    });
    if let Err(e) = restored {
        log::warn!("webview_preedit: could not reach the webview: {e}");
    }
}

/// Whether the input path carries the mark that a box is a password box, from
/// the id of the GTK input method in use. XIM has no such mark: over it Fcitx
/// composes what is typed into a password box (seen with Pinyin, items.id=1076).
/// An id that cannot be told counts as XIM.
fn marks_passwords(input_method: Option<&str>) -> bool {
    input_method.is_some_and(|id| !id.is_empty() && id != "xim")
}

/// Asks GTK which input method this window's text goes through, the same choice
/// the webview's own input context gets, and answers on `tell`. Main thread.
pub fn ask_if_passwords_are_marked(
    window: &tauri::WebviewWindow,
    tell: impl FnOnce(bool) + Send + 'static,
) -> tauri::Result<()> {
    window.with_webview(|webview| {
        let context = gtk::IMMulticontext::new();
        context.set_client_window(webview.inner().window().as_ref());
        let id = context.context_id();
        context.set_client_window(None::<&gtk::gdk::Window>);
        tell(marks_passwords(id.as_deref()));
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_named_input_method_other_than_xim_marks_passwords() {
        for marked in [
            "fcitx",
            "fcitx5",
            "ibus",
            "wayland",
            "gtk-im-context-simple",
        ] {
            assert!(super::marks_passwords(Some(marked)), "{marked}");
        }
        for unmarked in [Some("xim"), Some(""), None] {
            assert!(!super::marks_passwords(unmarked), "{unmarked:?}");
        }
    }

    #[test]
    fn preedit_is_restored_on_x11_only() {
        assert!(super::wants_preedit("GdkX11Display"));
        assert!(!super::wants_preedit("GdkWaylandDisplay"));
    }

    /// Neither half can be reached without a running app.
    #[test]
    fn the_app_restores_it_on_its_own_window_whether_or_not_panes_work() {
        let main = include_str!("main.rs");
        let ready = &main[main.find("RunEvent::Ready = event {").expect("the handler")..];
        let call = "quietrabbit_lib::webview_preedit::restore_on_x11(&main_window);";
        let at = ready.find(call).expect("main.rs restores preedit");
        assert!(at < ready.find("bootstrap::cef_available() {").unwrap());
        let source = include_str!("webview_preedit.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        assert!(production.contains("context.set_enable_preedit(true)"));
    }
}
