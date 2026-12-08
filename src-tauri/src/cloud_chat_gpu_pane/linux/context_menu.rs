//! The Linux pane context menu: a native `gtk::Menu` (items.id=379).

use std::rc::Rc;

use cef::{ImplRunContextMenuCallback, MenuId};
use gtk::prelude::*;
use tauri_plugin_clipboard_manager::ClipboardExt;

use crate::cloud_chat_gpu_pane::pane_host::ResolvedContextMenuRequest;
use crate::cloud_chat_gpu_pane::render::{ContextMenuRequested, ContextMenuSurface};
use crate::cloud_chat_gpu_pane::PaneKey;

/// Any pointer button held right now -- checked live via
/// `gdk::Window::device_position` (queries the device's actual current
/// state, unlike anything derived from a stored/past event), not inferred
/// from this app's own forwarded-mouse-event bookkeeping. See
/// `show_context_menu`'s own doc for why this matters.
fn any_pointer_button_held(window: &gtk::gdk::Window, pointer: &gtk::gdk::Device) -> bool {
    let (_, _, _, state) = window.device_position(pointer);
    state.intersects(
        gtk::gdk::ModifierType::BUTTON1_MASK
            | gtk::gdk::ModifierType::BUTTON2_MASK
            | gtk::gdk::ModifierType::BUTTON3_MASK,
    )
}

/// items.id=379: decides *when* it's safe to actually build and pop the
/// `gtk::Menu` for `resolved`, then hands off to `present_context_menu`.
///
/// CEF fires `run_context_menu` on right-button *mousedown* on this
/// platform, not mouseup (confirmed live, 2026-08-31, via the round-trip
/// timing -- the request reaches here while the triggering right button is
/// still physically held for an ordinary quick click). Popping a GTK menu
/// while ANY pointer button is down makes `gtk_menu_shell` enter its
/// legacy press-drag-release grab mode -- baked into `gtk_menu_shell_grab`
/// itself via a live device-state check at grab time, independent of which
/// popup_* wrapper is used or whether a `trigger_event` is passed (tried
/// both `GtkMenuExtManual::popup` and `popup_at_rect` here, same result
/// either way) -- which ties the grab's entire lifetime to that button:
/// releasing it anywhere (not just over an item) ends the grab and closes
/// the menu, confirmed live via a `deactivate`/`hide`/`unmap`/
/// `selection-done` signal trace that fired in that exact order the
/// instant the button came up, after the menu had already sat open and
/// idle for seconds while the button stayed down.
///
/// The fix is to simply not take the grab while a button is still held:
/// poll `any_pointer_button_held` (20ms, capped at ~3s as a safety net in
/// case the device state genuinely never clears) and defer
/// `present_context_menu` until it reports clear -- at which point GTK's
/// own grab-mode check sees no active button and the popup behaves as an
/// ordinary click-to-open, stays-open-until-dismissed menu. The common
/// case (the human has already released by the time this whole CEF ->
/// channel -> GTK-render-tick round trip completes) skips the poll
/// entirely and shows immediately.
pub(crate) fn show_context_menu(
    glarea: &gtk::GLArea,
    app_handle: &tauri::AppHandle,
    resolved: ResolvedContextMenuRequest,
) {
    let ResolvedContextMenuRequest {
        request,
        pane_offset,
    } = resolved;
    let ContextMenuRequested {
        surface,
        x,
        y,
        is_editable,
        has_selection,
        callback,
    } = request;

    if !has_selection && !is_editable {
        callback.cancel();
        return;
    }

    let Some(window) = glarea.window() else {
        log::warn!(
            "cloud_chat_gpu_pane::pane_host: items.id=379: GLArea has no GdkWindow yet, \
             cannot position context menu"
        );
        callback.cancel();
        return;
    };
    // items.id=379: `x`/`y` (ContextMenuParams::xcoord()/ycoord()) and
    // `pane_offset` are both GLArea physical pixels (items.id=328's
    // established CEF-facing convention) -- but `popup_at_rect`'s `rect` is
    // in `window`'s own *logical* "application pixel" coordinate space (1
    // GTK pixel = `scale-factor` physical pixels), same as every other GTK3
    // widget-geometry/event-coordinate API. Confirmed live (2026-08-31):
    // skipping this divide landed the menu far past the actual click point
    // on this 2x HiDPI display. This divide is GTK's scale factor, not the
    // pane scale `k`: both sides of it are GTK units.
    let scale = glarea.scale_factor().max(1);
    let rect_x = (pane_offset.0 as i32 + x) / scale;
    let rect_y = (pane_offset.1 as i32 + y) / scale;

    let (key, is_popup) = match surface {
        ContextMenuSurface::Pane(key) => (key, false),
        ContextMenuSurface::Popup(key) => (key, true),
    };

    let pointer = gtk::gdk::Display::default()
        .and_then(|d| d.default_seat())
        .and_then(|s| s.pointer());
    let Some(pointer) = pointer else {
        // No pointer device to check -- proceed rather than block forever.
        present_context_menu(
            &window,
            rect_x,
            rect_y,
            &key,
            is_popup,
            is_editable,
            has_selection,
            &callback,
            app_handle,
        );
        return;
    };

    if !any_pointer_button_held(&window, &pointer) {
        present_context_menu(
            &window,
            rect_x,
            rect_y,
            &key,
            is_popup,
            is_editable,
            has_selection,
            &callback,
            app_handle,
        );
        return;
    }

    log::debug!(
        "cloud_chat_gpu_pane::pane_host: items.id=379: pointer button still held, \
         deferring context menu until release"
    );
    let app_handle = app_handle.clone();
    let attempts = Rc::new(std::cell::Cell::new(0u32));
    glib::source::timeout_add_local(std::time::Duration::from_millis(20), move || {
        attempts.set(attempts.get() + 1);
        // ~3s safety cap -- show it anyway rather than silently never
        // resolving `callback` if the device state somehow never clears.
        if any_pointer_button_held(&window, &pointer) && attempts.get() < 150 {
            return glib::ControlFlow::Continue;
        }
        present_context_menu(
            &window,
            rect_x,
            rect_y,
            &key,
            is_popup,
            is_editable,
            has_selection,
            &callback,
            &app_handle,
        );
        glib::ControlFlow::Break
    });
}

/// items.id=379: builds and pops a native `gtk::Menu` at the given
/// (already-resolved, already scale-adjusted) `rect_x`/`rect_y`, then
/// resolves `callback` once the menu is actually dismissed -- either an
/// item chosen (that item's own `activate` handler calls `.cont()`) or
/// closed with nothing chosen (`.cancel()`, from the `selection-done`
/// fallback below). See render.rs's own "items.id=379" section doc for why
/// this is a real GTK popup surface, not anything composited into the
/// wgpu/GLArea pipeline the way panes/popups themselves are. Callers must
/// only invoke this once no pointer button is held -- see
/// `show_context_menu`'s own doc for why.
#[allow(clippy::too_many_arguments)]
fn present_context_menu(
    window: &gtk::gdk::Window,
    rect_x: i32,
    rect_y: i32,
    key: &PaneKey,
    is_popup: bool,
    is_editable: bool,
    has_selection: bool,
    callback: &cef::RunContextMenuCallback,
    app_handle: &tauri::AppHandle,
) {
    let menu = gtk::Menu::new();
    // Set by whichever item's `activate` fires first (at most one ever
    // will, GTK's own menu-item activation is exclusive) -- read by the
    // `selection-done` fallback below to tell "an item was chosen" apart
    // from "the menu was dismissed with nothing chosen" (click outside,
    // Escape), which only the latter should `.cancel()`.
    let handled = Rc::new(std::cell::Cell::new(false));

    let add_item = |label: &str, action: MenuId| {
        let item = gtk::MenuItem::with_label(label);
        let app_handle = app_handle.clone();
        let key = key.clone();
        let callback = callback.clone();
        let handled = handled.clone();
        item.connect_activate(move |_| {
            handled.set(true);
            if matches!(action, MenuId::COPY | MenuId::CUT) {
                // items.id=369: CEF's own Wayland clipboard *write* path is
                // structurally broken for this OSR embedding -- write
                // through Tauri's own clipboard on this real, focused
                // surface ourselves, the same workaround the existing
                // Ctrl+C/Ctrl+X key handler already applies (see its own
                // doc, `PaneCommand::KeyEvent`). CEF's own attempt, via
                // `cont` below, proceeds independently and is harmless if
                // it silently no-ops.
                let selected = if is_popup {
                    crate::cloud_chat_gpu_pane::render::popup_selected_text(&key)
                } else {
                    crate::cloud_chat_gpu_pane::render::pane_selected_text(&key)
                };
                if let Some(text) = selected.filter(|t| !t.is_empty()) {
                    if let Err(e) = app_handle.clipboard().write_text(text) {
                        log::warn!(
                            "cloud_chat_gpu_pane::pane_host: items.id=379 clipboard write \
                             failed, pane={key}: {e}"
                        );
                    }
                }
            }
            callback.cont(action.get_raw() as i32, cef::EventFlags::default());
        });
        menu.add(&item);
    };

    if has_selection {
        add_item("Copy", MenuId::COPY);
    }
    if is_editable {
        add_item("Cut", MenuId::CUT);
        add_item("Paste", MenuId::PASTE);
        add_item("Select All", MenuId::SELECT_ALL);
    }

    let callback_for_dismiss = callback.clone();
    menu.connect_selection_done(move |_| {
        if !handled.get() {
            callback_for_dismiss.cancel();
        }
    });

    menu.show_all();
    let rect = gtk::gdk::Rectangle::new(rect_x, rect_y, 1, 1);
    menu.popup_at_rect(
        window,
        &rect,
        gtk::gdk::Gravity::NorthWest,
        gtk::gdk::Gravity::NorthWest,
        None,
    );
}
