//! The preserved, unused GDK hit-widget artifact (items.id=257).

use std::cell::RefCell;
use std::rc::Rc;

use cef::{ImplBrowser, ImplBrowserHost, MouseButtonType, MouseEvent};
use gtk::prelude::*;

use crate::cloud_chat_gpu_pane::pane_host::{FocusTarget, PaneManager};
use crate::cloud_chat_gpu_pane::PaneKey;

// ---------------------------------------------------------------------------
// Pane content click/mouse forwarding (items.id=257)
// ---------------------------------------------------------------------------
//
// ACTIVE MECHANISM (Path B redesign, 2026-08-22): Path A -- `glarea` itself
// claiming pointer events via a GDK input shape carved out of its own
// private `event_window` -- is gone. Confirmed via live `gdb` this session:
// giving that shape a non-empty region froze the whole client's Wayland
// pointer input, root-caused to `event_window` being a non-native,
// client-side-only child `GdkWindow` under GTK3's CSW model -- Wayland's
// backend never gives non-native child windows a real compositor surface to
// route input through; only the toplevel has one. `glarea` no longer claims
// any pointer events at all; it is a pure compositor now, exactly as
// pass-through as if it weren't there for input purposes (see
// `connect_realize` below -- `event_window`'s input shape is initialized
// empty once at realize and never rebuilt afterward).
//
// Hit-testing moved into the frontend's own DOM instead: one invisible,
// precisely-positioned `<div>` per open pane (`PaneHitLayer`, computed from
// the exact same per-pane pixel rect the frontend already derives before
// dividing into the `PaneRectFraction` it sends via `set_pane_layout` -- see
// `paneLayout.ts`), receiving real native pointer events the browser's own
// hit-testing already scopes correctly -- no GDK-level scoping needed.
// Those events are forwarded over `forward_pane_mouse_click`/
// `forward_pane_mouse_move`/`forward_pane_mouse_wheel`
// (commands/cloud_chat_pane.rs) to `PaneCommand::MouseClick`/`MouseMove`/
// `MouseWheel`, handled in `PaneHost::dispatch` (pane_host.rs) -- see
// `cef_modifiers_from_dom`'s own doc for why event coordinates arrive
// already pane-local, needing no origin-subtraction or scale-factor
// division the way the deleted GDK path's `cef_mouse_event` required.
//
// This supersedes the sibling-overlay-widget approach immediately below
// (`build_pane_hit_widget`), which is CONFIRMED BLOCKED, not merely
// deprioritized: `hit_widget` never once received a `button-press-event`,
// and its own diagnostic paint never rendered, despite correct positioning
// and `is_realized`/`is_mapped`/`has_window` all reporting `true` --
// suspected cause `glarea`'s raw-GL framebuffer write bypassing sibling
// Cairo compositing and/or `set_overlay_pass_through` routing input only to
// the overlay's main child. See `build_pane_hit_widget`'s own doc for the
// full reproduction; that function and its "KNOWN BLOCKER" documentation
// are kept in place, unused (`#[allow(dead_code)]`), as a preserved
// investigation artifact -- do not delete: its root cause was never
// identified, unlike Path A below, whose failure mode is fully documented
// in items.id=257's own tracking record and this file's git history, so
// deleting Path A's dead code outright adds no information those don't
// already preserve.

/// Translates GDK's modifier/button state bitmask into the bitmask CEF's
/// `MouseEvent.modifiers` expects (`cef::sys::cef_event_flags_t`'s bits --
/// `MouseEvent.modifiers` is a plain `u32`, not the higher-level `EventFlags`
/// wrapper type, so this builds the raw bitmask directly). Only the bits
/// CEF/Chromium actually reads for mouse routing are translated.
fn cef_modifiers_from_gdk(state: gtk::gdk::ModifierType) -> u32 {
    use cef::sys::cef_event_flags_t as Flag;
    let mut flags = Flag::EVENTFLAG_NONE;
    if state.contains(gtk::gdk::ModifierType::SHIFT_MASK) {
        flags |= Flag::EVENTFLAG_SHIFT_DOWN;
    }
    if state.contains(gtk::gdk::ModifierType::CONTROL_MASK) {
        flags |= Flag::EVENTFLAG_CONTROL_DOWN;
    }
    if state.contains(gtk::gdk::ModifierType::MOD1_MASK) {
        flags |= Flag::EVENTFLAG_ALT_DOWN;
    }
    if state.contains(gtk::gdk::ModifierType::SUPER_MASK) {
        flags |= Flag::EVENTFLAG_COMMAND_DOWN;
    }
    if state.contains(gtk::gdk::ModifierType::BUTTON1_MASK) {
        flags |= Flag::EVENTFLAG_LEFT_MOUSE_BUTTON;
    }
    if state.contains(gtk::gdk::ModifierType::BUTTON2_MASK) {
        flags |= Flag::EVENTFLAG_MIDDLE_MOUSE_BUTTON;
    }
    if state.contains(gtk::gdk::ModifierType::BUTTON3_MASK) {
        flags |= Flag::EVENTFLAG_RIGHT_MOUSE_BUTTON;
    }
    flags.0
}

/// GDK's button number -> CEF's 3-button model. GDK also reports 8/9
/// (back/forward), which have no `MouseButtonType` equivalent in CEF and are
/// not forwarded -- back/forward-in-pane-content is not part of this scope
/// (contrast `surface::install`'s own back/forward reimplementation, which
/// operates on QR's own webview widget, not pane content, for items.id=227).
fn cef_mouse_button_from_gdk(button: u32) -> Option<MouseButtonType> {
    match button {
        1 => Some(MouseButtonType::LEFT),
        2 => Some(MouseButtonType::MIDDLE),
        3 => Some(MouseButtonType::RIGHT),
        _ => None,
    }
}

/// KNOWN BLOCKER, confirmed by hand this session, not yet root-caused:
/// clicks never reach this widget's `button-press-event`, and this widget's
/// own `connect_draw` paint (kept in place below as a diagnostic, not
/// cosmetic) never becomes visible on screen -- despite `get_child_position`
/// (in `install()`) resolving a correct, verified-by-log rect for it every
/// time, and `hit_widget.{is_realized,is_mapped,has_window}()` all reporting
/// `true` immediately after `show()`. Both symptoms reproduce with a
/// full-window (0,0,1,1) rect, ruling out a positioning-math bug. Suspected
/// cause: `glarea` bypasses GTK's normal Cairo compositing entirely, writing
/// directly into GTK's shared native framebuffer every render tick (see
/// `RenderState::render`'s own doc, "there is no `wgpu::Surface` here...
/// GTK already owns presentation") -- plausibly overwriting whatever this
/// sibling overlay child's ordinary Cairo `draw` composited, and/or
/// `overlay.set_overlay_pass_through(&glarea, true)` (items.id=225/227)
/// routes input straight to the overlay's MAIN child (the webview),
/// bypassing OTHER overlay children like this one entirely rather than
/// falling through to "whatever's next in the stack." Neither theory is
/// confirmed against GTK3's actual C source or a WAYLAND_DEBUG capture --
/// that's the next step, not guessed further here.
///
/// A more promising redesign, grounded in this project's OWN prior
/// confirmed finding rather than a new assumption: items.id=227's own
/// investigation (see the "ROOT CAUSE FOUND" comment in `connect_realize`
/// below) explicitly confirmed `glarea`'s *own* `button-press-event` fires
/// reliably on every real click ("confirmed via a now-removed temporary
/// widget-level trace"). Routing input handling through `glarea`'s own
/// event signals directly -- hit-testing each open pane's rect manually
/// inside that handler, rather than via a separate sibling overlay widget
/// per pane -- avoids this entire class of problem, at the cost of needing
/// a manual re-forward (mirroring `mouse_backforward_mousedown_js` below)
/// for clicks that land outside every open pane's rect, since claiming the
/// event on `glarea` itself means `overlay.set_overlay_pass_through` can no
/// longer do that forwarding for free.
///
/// Builds one pane's click-catching overlay widget and wires its pointer
/// signals to forward into that pane's own CEF browser via the same
/// `pane.browser_lifecycle.browser().and_then(|b| b.host())` accessor
/// `sync_pane_sizes`/`close_pane` already use for `was_resized()`/
/// `close_browser()`. Paints nothing -- purely an input target sitting in
/// front of the shared `glarea`'s composited CEF texture, which remains what
/// the user actually sees (this widget and the glarea are separate overlay
/// children of the same `gtk::Overlay`; this one only ever intercepts
/// events, never pixels).
///
/// Coordinates: `event.position()` is already local to this widget's own
/// allocation (0,0 at its own top-left) since GTK delivers widget-relative
/// coordinates -- no manual pane-origin subtraction is needed. Scaling by
/// `glarea.scale_factor()` before handing to CEF matches the exact
/// convention `sync_pane_sizes` already uses to compute this pane's
/// `LogicalSize` (`pane_host.rs`'s own physical-pixels -> CEF-logical-pixels
/// division), so this pane's `PaneRenderHandler::view_rect` and these
/// forwarded coordinates agree on the same coordinate space.
///
/// SUPERSEDED (items.id=257, Path A redesign, 2026-08-22) -- kept in place,
/// unused, as a preserved investigation artifact per this project's own
/// forensic-trail discipline; not called from `PaneHost::dispatch` anymore.
/// See the section doc above for the active mechanism.
#[allow(dead_code)]
fn build_pane_hit_widget(
    key: PaneKey,
    manager: Rc<RefCell<PaneManager>>,
    glarea: gtk::GLArea,
) -> gtk::DrawingArea {
    let hit_widget = gtk::DrawingArea::new();
    hit_widget.set_can_focus(true);
    // Default packing GTK falls back to when `get_child_position` (installed
    // in `install()`) returns `None` for this widget -- which it does until
    // `PaneLayoutState` actually has an entry for this pane (a real gap: a
    // pane opens and its browser starts loading before the frontend's first
    // `set_pane_layout` call lands). Without this, an unconfigured
    // `DrawingArea`'s default alignment (`Fill`/`Fill`) makes GTK's overlay
    // packing give it the WHOLE overlay's allocation in that window --
    // confirmed by hand this session: an opened-but-not-yet-laid-out pane's
    // hit_widget silently ate every click and keyboard-focus grab across the
    // entire app window, including panels unrelated to any pane, until the
    // pane closed. Pinning it to a zero-size widget anchored at the origin
    // means "not yet positioned" is inert instead of "covers everything."
    hit_widget.set_halign(gtk::Align::Start);
    hit_widget.set_valign(gtk::Align::Start);
    hit_widget.set_size_request(0, 0);
    hit_widget.add_events(
        gtk::gdk::EventMask::BUTTON_PRESS_MASK
            | gtk::gdk::EventMask::BUTTON_RELEASE_MASK
            | gtk::gdk::EventMask::POINTER_MOTION_MASK
            | gtk::gdk::EventMask::LEAVE_NOTIFY_MASK
            | gtk::gdk::EventMask::SCROLL_MASK,
    );
    // items.id=257: NOT cosmetic -- this is evidence for the blocker
    // documented on `build_pane_hit_widget` above. Confirmed by hand: this
    // handler fired every frame (hundreds of times over one manual test), yet
    // the red tint it paints was never once visible on screen, and this
    // widget's button-press-event never fired for a real click landing
    // squarely inside its own confirmed-correct `get_child_position` rect
    // either. Left in place as the reproduction case for whoever picks up the
    // investigation this doc points at; the per-event DIAG logging that went
    // with it was removed under items.id=649.
    hit_widget.connect_draw(|_widget, cr| {
        cr.set_source_rgba(1.0, 0.0, 0.0, 0.25);
        let _ = cr.paint();
        glib::Propagation::Proceed
    });

    fn mouse_event(
        glarea: &gtk::GLArea,
        x: f64,
        y: f64,
        state: gtk::gdk::ModifierType,
    ) -> MouseEvent {
        let scale = glarea.scale_factor().max(1) as f32;
        MouseEvent {
            x: (x as f32 / scale) as i32,
            y: (y as f32 / scale) as i32,
            modifiers: cef_modifiers_from_gdk(state),
        }
    }

    {
        let manager = manager.clone();
        let glarea = glarea.clone();
        let key = key.clone();
        hit_widget.connect_button_press_event(move |widget, event| {
            // Click-to-focus, mirroring ordinary desktop pane/window
            // behavior -- harmless even though this whole function is
            // unused dead code (see its own doc, Path A's preserved
            // investigation artifact).
            widget.grab_focus();
            let Some(button) = cef_mouse_button_from_gdk(event.button()) else {
                return glib::Propagation::Proceed;
            };
            let (x, y) = event.position();
            let ev = mouse_event(&glarea, x, y, event.state());
            let mut mgr = manager.borrow_mut();
            mgr.last_focus = Some(FocusTarget::Pane(key.clone()));
            if let Some(host) = mgr
                .panes
                .get(&key)
                .and_then(|p| p.browser_lifecycle.browser())
                .and_then(|b| b.host())
            {
                host.send_mouse_click_event(
                    Some(&ev),
                    button,
                    false as _,
                    event.click_count().unwrap_or(1) as _,
                );
            }
            glib::Propagation::Stop
        });
    }

    {
        let manager = manager.clone();
        let glarea = glarea.clone();
        let key = key.clone();
        hit_widget.connect_button_release_event(move |_widget, event| {
            let Some(button) = cef_mouse_button_from_gdk(event.button()) else {
                return glib::Propagation::Proceed;
            };
            let (x, y) = event.position();
            let ev = mouse_event(&glarea, x, y, event.state());
            if let Some(host) = manager
                .borrow()
                .panes
                .get(&key)
                .and_then(|p| p.browser_lifecycle.browser())
                .and_then(|b| b.host())
            {
                host.send_mouse_click_event(
                    Some(&ev),
                    button,
                    true as _,
                    event.click_count().unwrap_or(1) as _,
                );
            }
            glib::Propagation::Stop
        });
    }

    {
        let manager = manager.clone();
        let glarea = glarea.clone();
        let key = key.clone();
        hit_widget.connect_motion_notify_event(move |_widget, event| {
            let (x, y) = event.position();
            let ev = mouse_event(&glarea, x, y, event.state());
            if let Some(host) = manager
                .borrow()
                .panes
                .get(&key)
                .and_then(|p| p.browser_lifecycle.browser())
                .and_then(|b| b.host())
            {
                host.send_mouse_move_event(Some(&ev), false as _);
            }
            glib::Propagation::Proceed
        });
    }

    {
        let manager = manager.clone();
        let glarea = glarea.clone();
        let key = key.clone();
        hit_widget.connect_leave_notify_event(move |_widget, event| {
            let (x, y) = event.position();
            let ev = mouse_event(&glarea, x, y, event.state());
            if let Some(host) = manager
                .borrow()
                .panes
                .get(&key)
                .and_then(|p| p.browser_lifecycle.browser())
                .and_then(|b| b.host())
            {
                host.send_mouse_move_event(Some(&ev), true as _);
            }
            glib::Propagation::Proceed
        });
    }

    {
        let manager = manager.clone();
        let glarea = glarea.clone();
        let key = key.clone();
        // Sign/scale not manually verified against a real scroll gesture
        // this session (click forwarding was this session's actual scope --
        // wheel support is included since the plan named it, but treat this
        // one as unverified). CEF/Chromium's convention (positive delta_y ==
        // content scrolls up) is assumed to match GTK's own delta sign
        // as-is; flip/rescale here if manual testing shows it's inverted or
        // mis-scaled.
        hit_widget.connect_scroll_event(move |_widget, event| {
            const PIXELS_PER_SCROLL_UNIT: f64 = 40.0;
            let (dx, dy) = match event.direction() {
                gtk::gdk::ScrollDirection::Up => (0.0, 1.0),
                gtk::gdk::ScrollDirection::Down => (0.0, -1.0),
                gtk::gdk::ScrollDirection::Left => (1.0, 0.0),
                gtk::gdk::ScrollDirection::Right => (-1.0, 0.0),
                _ => event.delta(),
            };
            let (x, y) = event.position();
            let ev = mouse_event(&glarea, x, y, event.state());
            if let Some(host) = manager
                .borrow()
                .panes
                .get(&key)
                .and_then(|p| p.browser_lifecycle.browser())
                .and_then(|b| b.host())
            {
                host.send_mouse_wheel_event(
                    Some(&ev),
                    (dx * PIXELS_PER_SCROLL_UNIT) as i32,
                    (dy * PIXELS_PER_SCROLL_UNIT) as i32,
                );
            }
            glib::Propagation::Stop
        });
    }

    hit_widget
}
