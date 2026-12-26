//! The boundary between the shared pane host (`pane_host`, `render`) and the
//! platform host under it (items.id=941, decisions.id=960). `linux/` is the
//! only implementer.
//!
//! The direction is two-way. The platform host DRIVES the shared host
//! (`PaneHost::resize`, `tick`, `pump_begin_frames`, `popup_layout`, then
//! `render::Compositor` to draw), and the shared host CALLS BACK through
//! [`PaneSurface`] for what only the platform can do.
//!
//! # What a host must supply outside the trait
//! - **Surface creation and destruction.** The host builds its surface or
//!   child windows beneath or above QR's webview and creates the wgpu device
//!   for `Compositor`. The shared host never asks for a surface per pane: each
//!   frame the host reads the content size, the pane layout
//!   (`PaneLayoutState`, fractions of the content area) and `popup_layout()`,
//!   and a host with one window per pane creates, moves and removes them from
//!   those. `ingest_pending` runs once per frame, `draw_into` once per target.
//! - **Install.** A constructor of its own that returns a
//!   `PaneHost::new(surface, app_handle)`.
//! - **Redraw.** Calling `tick` and drawing when asked (`request_redraw`). The
//!   shared host asks periodically itself while a pane is open, through
//!   `run_on_main_every` (items.id=1093).
//! - **Lifecycle** (main.rs, bootstrap.rs): CEF initialisation and its message
//!   pump, the profile directory, quit, signals, and the order at exit
//!   (`close_all_panes` before `cef::shutdown`).
//! - **Accelerated paint.** The capture of CEF's `AcceleratedPaintInfo`
//!   (`linux/gl_target.rs`) differs per OS and is not reached today.
//!
//! # Threading
//! Every method runs on the main thread. The shared host is `!Send` (it holds
//! `Rc`) and is reached only through a thread-local.
//!
//! # Re-entrancy
//! `pane_scale`, `release_pointer_grab`, `run_on_main_every`,
//! `is_command_modifier` and `native_key_code` are called while the shared
//! host's `PaneManager` is borrowed. No method may call back into the shared
//! host before it returns: the compiler does not check this, and a breach
//! panics at run time.

use std::rc::Rc;
use std::time::Duration;

use cef::MenuId;

use crate::cloud_chat_gpu_pane::render::LogicalSize;
use crate::commands::cloud_chat_pane::PaneEventModifiers;

/// A pane or popup context menu for the platform to show. The items and what
/// choosing one does are the shared host's; presenting it is the platform's.
pub(super) struct NativeMenu {
    /// Where to open, in view pixels of the content area.
    pub(super) x: i32,
    pub(super) y: i32,
    /// Label and command, in order. Never empty. A label is literal text: it can
    /// hold a host name, so the platform must not read a mark in it (`_` in GTK,
    /// `&` in Windows) as a shortcut.
    pub(super) items: Vec<(String, MenuId)>,
    /// Call exactly once: the chosen command, or `None` for a menu that was
    /// dismissed or could not be shown.
    pub(super) choose: Rc<dyn Fn(Option<MenuId>)>,
}

pub(super) trait PaneSurface {
    /// The content area in view pixels, for a pane about to open. `None` until
    /// the surface can draw.
    fn view_size_for_open(&self) -> Option<LogicalSize>;

    /// `k`, view pixels per CSS pixel of QR's own webview (pane_scale.rs).
    fn pane_scale(&self) -> f64;

    /// Asks for a frame.
    fn request_redraw(&self);

    /// Releases any pointer grab a closing popup may have left.
    fn release_pointer_grab(&self);

    fn present_context_menu(&self, menu: NativeMenu);

    /// Runs `tick` on the main loop every `interval` until it returns `false`.
    fn run_on_main_every(&self, interval: Duration, tick: Box<dyn FnMut() -> bool>);

    /// Reads the clipboard's text without blocking the main loop: `done` gets
    /// `None` when it holds none. `done` may run before this returns, so call
    /// it with nothing of the shared host borrowed (items.id=1026).
    fn read_clipboard_text(&self, done: Box<dyn FnOnce(Option<String>)>);

    /// Whether the platform's command key (Ctrl on Linux) is held, for the
    /// copy and paste bridge.
    fn is_command_modifier(&self, modifiers: &PaneEventModifiers) -> bool;

    /// CEF's `native_key_code` for a forwarded key, from the DOM
    /// `KeyboardEvent.code`, which every host's webview reports
    /// (items.id=1076). 0 for one it does not know. Never log it: it names the
    /// key the user pressed.
    fn native_key_code(&self, dom_code: &str) -> i32;
}
