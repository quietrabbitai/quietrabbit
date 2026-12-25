//! The commands `commands::cloud_chat_pane` and `main.rs` send to the pane host.
//! Platform-neutral (items.id=706): the Linux host and the stub for other
//! platforms both re-export it as `pane_host::PaneCommand`.

use crate::cloud_chat_gpu_pane::text_input::TextInput;
use crate::cloud_chat_gpu_pane::PaneKey;
use crate::commands::cloud_chat_pane::{
    PaneEventModifiers, PaneKeyEventType, PaneMouseButton, ZoomDirection,
};

/// What `PaneHost::dispatch` runs (a pane is opened by `pane_host::open`,
/// which reports back), dispatched
/// via `AppHandle::run_on_main_thread` from `commands::cloud_chat_pane`'s async
/// IPC handlers -- kept as a named enum (rather than inlining two separate
/// methods at each call site) purely for the same call-site clarity/logging
/// the old winit-user-event design had, even though there is no event queue
/// to dispatch through anymore.
#[derive(Debug, Clone)]
pub enum PaneCommand {
    Close {
        key: PaneKey,
    },
    /// items.id=359 piece 4: makes `key` (or none) the one pane that's
    /// actually composited/painted -- see `PaneManager::active_pane`'s own
    /// doc for the single-active-pane invariant this enforces.
    SetActivePane {
        key: Option<PaneKey>,
    },
    /// DOM-forwarded mouse press/release (items.id=257 Path B -- see the
    /// "Pane content click/mouse forwarding" section doc above). `x`/`y`
    /// arrive pane-local, in QR's webview CSS pixels -- see
    /// `forward_pane_mouse_click`'s own doc (commands/cloud_chat_pane.rs).
    MouseClick {
        key: PaneKey,
        x: f64,
        y: f64,
        button: PaneMouseButton,
        mouseup: bool,
        click_count: i32,
        buttons: u16,
        modifiers: PaneEventModifiers,
    },
    MouseMove {
        key: PaneKey,
        x: f64,
        y: f64,
        leaving: bool,
        buttons: u16,
        modifiers: PaneEventModifiers,
    },
    MouseWheel {
        key: PaneKey,
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        modifiers: PaneEventModifiers,
    },
    /// items.id=332: `windows_key_code`/`character` are already resolved
    /// from the DOM `KeyboardEvent` on the frontend side (see
    /// `forward_pane_key`'s own doc, commands/cloud_chat_pane.rs) -- this arm's
    /// job is only to build CEF's `KeyEvent` and call `send_key_event`.
    KeyEvent {
        key: PaneKey,
        event_type: PaneKeyEventType,
        windows_key_code: i32,
        /// DOM `KeyboardEvent.code` (items.id=1076).
        dom_code: String,
        character: u16,
        modifiers: PaneEventModifiers,
    },
    /// items.id=234: same shape as `MouseClick`/`MouseMove`/`MouseWheel`
    /// above, which are left untouched -- `key` is the *parent* pane's key
    /// (popups have no separate id-keyspace, see `PaneManager.popups`'s own
    /// doc), `x`/`y` are local to the popup's own on-screen rect, not the
    /// parent pane's.
    PopupMouseClick {
        key: PaneKey,
        x: f64,
        y: f64,
        button: PaneMouseButton,
        mouseup: bool,
        click_count: i32,
        buttons: u16,
        modifiers: PaneEventModifiers,
    },
    PopupMouseMove {
        key: PaneKey,
        x: f64,
        y: f64,
        leaving: bool,
        buttons: u16,
        modifiers: PaneEventModifiers,
    },
    PopupMouseWheel {
        key: PaneKey,
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        modifiers: PaneEventModifiers,
    },
    /// items.id=364: steps `key`'s tracked `PaneState.zoom_level` up/down/to
    /// zero and applies the resulting absolute level via
    /// `PendingAction::SetZoomLevel`. The pane's open popup, if any, takes the
    /// same level (`PaneManager::apply_zoom`, items.id=1006).
    AdjustZoom {
        key: PaneKey,
        direction: ZoomDirection,
    },
    /// items.id=367: popup counterpart to `KeyEvent` above -- same shape,
    /// `key` is the *parent* pane's key (see `PopupMouseClick`'s own doc for
    /// why). Previously missing entirely -- see `forward_popup_key`'s own
    /// doc (commands/cloud_chat_pane.rs) for the confirmed symptom this fixes.
    PopupKeyEvent {
        key: PaneKey,
        event_type: PaneKeyEventType,
        windows_key_code: i32,
        /// DOM `KeyboardEvent.code` (items.id=1076).
        dom_code: String,
        character: u16,
        modifiers: PaneEventModifiers,
    },
    /// items.id=1076: composed text for the pane.
    PaneText {
        key: PaneKey,
        input: TextInput,
    },
    /// items.id=1076: the same for its popup; `key` is the parent pane's.
    PopupText {
        key: PaneKey,
        input: TextInput,
    },
    /// items.id=853: the user closes `key`'s popup (the content-head popup
    /// close button, or Ctrl+W). `key` is the *parent* pane's key, as for
    /// every other popup command. The arm only queues the key on
    /// `popup_close_tx`; `drain_popup_close_requests` does the
    /// `force_close_popup` and the `cloud-chat-popup-closed` notification.
    ClosePopup {
        key: PaneKey,
    },
    /// items.id=368: reasserts activation on whichever single browser
    /// `PaneManager::last_focus` (a `FocusTarget`, not a bare `PaneKey`)
    /// says actually last held focus -- the active pane, OR its popup, never
    /// both -- after the whole app's OS-level window regains focus. Fired
    /// from `main.rs`'s `WindowEvent::Focused(true)` handler, not from any
    /// pane-local event, so no `key` field: unlike every other variant
    /// above, the target isn't known at the call site, only resolved here
    /// from `last_focus`.
    ///
    /// First attempt at this variant (2026-08-30) reasserted `active_pane`'s
    /// host AND its popup's host unconditionally, both every time -- Jason's
    /// live testing confirmed that fared worse specifically when a popup was
    /// the thing actually focused (see `FocusTarget`'s own doc), so this
    /// resolves to exactly one target instead. Same two calls, same order,
    /// as `set_active_pane`'s own "reclaim after being hidden" path
    /// (`was_hidden(false)` then `set_focus(true)`) -- that path already
    /// re-asserts unconditionally for an in-app click-to-reclaim-focus
    /// gesture (see its own doc for why it's not gated on equality); this is
    /// the same reclaim, just triggered by an OS-level focus round-trip
    /// instead of an in-app pane switch. Diagnostic logging elsewhere in
    /// this session (commands/cloud_chat_pane.rs, PaneCommand::MouseClick/
    /// KeyEvent above) already confirmed the click/key IPC path itself
    /// reaches CEF fine after such a round-trip -- this targets CEF's own
    /// browser-side activation state instead, since `set_focus(true)` alone
    /// (already fired on every mousedown, items.id=313) does not resolve the
    /// bug on its own.
    ReassertOsFocus,
}
