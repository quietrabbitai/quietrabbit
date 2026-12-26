//! Single-window pane host -- multi-pane, on-demand (items.id=202
//! piece 5, items.id=223), single-window compositing (items.id=202 real
//! positioning fix, 2026-08-07).
//!
//! items.id=941: this file is the shared half. It reaches the platform only
//! through `platform::PaneSurface`; the GTK widgets and GL target are in
//! `linux/`. The history below describes the Linux design.
//!
//! # What this replaces, and why
//! The prior design (this file, formerly `sync_window.rs`) gave every open
//! pane its own separate `winit::Window` and `wgpu::Surface`, manually kept
//! in sync with the main Tauri window via `window.set_outer_position()`/
//! `request_inner_size()`, driven by `window.inner_position()`/`inner_size()`
//! queried from the main window on every native `Moved`/`Resized` event
//! (main.rs). That query is confirmed broken on Wayland (manual verification,
//! 2026-08-07: pinned at a fixed, wrong `x=0,y=0` plus an oversized rect on
//! this dev machine's KDE/Wayland session -- consistent with the real
//! upstream issues tauri-apps/tauri#12411 and tauri-apps/tao#566). The
//! per-pane fraction math itself (`paneLayout.ts`, `PaneLayoutState`) was
//! never the problem and is unchanged by this rewrite.
//!
//! The real fix: every open pane now composites into ONE shared `gtk::GLArea`
//! widget, overlaid on top of Tauri's own webview widget inside Tauri's own
//! window (obtained via `tauri::WebviewWindow::gtk_window()`/`default_vbox()`)
//! -- not a separate OS window at all. wgpu presents into that GLArea's own
//! GL framebuffer via wgpu-hal's external-GL-context interop
//! (`wgpu_hal::gles::Adapter::new_external`, see render.rs), proven working
//! this session (matched `glReadPixels` across 19 frames, direct visual
//! confirmation of a wgpu-rendered pane composited over a real webview in one
//! window). This is not a workaround for the Wayland bug -- it deletes the
//! code path that has the bug. Window move/resize now costs zero Rust-side
//! geometry-query code: GTK relayouts the GLArea for free as an ordinary
//! child widget.
//!
//! **Linux only.** `gtk::GLArea` has no equivalent on Windows (WebView2/HWND)
//! or macOS (WKWebView/NSWindow) -- this reverses the "one manually-synced
//! architecture across all platforms" policy the old design in this file
//! stated, for Linux specifically. Every proven fact in this whole track
//! (isolation, native Wayland, NVIDIA/GBM, popup delegation) is Linux-only;
//! Windows/macOS need their own equivalent single-window host mechanism,
//! not designed here -- same practice as the rest of this track (ship the
//! Linux-verified result, scope other platforms as explicit future work).
//!
//! # winit is gone from `cloud_chat_gpu_pane` entirely
//! CEF's panes were never windowed to begin with
//! (`windowless_rendering_enabled: true` -- true off-screen rendering, per
//! decisions.id=699). The old per-pane `winit::Window` existed only to give
//! wgpu a presentation surface and an OS window to position-sync -- once
//! wgpu presents into GTK's own GLArea framebuffer instead, that whole layer
//! (`winit::Window`, `winit::EventLoop`, `EventLoopProxy`,
//! `ApplicationHandler`) has no remaining job. This also structurally
//! obsoletes the freeze-bug heartbeat hack that used to live in main.rs (a
//! 16ms `run_on_main_thread(|| {})` loop whose entire purpose was forcing
//! `tao`'s own blocking GTK loop to notice a second, GTK-invisible
//! winit/Wayland connection). With no second event loop, there is no second
//! connection for `tao` to be blind to -- GTK's own main loop already owns
//! the GLArea's draw cycle as a first-class `GSource` (the periodic redraw
//! of `RedrawTimer`, running only while a pane is open, and the GLArea's own
//! `render`/`resize` signals). This is the expected, structural consequence of removing the
//! thing that caused the freeze bug -- worth verifying under sustained use,
//! not just asserting from the argument (see the harness's own manual
//! verification).
//!
//! # What's unchanged from the old design
//! `BrowserLifecycle`/`PendingAction`/`apply_action` (CEF browser
//! creation/navigation state machine), `PaneCommand::{Open,Close}`'s meaning,
//! `PaneKey` (provider ID), the on-demand lifecycle (items.id=223 -- nothing
//! is created until `PaneHost::open_pane` is called), and every CEF-facing
//! piece of render.rs (`PaneRenderHandler`, paint callbacks, `PANE_TEXTURES`,
//! `ClientBuilder`, `LifeSpanHandler`) are all untouched -- already correctly
//! keyed by `PaneKey`, already orthogonal to windowing.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use tauri::Manager;
use tauri_plugin_clipboard_manager::ClipboardExt;

#[cfg(debug_assertions)]
use crate::cloud_chat_gpu_pane::diag;
use crate::cloud_chat_gpu_pane::live_browsers::BROWSERS;
use crate::cloud_chat_gpu_pane::mailbox::Dispose;
use cef::{
    ImplBrowser, ImplBrowserHost, ImplFrame, ImplRunContextMenuCallback, MenuId, MouseButtonType,
    MouseEvent,
};

use crate::cloud_chat_gpu_pane::key_input::{
    self, Chord, Compositions, Fallback, Input, KeyInput, PendingPastes, TextInput,
};
use crate::cloud_chat_gpu_pane::mailbox::{mailbox, MailReceiver};
use crate::cloud_chat_gpu_pane::nav_hosts::{ExternalLink, HostSet};
pub use crate::cloud_chat_gpu_pane::pane_command::PaneCommand;
use crate::cloud_chat_gpu_pane::pane_scale::{
    css_to_view, effective_zoom_level, popup_extent, step_user_level, ZoomSync,
};
use crate::cloud_chat_gpu_pane::platform::{NativeMenu, PaneSurface};
use crate::cloud_chat_gpu_pane::render::{
    ClientBuilder, ContextMenuRequested, ContextMenuSurface, LoadSignals, LogicalSize, PaneNav,
    PaneRenderHandler, PopupLifecycleEvent, PopupRequested,
};
use crate::cloud_chat_gpu_pane::{lock_recover, PaneKey};
use crate::commands::cloud_chat_pane::{
    PaneKeyEventType, PaneLayoutState, PaneMouseButton, PaneNotLoadedPayload, PaneRectFraction,
    PopupClosedPayload, PopupOpenedPayload, ZoomDirection,
};
use crate::provider_credentials::opener::{SystemOpener, UrlOpener};

/// Lifecycle of one pane's CEF browser -- unchanged from the prior design.
#[allow(dead_code)] // Closing/Closed: no code path drives these yet --
                    // close_pane goes straight from Ready to removing the
                    // PaneState entirely rather than passing through this
                    // enum's own Closing/Closed states. Kept per the
                    // finalized design; wire them if a graceful (non-forced)
                    // close path is ever needed.
enum BrowserLifecycleState {
    Uninitialized,
    Creating,
    Ready(cef::Browser),
    Closing,
    Closed,
}

/// Deferred until the browser is `Ready`; applied immediately if it already
/// is. Failure policy: every failed apply gets an unconditional log::warn! --
/// no retry, no completion signal.
#[derive(Debug)]
#[allow(dead_code)] // SetCookie: explicit stub -- no cookie-manager API is
                    // wired at this layer (cookie persistence is handled at
                    // the commands::cloud_chat_pane layer, around this pane's
                    // open/close, not per-action here).
enum PendingAction {
    Navigate(String),
    SetCookie {
        name: String,
        value: String,
    },
    /// items.id=359 piece 4: the actual "deactivated/minimized pane"
    /// mechanism -- CEF's own hook for "keep this browser's state alive
    /// but stop painting/compositing it" (`ImplBrowserHost::was_hidden`).
    /// Distinct from `Close`: a hidden pane keeps its `BrowserLifecycle`,
    /// its CEF `Browser`, and (per `PaneManager::active_pane`'s own doc)
    /// stays reachable to reactivate without reloading.
    SetHidden(bool),
    /// items.id=364: absolute CEF zoom level (Chromium's own `1.2^level`
    /// convention, 0.0 = 100%). It is the effective level, which includes the
    /// pane scale (items.id=1006); `PaneManager::apply_zoom` is the one place
    /// that computes it.
    SetZoomLevel(f64),
}

pub(super) struct BrowserLifecycle {
    state: BrowserLifecycleState,
    pending: Vec<PendingAction>,
    /// items.id=1025 (M-13): the queued actions wait, after the browser is
    /// created, for site data left from an earlier session to be cleared.
    hold_first_load: bool,
    /// The clear was not answered, so this browser never loaded its page.
    first_load_refused: bool,
}

impl BrowserLifecycle {
    fn new() -> Self {
        Self {
            state: BrowserLifecycleState::Uninitialized,
            pending: Vec::new(),
            hold_first_load: false,
            first_load_refused: false,
        }
    }

    /// Keep the queued actions (the first page load) back until
    /// `release_first_load` or `drop_first_load`.
    fn hold_first_load(&mut self) {
        self.hold_first_load = true;
    }

    fn is_holding_first_load(&self) -> bool {
        self.hold_first_load
    }

    /// The clear was answered: apply what was queued.
    fn release_first_load(&mut self) {
        self.hold_first_load = false;
        if let BrowserLifecycleState::Ready(browser) = &self.state {
            let browser = browser.clone();
            for action in self.pending.drain(..) {
                if let Err(e) = apply_action(&browser, &action) {
                    log::warn!(
                        "cloud_chat_gpu_pane: queued action failed on drain: {action:?}: {e}"
                    );
                }
            }
        }
    }

    /// The clear was not answered: the page is not loaded. The frontend says so
    /// in the pane's place (items.id=1093); closing the pane and opening it
    /// again, its "Try again", sends the clear again. The other queued actions
    /// still apply.
    fn drop_first_load(&mut self) {
        self.first_load_refused = true;
        self.pending
            .retain(|a| !matches!(a, PendingAction::Navigate(_)));
        self.release_first_load();
    }

    /// `true` (and transitions to `Creating`) only the first time this is
    /// called while `Uninitialized`.
    fn start_creation(&mut self) -> bool {
        if matches!(self.state, BrowserLifecycleState::Uninitialized) {
            self.state = BrowserLifecycleState::Creating;
            true
        } else {
            false
        }
    }

    /// Called once this pane's `browser_ready_rx` yields a `Browser` --
    /// transitions to `Ready` and drains anything queued while
    /// `Uninitialized`/`Creating`.
    fn on_created(&mut self, browser: cef::Browser) {
        self.state = BrowserLifecycleState::Ready(browser.clone());
        if self.hold_first_load {
            return;
        }
        for action in self.pending.drain(..) {
            if let Err(e) = apply_action(&browser, &action) {
                log::warn!("cloud_chat_gpu_pane: queued action failed on drain: {action:?}: {e}");
            }
        }
    }

    fn enqueue(&mut self, action: PendingAction) {
        match &self.state {
            BrowserLifecycleState::Ready(browser) if !self.hold_first_load => {
                if let Err(e) = apply_action(browser, &action) {
                    log::warn!("cloud_chat_gpu_pane: action failed immediately: {action:?}: {e}");
                }
            }
            _ => self.pending.push(action),
        }
    }

    pub(super) fn browser(&self) -> Option<&cef::Browser> {
        match &self.state {
            BrowserLifecycleState::Ready(browser) => Some(browser),
            _ => None,
        }
    }
}

fn apply_action(browser: &cef::Browser, action: &PendingAction) -> Result<(), String> {
    match action {
        PendingAction::Navigate(url) => {
            let Some(frame) = browser.main_frame() else {
                return Err("browser has no main_frame yet".to_string());
            };
            frame.load_url(Some(&cef::CefString::from(url.as_str())));
            Ok(())
        }
        PendingAction::SetCookie { .. } => {
            Err("SetCookie not yet supported at this layer".to_string())
        }
        PendingAction::SetHidden(hidden) => {
            let Some(host) = browser.host() else {
                return Err("browser has no host yet".to_string());
            };
            host.was_hidden(*hidden as _);
            Ok(())
        }
        PendingAction::SetZoomLevel(level) => {
            let Some(host) = browser.host() else {
                return Err("browser has no host yet".to_string());
            };
            host.set_zoom_level(*level);
            Ok(())
        }
    }
}

const OPEN_FAILED_MESSAGE: &str = "Cloud Chat could not open this provider. Check the log.";

/// items.id=1026: how long a paste waits for the clipboard's owner.
const PASTE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// items.id=364: see `PaneManager::adjust_zoom`'s own doc for why 0.5.
const ZOOM_LEVEL_STEP: f64 = 0.5;
/// `1.2^-6 ~= 33%` -- far enough out to be clearly a deliberate floor, not a
/// value anyone would reach by mis-clicking a few times.
const ZOOM_LEVEL_MIN: f64 = -6.0;
/// `1.2^6 ~= 299%` -- symmetric ceiling, same reasoning as `ZOOM_LEVEL_MIN`.
/// A step also stops where the pane scale `k` leaves nothing more to show
/// (`pane_scale::step_user_level`): 250% at `k` = 2.
const ZOOM_LEVEL_MAX: f64 = 6.0;
/// The user zoom level a new pane starts at and Ctrl+0 returns to. 0.0 is
/// 100%: the same CSS pixel as QR's own interface (items.id=1006). This is the
/// user's level; CEF is given `pane_scale::effective_zoom_level` of it.
const DEFAULT_ZOOM_LEVEL: f64 = 0.0;

/// Per-pane state. No `window`/per-pane `render_state` fields (one shared
/// `RenderState` for the whole app now, owned by `PaneHost` -- see its own
/// doc). No `last_requested_size`/maximize-fighting guard either -- that
/// existed to stop a separate OS window's `sync_to()` calls from fighting a
/// user who manually maximized/tiled/resized that window directly; there is
/// no second OS window here for a user to grab.
/// items.id=1025 (M-13): how many of these panes may be using the listed
/// origins. Left-over site data is cleared before a new pane loads when none
/// is.
fn panes_free_to_load<'a>(panes: impl Iterator<Item = &'a BrowserLifecycle>) -> usize {
    panes
        .filter(|pane| !pane.hold_first_load && !pane.first_load_refused)
        .count()
}

pub(super) struct PaneState {
    pub(super) browser_lifecycle: BrowserLifecycle,
    // Arc<Mutex<>>, not Rc<RefCell<>> -- shared with PaneRenderHandler, whose
    // view_rect runs on CEF's UI thread while this pane's own resize-sync
    // (`PaneHost::tick`/`resize`, main thread) writes it.
    // See PaneRenderHandler::size docs (render.rs) for why this must not be
    // an Rc<RefCell<>> under multi_threaded_message_loop=true (items.id=203
    // audit, 2026-08-03) -- unchanged reasoning, still two real OS threads.
    browser_size: Arc<Mutex<LogicalSize>>,
    /// Receives the constructed `Browser` from `LifeSpanHandler::on_after_created`
    /// (see render.rs docs) -- CEF's UI thread delivers it here since
    /// creation is async under multi_threaded_message_loop. Drained on every
    /// render tick (`PaneHost::tick`), same role as the old
    /// design's per-tick `pump()`.
    browser_ready_rx: Option<MailReceiver<cef::Browser>>,
    /// The physical pixel size (whole window content area x this pane's own
    /// `PaneRectFraction`) last applied to `browser_size`/CEF's
    /// `was_resized()`. Compared against the freshly-computed size on every
    /// render tick so `was_resized()` is only called on an actual change,
    /// not once per frame unconditionally -- the per-pane equivalent of the
    /// old design's `RESIZE_DEBOUNCE`, but a plain equality check rather
    /// than a timer: there is no external window-manager gesture to
    /// coalesce here, just this app's own layout math re-running each tick.
    last_applied_size: Option<(u32, u32)>,
    /// items.id=364: this pane's user zoom level (0.0 = 100% of QR's own
    /// interface, Chromium's `1.2^level` convention), without the pane scale
    /// (items.id=1006) -- tracked here rather
    /// than read back from CEF, since `AdjustZoom`'s in/out/reset steps need
    /// a value to compute *from* even while `browser_lifecycle` is still
    /// `Creating`/`Uninitialized` (mirrors why `active_pane` is tracked on
    /// `PaneManager` rather than queried from GTK/CEF state each time).
    zoom_level: f64,
    /// The pane render handler's generation, retired when the pane closes
    /// (cache_gate).
    generation: u64,
}

/// items.id=234: lifecycle of one popup's CEF browser. Unlike
/// `BrowserLifecycleState` (panes), there is no `Closing`/`Closed`
/// mid-state here -- a popup goes straight from `Creating` to being removed
/// from `PaneManager.popups` entirely (`force_close_popup`), same as
/// `close_pane` already does for panes.
enum PopupLifecycleState {
    Creating,
    Ready(cef::Browser),
    /// No producer wires this yet (`on_before_popup_aborted`, the CEF
    /// signal for a popup that failed to construct, is not hooked up in
    /// this item's scope) -- reserved should that ever be added, same
    /// forward-compatible-but-currently-dead-code precedent as
    /// `BrowserLifecycleState::Closing`/`Closed` above.
    #[allow(dead_code)]
    Failed(String),
}

impl PopupLifecycleState {
    fn browser(&self) -> Option<&cef::Browser> {
        match self {
            PopupLifecycleState::Ready(browser) => Some(browser),
            _ => None,
        }
    }
}

/// items.id=234: one open popup's bookkeeping -- parallel to `PaneState`,
/// but much simpler (a popup never navigates on the host's behalf, has no
/// `PendingAction` queue, and is force-closed rather than gracefully torn
/// down, see `force_close_popup`).
pub(super) struct PopupState {
    lifecycle: PopupLifecycleState,
    /// Drained once per GTK render tick (`drain_popup_events`), same role
    /// as `PaneState.browser_ready_rx` -- see `PopupLifecycleEvent`'s own
    /// doc (render.rs) for why this needs two variants where a pane's
    /// channel only ever needed one.
    events_rx: MailReceiver<PopupLifecycleEvent>,
    /// Shared with `PopupRenderHandler`'s `view_rect` (CEF's UI thread) --
    /// same `Arc<Mutex<>>` reasoning as `PaneState.browser_size`.
    size: Arc<Mutex<LogicalSize>>,
    /// This popup's on-screen rect, as a fraction of the whole GLArea --
    /// resolved once at creation (`resolve_popup_rect`) and never
    /// recomputed from anything the page itself requests (items.id=234
    /// plan, Judgment call 6.5: no page-initiated popup resize support).
    pub(super) rect: PaneRectFraction,
    last_applied_size: Option<(u32, u32)>,
    /// The popup render handler's generation, retired when the popup closes
    /// however it closes (cache_gate).
    generation: u64,
}

/// One notification `drain_popup_requests`/`drain_popup_events`/
/// `drain_popup_close_requests` produced this tick, for `PaneHost::tick`
/// (which has `app_handle` in scope) to turn into
/// an actual `AppHandle::emit` call -- kept out of `PaneManager` itself so
/// this plain-data struct stays free of any Tauri dependency, matching
/// `sync_pane_sizes`/`drain_ready_browsers`'s own existing convention of
/// taking only what they need (never `AppHandle`) and leaving IPC/event
/// concerns to their caller.
pub(super) enum PopupNotification {
    Opened {
        key: PaneKey,
        rect: PaneRectFraction,
    },
    Closed {
        key: PaneKey,
    },
}

/// items.id=368: which single CEF `Browser` -- a pane's own, or its open
/// popup's -- last received a real user interaction (mousedown or a key
/// event). A pane and its popup are two independent `Browser`s (see
/// `PopupState`'s own doc), and only one of them should ever be told it's
/// focused at a time; `PaneKey` alone (this codebase's existing
/// `focused_pane` field, before this) can't distinguish the two, since a
/// popup has no separate id-keyspace and both `MouseClick`/`PopupMouseClick`
/// wrote the same parent-pane key into it. That ambiguity was confirmed live
/// (Jason, 2026-08-30): reasserting `was_hidden(false)`/`set_focus(true)` on
/// *both* the pane's and the popup's host unconditionally on OS-level window
/// refocus (this fix's first attempt) worked worse specifically when a popup
/// was the thing that had actually been interacted with -- the two browsers
/// contending for focus, rather than only the one that should hold it being
/// reasserted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FocusTarget {
    Pane(PaneKey),
    /// `PaneKey` here is the *parent* pane's key, same convention as
    /// `PopupMouseClick`/`PopupKeyEvent`'s own `key` field.
    Popup(PaneKey),
}

/// items.id=1093: which of these panes never loaded their page.
fn unloaded_panes<'a>(
    panes: impl Iterator<Item = (&'a PaneKey, &'a BrowserLifecycle)>,
) -> Vec<PaneKey> {
    panes
        .filter(|(_, pane)| pane.first_load_refused)
        .map(|(key, _)| key.clone())
        .collect()
}

/// How often an open pane is redrawn (~60 fps, CEF's own
/// `WINDOWLESS_FRAME_RATE`). Each redraw runs `PaneHost::tick` and sends the
/// panes their begin frames, so a pane with no redraws freezes.
const REDRAW_EVERY: std::time::Duration = std::time::Duration::from_millis(16);

/// The periodic redraw, running only while a pane is open (items.id=1093: it
/// ran for the app's whole life, waking the main thread ~62 times a second
/// with no pane at all). `pane_opened` is the only place the open-pane count
/// goes up, so a pane cannot be counted without the timer running. The timer
/// ends itself on the first tick that finds no pane. Main thread only, so no
/// open can fall between that check and the disarm.
#[derive(Default)]
struct RedrawTimer {
    armed: Rc<Cell<bool>>,
}

impl RedrawTimer {
    /// Counts one more open pane and starts the timer if it is not running.
    fn pane_opened(&self, surface: &Rc<dyn PaneSurface>, open_panes: &Arc<AtomicUsize>) {
        open_panes.fetch_add(1, Ordering::Relaxed);
        if self.armed.replace(true) {
            return;
        }
        let armed = self.armed.clone();
        let open_panes = open_panes.clone();
        let target = surface.clone();
        surface.run_on_main_every(
            REDRAW_EVERY,
            Box::new(move || {
                if open_panes.load(Ordering::Relaxed) == 0 {
                    armed.set(false);
                    return false;
                }
                target.request_redraw();
                true
            }),
        );
    }
}

/// One shared render target's worth of pane bookkeeping. Not a
/// `winit::ApplicationHandler` anymore -- a plain struct, driven by the
/// platform surface's render ticks instead of a winit event loop.
pub(super) struct PaneManager {
    /// `IndexMap`, not `HashMap`: insertion order == pane open order, useful
    /// for anything that wants a stable display order (e.g. the frontend's
    /// own column assignment). No `window_ids` reverse lookup anymore --
    /// there's only one real window now, no per-pane `WindowId` to dispatch
    /// on.
    pub(super) panes: IndexMap<PaneKey, PaneState>,
    /// items.id=1025 (M-13): the clear waiting panes hold their first page
    /// for, and the pane whose browser sent it.
    first_load_clear: Option<(
        PaneKey,
        crate::cloud_chat_gpu_pane::site_data::FirstLoadClear,
    )>,
    /// items.id=1093: panes refused their page since the last tick, to be
    /// reported to the frontend.
    newly_unloaded: Vec<PaneKey>,
    /// Live count -- incremented on `Open`, decremented on `Close`. The
    /// redraw timer runs while it is above zero.
    pub(super) open_pane_count: Arc<AtomicUsize>,
    redraw: RedrawTimer,
    /// Set on pointer-down inside a pane's rect, resolved by the frontend's
    /// own DOM hit-testing and forwarded via `forward_pane_mouse_click`
    /// (items.id=257, Path B redesign -- see `PaneHost::dispatch`'s
    /// `PaneCommand::MouseClick` arm). Originally just `Option<PaneKey>`
    /// (keyboard-routing bookkeeping, items.id=332) -- widened to
    /// `FocusTarget` (items.id=368) so a pane and its open popup, two
    /// independent `Browser`s, are distinguishable: see `FocusTarget`'s own
    /// doc for why that distinction turned out to matter. Set on every
    /// mousedown/key event in `PaneCommand::MouseClick`/`KeyEvent`/
    /// `PopupMouseClick`/`PopupKeyEvent`, read by `close_pane` (to release
    /// CEF focus before a focus-holding pane closes) and by
    /// `PaneCommand::ReassertOsFocus` (to know which single browser to
    /// reassert on OS-level window refocus).
    pub(super) last_focus: Option<FocusTarget>,
    /// items.id=1026: pastes waiting for the clipboard (key_input.rs).
    pastes: PendingPastes<FocusTarget>,
    /// items.id=1076: which browsers have a live composition (key_input.rs).
    compositions: Compositions<FocusTarget>,
    /// items.id=234: one active popup per pane (Judgment call 6.1 -- OAuth
    /// login is inherently single-popup; opening a second for the same
    /// pane replaces the first, see `drain_popup_requests`), keyed by the
    /// *parent* pane's `PaneKey`, not a separate popup-id keyspace.
    pub(super) popups: HashMap<PaneKey, PopupState>,
    /// Fed by `PaneLifeSpanHandler::on_before_popup` (render.rs, CEF's UI
    /// thread) via `popup_requested_tx`'s paired sender, cloned into each
    /// pane's `PaneLifeSpanHandler` at `open_pane` time. Drained once per
    /// GTK render tick (`drain_popup_requests`), which does have the GTK
    /// main thread's own `glarea_size` needed to resolve the popup's rect.
    popup_requested_tx: std::sync::mpsc::Sender<PopupRequested>,
    popup_requested_rx: std::sync::mpsc::Receiver<PopupRequested>,
    /// Fed by `PaneLoadHandler::on_load_start` (render.rs, CEF's UI thread,
    /// main-frame navigations of a PARENT pane's own browser only -- see
    /// that handler's doc for why this is structurally never fed by a
    /// popup's own navigation) via `popup_close_tx`'s paired sender, cloned
    /// into each pane's `PaneLoadHandler` at `open_pane` time. Drained once
    /// per GTK render tick (`drain_popup_close_requests`).
    popup_close_tx: std::sync::mpsc::Sender<PaneKey>,
    popup_close_rx: std::sync::mpsc::Receiver<PaneKey>,
    /// items.id=1006: fed by the pane and popup load handlers (CEF's UI
    /// thread) with the pane's key; drained by `sync_zoom` each render tick.
    page_loaded_tx: std::sync::mpsc::Sender<PaneKey>,
    page_loaded_rx: std::sync::mpsc::Receiver<PaneKey>,
    zoom_sync: ZoomSync,
    /// items.id=1006: the pane scale as of the last render tick.
    scale: f64,
    /// items.id=379: mirrors `popup_requested_tx/rx` exactly -- fed by
    /// `PaneContextMenuHandler`/`PopupContextMenuHandler::run_context_menu`
    /// (render.rs, CEF's UI thread) via this sender's paired clone, threaded
    /// into each pane's `ClientBuilder::build` call (and, for a popup, its
    /// parent's `PaneLifeSpanHandler::on_before_popup`) at construction
    /// time. Drained once per GTK render tick (`drain_context_menu_requests`),
    /// which does have the GTK main thread's own `glarea`/`layout` needed to
    /// resolve an on-screen rect and pop a native `gtk::Menu`.
    context_menu_requested_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
    context_menu_requested_rx: std::sync::mpsc::Receiver<ContextMenuRequested>,
    /// items.id=359 (rail+content-pane redesign): the one pane, if any,
    /// that is actually composited/painted right now -- every other open
    /// pane is "loaded" (browser alive, `was_hidden(true)`, reachable
    /// without a reload) but shown nowhere. This is the real invariant
    /// the rail model enforces ("only one provider is ever rendered at
    /// full size at a time"), tracked centrally here rather than as a
    /// per-`PaneState` boolean, since "which one" is the whole point, not
    /// an independent per-pane fact. Updated only by `set_active_pane`
    /// and, defensively, by `close_pane` (closing the active pane clears
    /// this rather than leaving it dangling).
    pub(super) active_pane: Option<PaneKey>,
    /// items.id=334: needed to construct each pane/popup's render handler
    /// with a `request_redraw` (render.rs) capability -- see its own doc.
    app_handle: tauri::AppHandle,
    surface: Rc<dyn PaneSurface>,
}

impl PaneManager {
    /// Opens a pane and dispatches CEF browser creation immediately -- no
    /// more "wait for this pane's first window redraw" deferral. That
    /// deferral existed because Phase A/B's per-pane browser creation needed
    /// this pane's own `Window` to exist first; under single-window
    /// compositing the shared `RenderState`/`GLArea` already exists (built
    /// once, at GTK realize time, before any pane can open at all -- see
    /// `linux::surface::install`), so the old precondition for deferring is
    /// gone.
    fn open_pane(
        &mut self,
        key: PaneKey,
        url: String,
        login_hosts: Arc<HostSet>,
        initial_logical_size: LogicalSize,
    ) -> Result<(), String> {
        if self.panes.contains_key(&key) {
            log::warn!(
                "cloud_chat_gpu_pane::pane_host: open requested for already-open pane {key:?} -- ignoring"
            );
            return Ok(());
        }

        // accelerated_osr is always enabled for the `cef` dependency (see
        // Cargo.toml) -- the platform check alone determines whether the
        // shared-texture path is used vs. the software on_paint fallback.
        let accelerated_osr = cfg!(any(
            target_os = "macos",
            target_os = "windows",
            target_os = "linux"
        ));
        let window_info = cef::WindowInfo {
            windowless_rendering_enabled: true as _,
            // items.id=257 root cause (2026-08-28): the `cef` crate's Linux
            // DMA-BUF importer (osr_texture_import/dmabuf.rs,
            // `DmaBufImporter::supports_hardware_acceleration`) only ever
            // succeeds when the wgpu `Device` is Vulkan-backed
            // (`vulkan::is_vulkan_backend`) -- this app's `Device` is always
            // GLES-backed (`wgpu_hal::gles::Adapter::new_external`, required
            // to interop with GTK's own native GL context), so that check
            // always fails and it silently falls back to
            // `texture::create_fallback`, a freshly-allocated,
            // NEVER-WRITTEN-TO (all-zero/black) placeholder texture -- no
            // error, no warning, just a permanently blank pane. Confirmed
            // live: forcing the fragment shader's output alpha to 1.0
            // revealed solid black, not real page content. `shared_texture_
            // enabled = false` routes CEF into its software OSR path
            // instead (`on_paint`, real CPU pixel buffer), which this
            // codebase already fully implements (`PendingPaint::Software` ->
            // `resolve_bind_group`'s `queue.write_texture` call) -- it was
            // simply unreachable while shared-texture mode was on, since CEF
            // never calls `on_paint` once `shared_texture_enabled` is true.
            shared_texture_enabled: false as _,
            external_begin_frame_enabled: accelerated_osr as _,
            ..Default::default()
        };
        let browser_settings = cef::BrowserSettings {
            windowless_frame_rate: crate::cloud_chat_gpu_pane::render::WINDOWLESS_FRAME_RATE,
            ..Default::default()
        };

        let (render_handler, browser_size) =
            PaneRenderHandler::new(initial_logical_size, key.clone(), self.app_handle.clone());
        let generation = render_handler.generation();

        // No per-pane RequestContext (items.id=224 resolution,
        // decisions.id=711): CEF's Chrome-runtime ChromeBrowserContext
        // structurally rejects any second RequestContext -- every pane uses
        // CEF's one working global context (request_context=None below).
        // Per-provider cookie *persistence* across app restarts is handled
        // at the QR application layer instead -- see
        // commands/cloud_chat_pane.rs::open_cloud_chat_gpu_panes/close_cloud_chat_gpu_pane.
        let mut browser_lifecycle = BrowserLifecycle::new();
        // items.id=1025 (M-13): origins still listed with no other pane free
        // to load are left from an earlier session; the first page waits for
        // their site data to be cleared (see settle_first_loads).
        if crate::cloud_chat_gpu_pane::site_data::must_clear_before_first_load(
            panes_free_to_load(self.panes.values().map(|p| &p.browser_lifecycle)),
            crate::cloud_chat_gpu_pane::site_data::all_origins().len(),
        ) {
            browser_lifecycle.hold_first_load();
        }
        let (tx, rx) = mailbox();
        browser_lifecycle.start_creation();
        BROWSERS.asked();
        let created = cef::browser_host_create_browser(
            Some(&window_info),
            Some(&mut ClientBuilder::build(
                render_handler,
                tx,
                self.popup_requested_tx.clone(),
                LoadSignals {
                    popup_close: self.popup_close_tx.clone(),
                    page_loaded: self.page_loaded_tx.clone(),
                },
                self.context_menu_requested_tx.clone(),
                self.app_handle.clone(),
                PaneNav::new(key.clone(), login_hosts),
            )),
            None,
            Some(&browser_settings),
            None,
            None,
        );
        log::info!(
            "cloud_chat_gpu_pane::pane_host: browser_host_create_browser (async, pane={key}) dispatched -> {created}"
        );
        if created == 0 {
            BROWSERS.refused();
            crate::cloud_chat_gpu_pane::render::forget_pane(&key, generation);
            return Err(OPEN_FAILED_MESSAGE.to_string());
        }
        browser_lifecycle.enqueue(PendingAction::Navigate(url));
        // items.id=359 piece 4: a newly-opened pane starts deactivated
        // by default -- the caller (commands::cloud_chat_pane::open_cloud_chat_gpu_panes)
        // always follows Open with an explicit set_active_pane call for
        // the "idle row -> load and activate in one step" case, but
        // defaulting to hidden here (rather than assuming the caller's
        // next call arrives before this pane's first paint) means there
        // is no window where a pane composites before this item's rail
        // model has actually decided it should. Queued the same way
        // Navigate is -- applied immediately if the browser is already
        // Ready, deferred otherwise.
        browser_lifecycle.enqueue(PendingAction::SetHidden(true));
        // items.id=1006: no zoom here. Chromium drops a level set before
        // a page has committed; the load handlers ask for it instead.

        self.panes.insert(
            key,
            PaneState {
                browser_lifecycle,
                browser_size,
                browser_ready_rx: Some(rx),
                last_applied_size: None,
                zoom_level: DEFAULT_ZOOM_LEVEL,
                generation,
            },
        );
        self.redraw
            .pane_opened(&self.surface, &self.open_pane_count);
        Ok(())
    }

    fn close_pane(&mut self, key: &PaneKey) {
        // items.id=234: force-close this pane's own popup, if any, before
        // its browser goes away -- must run before shift_remove below,
        // since force_close_popup's own defensive parent-grab-release
        // still needs to find this pane in self.panes.
        self.force_close_popup(key);

        let Some(pane) = self.panes.shift_remove(key) else {
            return;
        };
        // The clear's answers come from the browser that sent it: with that
        // one gone, another waiting pane sends it again.
        if self
            .first_load_clear
            .as_ref()
            .is_some_and(|(k, _)| k == key)
        {
            self.first_load_clear = None;
        }
        // items.id=622: the last pane to close takes every recorded origin's
        // site data with it (see site_data); a close while another pane is open
        // leaves it alone.
        let last_pane =
            crate::cloud_chat_gpu_pane::site_data::should_clear_on_close(self.panes.len());
        // Forced close (no unload-confirmation dance) -- a user-initiated
        // pane close (items.id=223's whole trigger), not a navigation-away
        // the page itself might want to intercept.
        // items.id=1026 (PANE-3): a browser delivered but not yet picked up
        // is closed like any other, the last pane's site-data clear included.
        // One still being created is closed as it arrives (mailbox.rs).
        let browser = pane.browser_lifecycle.browser().cloned().or_else(|| {
            pane.browser_ready_rx
                .as_ref()
                .and_then(MailReceiver::try_recv)
        });
        if let Some(host) = browser.and_then(|b| b.host()) {
            // items.id=313: release CEF's own focus state before the
            // browser goes away, if this pane was the one holding it.
            if self.last_focus == Some(FocusTarget::Pane(key.clone())) {
                host.set_focus(false as _);
            }
            if last_pane {
                crate::cloud_chat_gpu_pane::site_data::clear_all_then_close(host, &*self.surface);
            } else {
                host.close_browser(true as _);
            }
        }
        crate::cloud_chat_gpu_pane::render::forget_pane(key, pane.generation);
        self.open_pane_count.fetch_sub(1, Ordering::Relaxed);
        // force_close_popup above already dropped this pane's own popup, if
        // any -- clear last_focus for either variant keyed to this pane
        // (Pane or Popup), not just Pane, so a stale reference to a
        // now-closed popup can't linger.
        match &self.last_focus {
            Some(FocusTarget::Pane(k)) | Some(FocusTarget::Popup(k)) if k == key => {
                self.last_focus = None;
            }
            _ => {}
        }
        // items.id=359: a closed active pane must not leave active_pane
        // dangling.
        if self.active_pane.as_ref() == Some(key) {
            self.active_pane = None;
        }
    }

    /// items.id=622: clears the cache and the site data of every origin any
    /// pane has loaded this session, reporting through `tracker`. CEF has one
    /// global profile, so one pane's browser is enough for all origins,
    /// including those of panes already closed; with no browser up there is
    /// nothing to send it through.
    fn clear_site_data_all(
        &self,
        tracker: &Arc<crate::cloud_chat_gpu_pane::site_data::Tracker>,
    ) -> Option<Vec<String>> {
        let host = self
            .panes
            .values()
            .find_map(|pane| pane.browser_lifecycle.browser().and_then(|b| b.host()));
        match host {
            Some(host) => {
                let origins = crate::cloud_chat_gpu_pane::site_data::all_origins();
                crate::cloud_chat_gpu_pane::site_data::warn_if_origins_not_recorded();
                crate::cloud_chat_gpu_pane::site_data::request_clear(&host, &origins, tracker);
                Some(origins)
            }
            None => {
                let leftover = crate::cloud_chat_gpu_pane::site_data::all_origins();
                if !leftover.is_empty() {
                    log::warn!(
                        "cloud_chat_gpu_pane::pane_host: no open pane to clear the site data of \
                         {} origin(s) through",
                        leftover.len()
                    );
                }
                None
            }
        }
    }

    /// items.id=359 pieces 4/5: makes `key` (or `None`) the one pane that's
    /// actually composited -- see `active_pane`'s own doc for the
    /// single-active-pane invariant. A no-op if `key` already equals the
    /// current `active_pane` (switching a pane to itself, e.g. the content
    /// pane's own click-to-reclaim-focus gesture, still needs `was_hidden`
    /// re-asserted false in case QR's own re-expand had hidden it in the
    /// meantime -- so this is NOT gated on equality; see below).
    fn set_active_pane(&mut self, key: Option<PaneKey>) {
        let previous = self.active_pane.clone();
        if previous != key {
            if let Some(old_key) = previous {
                if let Some(pane) = self.panes.get_mut(&old_key) {
                    pane.browser_lifecycle
                        .enqueue(PendingAction::SetHidden(true));
                }
                // items.id=361: an open OAuth popup (items.id=234) is a
                // separate `Browser` from its parent pane -- hiding the
                // pane alone leaves the popup compositing in the
                // background. `PopupState` has no `PendingAction` queue
                // (unlike `BrowserLifecycle`, see its own doc), so this is
                // best-effort/immediate only, same as `force_close_popup`'s
                // own `popup.lifecycle.browser()` access -- a popup still
                // `Creating` at this exact instant is not caught, matching
                // that existing precedent rather than introducing a new
                // deferred-queue mechanism for this one case.
                if let Some(host) = self
                    .popups
                    .get(&old_key)
                    .and_then(|p| p.lifecycle.browser())
                    .and_then(|b| b.host())
                {
                    host.was_hidden(true as _);
                }
            }
        }
        if let Some(new_key) = &key {
            if let Some(pane) = self.panes.get_mut(new_key) {
                pane.browser_lifecycle
                    .enqueue(PendingAction::SetHidden(false));
            }
            // items.id=368: mirrors the OUTGOING branch's popup
            // `was_hidden(true)` above -- that branch hides an outgoing
            // pane's own popup, but nothing previously re-showed the
            // INCOMING pane's popup on the way back in, if it has one still
            // open from before. Confirmed live (Jason, 2026-08-30): with a
            // popup open on pane A, switching away to pane B (correctly
            // hides A's popup) then back to A via the rail left A's popup
            // stuck hidden/unresponsive -- only an OS-level focus round-trip
            // (which goes through PaneCommand::ReassertOsFocus, a completely
            // different code path) could revive it. Same best-effort/
            // immediate reasoning as the outgoing branch (no PendingAction
            // queue for popups).
            if let Some(host) = self
                .popups
                .get(new_key)
                .and_then(|p| p.lifecycle.browser())
                .and_then(|b| b.host())
            {
                host.was_hidden(false as _);
            }
        }
        // items.id=368: without this, switching the active pane via this
        // method (the rail's own pane-select click, which goes through
        // SetActivePane, never through MouseClick/PopupMouseClick) left
        // last_focus stale -- still pointing at whatever was last directly
        // clicked/typed into (e.g. a popup on the OUTGOING pane, just
        // hidden above), even though a DIFFERENT pane is now the one
        // actually visible. Confirmed live (Jason, 2026-08-30): with a
        // popup left open on one pane, switching the active pane to another
        // and then doing an OS-level focus round-trip made
        // PaneCommand::ReassertOsFocus reassert the wrong (hidden, stale)
        // popup instead of the newly-active pane, leaving the pane the user
        // was actually looking at frozen. Set unconditionally, matching the
        // SetHidden(false) reassertion above (not gated on previous == key,
        // same "reclaim" reasoning as this method's own doc) -- a genuine
        // direct interaction with the new pane's content still overwrites
        // this immediately via MouseClick/KeyEvent, same as always. If the
        // new active pane has an open popup (just re-shown above), that
        // popup -- not the pane underneath it -- is what the user almost
        // certainly wants to interact with next (popups exist because the
        // pane opened one expecting real input, e.g. an OAuth login), so it
        // takes precedence here the same way a direct click into it would.
        self.last_focus = key.clone().map(|k| {
            if self.popups.contains_key(&k) {
                FocusTarget::Popup(k)
            } else {
                FocusTarget::Pane(k)
            }
        });
        self.active_pane = key;
    }

    /// items.id=364: `ZOOM_LEVEL_STEP`/`ZOOM_LEVEL_MIN`/`ZOOM_LEVEL_MAX` are
    /// this method's own tuning constants (module-level consts above) --
    /// Chromium's `1.2^level` convention means +-1.0 level is roughly a
    /// +-20% step, so +-0.5 (this method's step) lands close to a normal
    /// browser's own Ctrl+= granularity. A no-op if `key` isn't an open
    /// pane.
    fn adjust_zoom(&mut self, key: &PaneKey, direction: ZoomDirection) {
        let k = self.scale;
        let Some(pane) = self.panes.get_mut(key) else {
            return;
        };
        let range = (ZOOM_LEVEL_MIN, ZOOM_LEVEL_MAX);
        pane.zoom_level = match direction {
            ZoomDirection::In => step_user_level(pane.zoom_level, ZOOM_LEVEL_STEP, k, range),
            ZoomDirection::Out => step_user_level(pane.zoom_level, -ZOOM_LEVEL_STEP, k, range),
            ZoomDirection::Reset => DEFAULT_ZOOM_LEVEL,
        };
        self.apply_zoom(key);
    }

    /// items.id=1006: gives `key`'s pane, and its popup if one is open, the
    /// effective zoom level. The popup takes the pane's user level: Chromium
    /// keeps zoom per host, so two levels on one host would fight.
    fn apply_zoom(&mut self, key: &PaneKey) {
        let Some(pane) = self.panes.get_mut(key) else {
            return;
        };
        let level = effective_zoom_level(pane.zoom_level, self.scale);
        pane.browser_lifecycle
            .enqueue(PendingAction::SetZoomLevel(level));
        if let Some(host) = self
            .popups
            .get(key)
            .and_then(|popup| popup.lifecycle.browser())
            .and_then(|browser| browser.host())
        {
            host.set_zoom_level(level);
        }
    }

    /// items.id=1006: records this tick's pane scale and applies page zoom to
    /// every pane that needs it.
    fn sync_zoom(&mut self, scale: f64) {
        self.scale = scale;
        let loaded: Vec<PaneKey> = self.page_loaded_rx.try_iter().collect();
        let open: Vec<PaneKey> = self.panes.keys().cloned().collect();
        for key in self.zoom_sync.due(scale, &loaded, &open) {
            self.apply_zoom(&key);
        }
    }

    /// Drains any browser CEF's UI thread finished constructing since the
    /// last tick (see render.rs's LifeSpanHandler docs). Called once per
    /// render tick.
    fn drain_ready_browsers(&mut self) {
        for pane in self.panes.values_mut() {
            if let Some(rx) = pane.browser_ready_rx.as_ref() {
                if let Some(browser) = rx.try_recv() {
                    log::info!(
                        "cloud_chat_gpu_pane::pane_host: browser delivered via on_after_created"
                    );
                    pane.browser_lifecycle.on_created(browser);
                }
            }
        }
        self.settle_first_loads();
    }

    /// items.id=1025 (M-13): clear what an earlier session left before any
    /// waiting pane loads its page. One clear at a time, sent through the first
    /// waiting pane that has a browser; its answer releases or stops every
    /// waiting pane. Called on each render tick.
    fn settle_first_loads(&mut self) {
        use crate::cloud_chat_gpu_pane::site_data::{self, FirstLoad, FirstLoadClear};
        if self.first_load_clear.is_none() {
            let Some((key, host)) = self.panes.iter().find_map(|(key, pane)| {
                let lifecycle = &pane.browser_lifecycle;
                if !lifecycle.is_holding_first_load() {
                    return None;
                }
                let host = lifecycle.browser().and_then(|b| b.host())?;
                Some((key.clone(), host))
            }) else {
                return;
            };
            let (tracker, done) = site_data::Tracker::new();
            let origins = site_data::all_origins();
            log::info!(
                "cloud_chat_gpu_pane::pane_host: clearing site data of {} origin(s) left from \
                 an earlier session before the first page loads",
                origins.len()
            );
            site_data::request_clear(&host, &origins, &tracker);
            tracker.release();
            let deadline = std::time::Instant::now() + site_data::FIRST_LOAD_CLEAR_WAIT;
            self.first_load_clear = Some((key, FirstLoadClear::new(origins, done, deadline)));
        }
        let Some((_, clear)) = self.first_load_clear.as_mut() else {
            return;
        };
        let cleared = match clear.poll(std::time::Instant::now()) {
            FirstLoad::Waiting => return,
            FirstLoad::Cleared => {
                log::info!("cloud_chat_gpu_pane::pane_host: left-over site data cleared");
                true
            }
            FirstLoad::NotCleared => {
                log::warn!(
                    "cloud_chat_gpu_pane::pane_host: site data left from an earlier session was \
                     not cleared in time; the waiting page is not loaded"
                );
                false
            }
        };
        self.first_load_clear = None;
        for (key, pane) in self.panes.iter_mut() {
            if !pane.browser_lifecycle.is_holding_first_load() {
                continue;
            }
            if cleared {
                pane.browser_lifecycle.release_first_load();
            } else {
                pane.browser_lifecycle.drop_first_load();
                self.newly_unloaded.push(key.clone());
            }
        }
    }

    /// Recomputes every open pane's target pixel size from `layout`
    /// (`PaneLayoutState`'s live fractions) x `glarea_size` (the GLArea's
    /// own physical size, which already *is* the window's content area,
    /// since the GLArea fills it -- see render.rs's `render()` doc for why
    /// no `PhysicalRect`/window-position query is needed here at all), and
    /// pushes `was_resized()` to CEF only for panes whose size actually
    /// changed since the last tick. A pane with no reported layout yet is
    /// left alone, not resized to a placeholder -- matches the old design's
    /// same choice.
    fn sync_pane_sizes(
        &mut self,
        glarea_size: (u32, u32),
        layout: &HashMap<PaneKey, PaneRectFraction>,
    ) {
        for (key, pane) in self.panes.iter_mut() {
            let Some(frac) = layout.get(key) else {
                continue;
            };
            let Some((_, _, width, height)) = pane_pixel_rect(glarea_size, frac) else {
                continue;
            };
            let size_px = (width, height);
            if pane.last_applied_size == Some(size_px) {
                // items.id=486 (deferred): debug-only, opt-in diagnostics.
                #[cfg(debug_assertions)]
                diag::sync_cache_hit(key, size_px, self.open_pane_count.load(Ordering::Relaxed));
                continue;
            }
            // items.id=486 (deferred): logged before the write so old vs. new
            // is visible.
            #[cfg(debug_assertions)]
            diag::sync_apply(key, pane.last_applied_size, size_px);
            // items.id=328: `LogicalSize` here feeds CEF's `GetViewRect`
            // directly (render.rs's `view_rect`), and CEF's paint buffer
            // comes back at exactly this size, so it is the real pixel size
            // of the pane's rect. Dividing it by GTK's scale factor made CEF
            // paint fewer pixels than were drawn (that item's blur).
            // items.id=1006: GetScreenInfo does not set the page's layout
            // scale here (CEF 156 and 158 ignore its device scale factor on this
            // path, so neither handler implements it). Page zoom carries the
            // scale instead; see pane_scale.rs.
            *lock_recover(&pane.browser_size) = LogicalSize {
                width: width as f32,
                height: height as f32,
            };
            if let Some(host) = pane.browser_lifecycle.browser().and_then(|b| b.host()) {
                host.was_resized();
            }
            pane.last_applied_size = Some(size_px);
        }
    }

    /// items.id=234 counterpart to `sync_pane_sizes`, for open popups --
    /// same mechanism (a popup's rect is a fixed fraction of the GLArea,
    /// rescaled proportionally on ordinary window resize; see this item's
    /// plan, Judgment call 6.5), no new CEF hook needed since a popup is a
    /// genuinely separate `Browser` (unlike `on_popup_size`, which targets
    /// the different same-browser dropdown-popup mechanism -- see
    /// render.rs's "items.id=234" section doc).
    fn sync_popup_sizes(&mut self, glarea_size: (u32, u32)) {
        for popup in self.popups.values_mut() {
            let Some((_, _, width, height)) = pane_pixel_rect(glarea_size, &popup.rect) else {
                continue;
            };
            let size_px = (width, height);
            if popup.last_applied_size == Some(size_px) {
                continue;
            }
            // items.id=328: same fix as `sync_pane_sizes` above -- see its
            // comment.
            *lock_recover(&popup.size) = LogicalSize {
                width: width as f32,
                height: height as f32,
            };
            if let Some(host) = popup.lifecycle.browser().and_then(|b| b.host()) {
                host.was_resized();
            }
            popup.last_applied_size = Some(size_px);
        }
    }

    /// items.id=234: force-closes `key`'s popup, if one is open -- shared by
    /// `close_pane` (parent pane closing), `drain_popup_requests` (a second
    /// popup request replaces the first, Judgment call 6.1), and
    /// `drain_popup_close_requests` (parent navigate-away). Includes the
    /// defensive grab-release this item's plan calls for (Judgment call
    /// 6.6) -- unconditional, not gated on first confirming the
    /// `ITEMS257_INPUT_FREEZE_INVESTIGATION_20260822.md` stuck-grab
    /// hypothesis; cheap and idempotent if nothing was actually grabbed.
    fn force_close_popup(&mut self, key: &PaneKey) {
        let Some(popup) = self.popups.remove(key) else {
            return;
        };
        if let Some(host) = popup.lifecycle.browser().and_then(|b| b.host()) {
            host.send_capture_lost_event();
            host.close_browser(true as _);
        }
        crate::cloud_chat_gpu_pane::render::forget_popup(key, popup.generation);

        if let Some(host) = self
            .panes
            .get(key)
            .and_then(|p| p.browser_lifecycle.browser())
            .and_then(|b| b.host())
        {
            host.send_capture_lost_event();
        }
        self.surface.release_pointer_grab();
    }

    /// items.id=234: resolves every `PopupRequested` CEF's UI thread queued
    /// since the last tick into a real `PopupState`, using the GTK main
    /// thread's own live `glarea_size`/`layout` (unavailable to the
    /// `on_before_popup` callback that produced the request -- see that
    /// handler's own doc). `layout` is `PaneLayoutState`'s live contents,
    /// same as `sync_pane_sizes` already takes, needed here only to look up
    /// the requesting pane's own current pixel rect for centering.
    fn drain_popup_requests(
        &mut self,
        glarea_size: (u32, u32),
        layout: &HashMap<PaneKey, PaneRectFraction>,
    ) -> Vec<PopupNotification> {
        let mut requests = Vec::new();
        while let Ok(req) = self.popup_requested_rx.try_recv() {
            requests.push(req);
        }
        // items.id=1026 (PANE-4): a popup asked for by a pane closed since is
        // not shown; dropping its request closes its browser.
        requests.retain(|req| self.panes.contains_key(&req.parent_key));

        let mut notifications = Vec::new();
        for req in requests {
            // One popup per pane (Judgment call 6.1): a second request for
            // an already-open popup replaces the first.
            self.force_close_popup(&req.parent_key);
            // items.id=1076: the new popup takes the keyboard, so what the
            // pane was composing is entered as it stands.
            self.end_composition(
                &FocusTarget::Pane(req.parent_key.clone()),
                TextInput::Finish,
            );

            let parent_pixel_rect = layout
                .get(&req.parent_key)
                .and_then(|frac| pane_pixel_rect(glarea_size, frac));
            let rect =
                resolve_popup_rect(glarea_size, parent_pixel_rect, &req.features, self.scale);

            self.popups.insert(
                req.parent_key.clone(),
                PopupState {
                    lifecycle: PopupLifecycleState::Creating,
                    events_rx: req.events_rx,
                    size: req.size,
                    rect,
                    last_applied_size: None,
                    generation: req.generation,
                },
            );
            notifications.push(PopupNotification::Opened {
                key: req.parent_key,
                rect,
            });
        }
        notifications
    }

    /// items.id=234: drains each open popup's own lifecycle channel (`Ready`
    /// from either capture path -- see `PopupRenderHandler`'s dual-capture
    /// doc; `Closed` from the popup self-closing, e.g. `window.close()`
    /// after a completed OAuth login). At most one event per popup per
    /// tick, same as `drain_ready_browsers`' own per-pane `try_recv` --
    /// events are infrequent enough that a queued second event simply
    /// resolves on the next tick.
    fn drain_popup_events(&mut self) -> Vec<PopupNotification> {
        let mut ready_keys = Vec::new();
        let mut closed_keys = Vec::new();
        for (key, popup) in self.popups.iter_mut() {
            let Some(event) = popup.events_rx.try_recv() else {
                continue;
            };
            match event {
                PopupLifecycleEvent::Ready(browser) => {
                    log::info!("cloud_chat_gpu_pane::pane_host: popup delivered for pane={key}");
                    popup.lifecycle = PopupLifecycleState::Ready(browser);
                    // items.id=1006: zoom is applied below, and again on
                    // each of the popup's page loads.
                    ready_keys.push(key.clone());
                }
                PopupLifecycleEvent::Closed => closed_keys.push(key.clone()),
            }
        }

        for key in ready_keys {
            self.apply_zoom(&key);
        }

        finish_self_closed_popups(&mut self.popups, closed_keys)
    }

    /// The browser a pane or popup has now, with its render handler's
    /// generation, which tells it from an earlier or later one of the same key.
    fn target_browser(&self, target: &FocusTarget) -> Option<(cef::Browser, u64)> {
        match target {
            FocusTarget::Pane(key) => {
                let pane = self.panes.get(key)?;
                Some((pane.browser_lifecycle.browser()?.clone(), pane.generation))
            }
            FocusTarget::Popup(key) => {
                let popup = self.popups.get(key)?;
                Some((popup.lifecycle.browser()?.clone(), popup.generation))
            }
        }
    }

    fn target_host(&self, target: &FocusTarget) -> Option<(cef::BrowserHost, u64)> {
        let (browser, generation) = self.target_browser(target)?;
        Some((browser.host()?, generation))
    }

    /// Sends `end` to the target's browser if it is composing.
    fn end_composition(&mut self, target: &FocusTarget, end: TextInput) {
        let Some((host, generation)) = self.target_host(target) else {
            return;
        };
        if self.compositions.admit(target, generation, &end) {
            key_input::send_text(&host, &end);
        }
    }

    /// items.id=369: CEF cannot write the platform clipboard from this
    /// off-screen browser under Wayland, so QR writes its cached selection.
    fn copy_selection(&self, target: &FocusTarget) {
        let (key, selected) = match target {
            FocusTarget::Pane(key) => (
                key,
                crate::cloud_chat_gpu_pane::render::pane_selected_text(key),
            ),
            FocusTarget::Popup(key) => (
                key,
                crate::cloud_chat_gpu_pane::render::popup_selected_text(key),
            ),
        };
        let Some(text) = selected.filter(|t| !t.is_empty()) else {
            return;
        };
        if let Err(e) = self.app_handle.clipboard().write_text(text) {
            log::warn!(
                "cloud_chat_gpu_pane::pane_host: items.id=369 clipboard write failed, pane={key}: {e}"
            );
        }
    }

    /// items.id=234: drains `PaneLoadHandler::on_load_start`'s navigate-away
    /// close requests (render.rs) -- see that handler's own doc for the
    /// parent-vs-popup disambiguation this relies on.
    ///
    /// items.id=853: also drains `PaneCommand::ClosePopup`, the user's own
    /// close (button or Ctrl+W), which sends on the same channel.
    fn drain_popup_close_requests(&mut self) -> Vec<PopupNotification> {
        let mut requested = Vec::new();
        while let Ok(key) = self.popup_close_rx.try_recv() {
            requested.push(key);
        }

        let mut notifications = Vec::new();
        for key in popup_close_targets(requested, |k| self.popups.contains_key(k)) {
            self.force_close_popup(&key);
            notifications.push(PopupNotification::Closed { key });
        }
        notifications
    }

    /// items.id=379: drains `PaneContextMenuHandler`/`PopupContextMenuHandler
    /// ::run_context_menu`'s requests (render.rs, CEF's UI thread) queued
    /// since the last tick, resolving each one's requesting pane/popup to
    /// its current pixel offset *within the pane surface*. The surface's own
    /// window origin is added by `PaneSurface::present_context_menu`'s
    /// implementation, which has the widget. A request for a pane/popup whose rect
    /// isn't resolvable right now (closed in the meantime, or -- for a
    /// pane -- has no `layout` entry yet) is dropped with its callback
    /// cancelled, rather than left to answer CEF at some later, no-longer-
    /// meaningful tick.
    fn drain_context_menu_requests(
        &mut self,
        glarea_size: (u32, u32),
        layout: &HashMap<PaneKey, PaneRectFraction>,
    ) -> Vec<ResolvedContextMenuRequest> {
        let mut requests = Vec::new();
        while let Ok(req) = self.context_menu_requested_rx.try_recv() {
            requests.push(req);
        }

        let mut resolved = Vec::new();
        for req in requests {
            let offset = match &req.surface {
                ContextMenuSurface::Pane(key) => layout
                    .get(key)
                    .and_then(|frac| pane_pixel_rect(glarea_size, frac)),
                ContextMenuSurface::Popup(key) => self
                    .popups
                    .get(key)
                    .and_then(|popup| pane_pixel_rect(glarea_size, &popup.rect)),
            };
            match offset {
                Some((x, y, _, _)) => resolved.push(ResolvedContextMenuRequest {
                    request: req,
                    pane_offset: (x, y),
                }),
                None => req.callback.cancel(),
            }
        }
        resolved
    }
}

/// items.id=379: one `ContextMenuRequested` plus its requesting pane/popup's
/// current pixel offset *within the pane surface* -- see
/// `drain_context_menu_requests`'s own doc for why the surface's further
/// window origin is added by the platform instead of here.
struct ResolvedContextMenuRequest {
    request: ContextMenuRequested,
    pane_offset: (u32, u32),
}

/// items.id=853: which of the keys queued on `popup_close_tx` name a popup that
/// is still open, each once and in arrival order. A close can race the popup
/// closing itself (or its pane closing), so a key with no open popup is
/// dropped, not an error; two closes for one popup produce one notification.
/// Pure, so the decision is testable without a `PaneManager` (which needs a
/// live `tauri::AppHandle`).
fn popup_close_targets(
    requested: Vec<PaneKey>,
    is_open: impl Fn(&PaneKey) -> bool,
) -> Vec<PaneKey> {
    let mut targets: Vec<PaneKey> = Vec::new();
    for key in requested {
        if is_open(&key) && !targets.contains(&key) {
            targets.push(key);
        }
    }
    targets
}

/// items.id=234: resolves a newly-requested popup's on-screen rect (as a
/// `PaneRectFraction` of the whole GLArea, matching every other pane-
/// geometry consumer's convention) from the size CEF's `PopupFeatures`
/// requested, if any, and the requesting pane's own current pixel rect, if
/// resolvable -- centering over it (items.id=234 plan, Judgment call 6.4:
/// backend-resolved and fixed at creation time, not frontend-measured,
/// since a `window.open()` call has no corresponding DOM node in QR's own
/// page to measure). `PopupFeatures`' width/height and the default size are
/// CSS pixels, scaled by the pane scale `k` into the view pixels the
/// GLArea's rects are in (items.id=1006). `features.x`/`features.y` are intentionally
/// unused: centering over the parent pane is this design's whole policy,
/// not honoring a page-requested position.
///
/// items.id=853: when the parent pane's rect is known the popup is also capped
/// to that rect's width and height, so a page asking for a window-sized popup
/// cannot cover the content-head close buttons or the provider rail (both
/// DOM, drawn under the GLArea, so a popup over them leaves no clickable way
/// out). Without a parent rect (the layout has no entry for it, e.g. a modal
/// hid the panes) only the window cap applies; the popup close button and
/// Ctrl+W are the backstop there.
fn resolve_popup_rect(
    glarea_size: (u32, u32),
    parent_pixel_rect: Option<(u32, u32, u32, u32)>,
    features: &crate::cloud_chat_gpu_pane::render::PopupFeatureInts,
    k: f64,
) -> PaneRectFraction {
    const DEFAULT_WIDTH: u32 = 480;
    const DEFAULT_HEIGHT: u32 = 640;
    let (glarea_w, glarea_h) = (glarea_size.0.max(1), glarea_size.1.max(1));
    let (max_w, max_h) = match parent_pixel_rect {
        Some((_, _, pw, ph)) => (glarea_w.min(pw.max(1)), glarea_h.min(ph.max(1))),
        None => (glarea_w, glarea_h),
    };

    let width = features
        .width
        .filter(|w| *w > 0)
        .map(|w| w as u32)
        .unwrap_or(DEFAULT_WIDTH);
    let width = popup_extent(width, k).min(max_w);
    let height = features
        .height
        .filter(|h| *h > 0)
        .map(|h| h as u32)
        .unwrap_or(DEFAULT_HEIGHT);
    let height = popup_extent(height, k).min(max_h);

    let (center_x, center_y) = match parent_pixel_rect {
        Some((px, py, pw, ph)) => (px + pw / 2, py + ph / 2),
        None => (glarea_w / 2, glarea_h / 2),
    };
    let x = center_x.saturating_sub(width / 2).min(glarea_w - width);
    let y = center_y.saturating_sub(height / 2).min(glarea_h - height);

    PaneRectFraction {
        x: x as f64 / glarea_w as f64,
        y: y as f64 / glarea_h as f64,
        width: width as f64 / glarea_w as f64,
        height: height as f64 / glarea_h as f64,
    }
}

/// Converts a pane's `PaneRectFraction` (0..1 of the whole window's content
/// area) into a physical-pixel `(x, y, width, height)` rect within
/// `container_size`, clamped to stay inside it. `None` for a degenerate
/// (zero or negative) result. Shared between `sync_pane_sizes` above, the
/// `glarea`-level click/mouse hit-testing and input-shape routing of the
/// removed Path A (items.id=257) -- the single source
/// of truth this project's own pane-rect geometry requirement demands,
/// used by both rendering and hit-testing rather than two independently
/// -maintained copies -- and render.rs's own per-pane viewport computation:
/// small, intentional duplication of the same handful of lines rather than
/// a cross-module dependency between "what size should CEF think this pane
/// is" and "what rect should wgpu draw this pane's texture into," which are
/// related but separately-owned concerns (one drives CEF's layout, the
/// other drives compositing).
fn pane_pixel_rect(
    container_size: (u32, u32),
    frac: &PaneRectFraction,
) -> Option<(u32, u32, u32, u32)> {
    let (w, h) = (container_size.0 as f64, container_size.1 as f64);
    let x = (frac.x * w).round().clamp(0.0, w);
    let y = (frac.y * h).round().clamp(0.0, h);
    let width = (frac.width * w).round().clamp(0.0, w - x);
    let height = (frac.height * h).round().clamp(0.0, h - y);
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    Some((x as u32, y as u32, width as u32, height as u32))
}

/// items.id=365 diagnostics (debug builds only): `(pane open, browser Ready,
/// host() present)` for `key`, run only when `QR_CEF_PANE_DIAG` enables it.
#[cfg(debug_assertions)]
fn pane_input_probe(mgr: &PaneManager, key: &PaneKey) -> (bool, bool, bool) {
    let pane = mgr.panes.get(key);
    let browser = pane.and_then(|p| p.browser_lifecycle.browser());
    (
        pane.is_some(),
        browser.is_some(),
        browser.and_then(|b| b.host()).is_some(),
    )
}

/// DOM-sourced counterpart to `cef_modifiers_from_gdk`, for the Path B
/// click-routing mechanism (items.id=257, see this section's own doc
/// above). A browser `PointerEvent`/`WheelEvent` reports its modifier keys
/// as four separate booleans (`shiftKey`/`ctrlKey`/`altKey`/`metaKey`)
/// rather than GDK's single bitmask, and `buttons` as its own bitmask with a
/// *different* bit order than GDK's (`MouseEvent.buttons`: bit0=left,
/// bit1=right, bit2=middle -- see MDN) -- not merged into one function
/// taking some shared intermediate type, since the two input sources have
/// no natural common representation and forcing one would just relocate the
/// conversion rather than remove it. Same `cef::sys::cef_event_flags_t` bits
/// as the GDK version.
pub(super) fn cef_modifiers_from_dom(
    shift: bool,
    ctrl: bool,
    alt: bool,
    meta: bool,
    buttons: u16,
) -> u32 {
    use cef::sys::cef_event_flags_t as Flag;
    let mut flags = Flag::EVENTFLAG_NONE;
    if shift {
        flags |= Flag::EVENTFLAG_SHIFT_DOWN;
    }
    if ctrl {
        flags |= Flag::EVENTFLAG_CONTROL_DOWN;
    }
    if alt {
        flags |= Flag::EVENTFLAG_ALT_DOWN;
    }
    if meta {
        flags |= Flag::EVENTFLAG_COMMAND_DOWN;
    }
    if buttons & 0b001 != 0 {
        flags |= Flag::EVENTFLAG_LEFT_MOUSE_BUTTON;
    }
    if buttons & 0b010 != 0 {
        flags |= Flag::EVENTFLAG_RIGHT_MOUSE_BUTTON;
    }
    if buttons & 0b100 != 0 {
        flags |= Flag::EVENTFLAG_MIDDLE_MOUSE_BUTTON;
    }
    flags.0
}

/// The shared pane host: every open pane's state, and the platform surface
/// under it. The platform host builds it (`new`), drives it (`resize`, `tick`,
/// `pump_begin_frames`, `popup_layout`) and clones it into its own callbacks;
/// see platform.rs. Not `Send` -- kept off `tauri::State`, held in a
/// thread-local on the main thread (below).
#[derive(Clone)]
pub struct PaneHost {
    surface: Rc<dyn PaneSurface>,
    manager: Rc<RefCell<PaneManager>>,
    open_pane_count: Arc<AtomicUsize>,
}

/// Creates the three mpsc channel pairs and the `PaneManager` that owns
/// them, for `PaneHost::new`. The pairs are created once, here, for
/// the app's whole lifetime; each pane clones the relevant sender half
/// into its own `PaneLifeSpanHandler`/`PaneLoadHandler`/`ClientBuilder` at
/// `open_pane` time (items.id=234, items.id=379) -- the receiver halves
/// live on `PaneManager` itself, drained once per render tick.
fn build_pane_manager(
    app_handle: tauri::AppHandle,
    surface: Rc<dyn PaneSurface>,
) -> Rc<RefCell<PaneManager>> {
    let (popup_requested_tx, popup_requested_rx) = std::sync::mpsc::channel();
    let (popup_close_tx, popup_close_rx) = std::sync::mpsc::channel();
    let (page_loaded_tx, page_loaded_rx) = std::sync::mpsc::channel();
    let (context_menu_requested_tx, context_menu_requested_rx) = std::sync::mpsc::channel();
    Rc::new(RefCell::new(PaneManager {
        panes: IndexMap::new(),
        first_load_clear: None,
        newly_unloaded: Vec::new(),
        open_pane_count: Arc::new(AtomicUsize::new(0)),
        redraw: RedrawTimer::default(),
        last_focus: None,
        pastes: PendingPastes::default(),
        compositions: Default::default(),
        popups: HashMap::new(),
        popup_requested_tx,
        popup_requested_rx,
        popup_close_tx,
        popup_close_rx,
        page_loaded_tx,
        page_loaded_rx,
        zoom_sync: ZoomSync::default(),
        scale: 1.0,
        context_menu_requested_tx,
        context_menu_requested_rx,
        active_pane: None,
        app_handle,
        surface,
    }))
}

/// FIX (items.id=329, click-sync-on-open): re-syncs every open pane/
/// popup's CEF-side size on every render tick, not just on
/// `connect_resize` -- a pane opened between two window resizes painted
/// at the right spot but CEF's own notion of its rect stayed stale until
/// an incidental resize finally synced it, so clicks landed off-target
/// until then. The surface's render handler already recomputes `layout`/`glarea_size`
/// every tick and fires on `queue_render()` (see `PaneHost::queue_draw`'s
/// doc), which `set_pane_layout` (commands/cloud_chat_pane.rs) already calls
/// right after a pane's first layout fractions land -- so syncing here
/// closes the gap on the very next render tick after open, no new call
/// site needed. Cheap on every other frame: both syncs no-op via
/// `last_applied_size` once a pane/popup's CEF-side size already matches.
///
/// `glarea_size_physical`, not logical pixels: this block's first version
/// passed the logical size here instead -- confirmed live, that made
/// every pane render zoomed in (browser_size came out smaller than the
/// real canvas by the scale factor) and froze scrolling near the page's
/// true bottom (CEF's own scroll-clamp math was working off that wrong,
/// too-small viewport height).
fn sync_frame_sizes(
    manager: &Rc<RefCell<PaneManager>>,
    glarea_size_physical: (u32, u32),
    layout: &HashMap<PaneKey, PaneRectFraction>,
) {
    manager.borrow_mut().drain_ready_browsers();
    let mut mgr = manager.borrow_mut();
    mgr.sync_pane_sizes(glarea_size_physical, layout);
    mgr.sync_popup_sizes(glarea_size_physical);
}

/// items.id=234: resolves any new popup requests, reacts to popup
/// lifecycle events (self-close/first-paint-ready), and acts on any
/// parent-navigate-away close requests -- then forwards whatever happened
/// this tick to the frontend as cloud-chat-popup-opened/-closed events.
fn drain_and_emit_popup_notifications(
    manager: &Rc<RefCell<PaneManager>>,
    app_handle: &tauri::AppHandle,
    glarea_size: (u32, u32),
    layout: &HashMap<PaneKey, PaneRectFraction>,
) {
    let popup_notifications = {
        let mut mgr = manager.borrow_mut();
        let mut n = mgr.drain_popup_requests(glarea_size, layout);
        n.extend(mgr.drain_popup_events());
        n.extend(mgr.drain_popup_close_requests());
        n
    };
    if !popup_notifications.is_empty() {
        use tauri::Emitter;
        for notification in popup_notifications {
            match notification {
                PopupNotification::Opened { key, rect } => {
                    let payload = PopupOpenedPayload {
                        provider_id: key,
                        rect,
                    };
                    if let Err(e) = app_handle.emit("cloud-chat-popup-opened", &payload) {
                        log::warn!(
                            "cloud_chat_gpu_pane::pane_host: failed to emit \
                             cloud-chat-popup-opened: {e}"
                        );
                    }
                }
                PopupNotification::Closed { key } => {
                    let payload = PopupClosedPayload { provider_id: key };
                    if let Err(e) = app_handle.emit("cloud-chat-popup-closed", &payload) {
                        log::warn!(
                            "cloud_chat_gpu_pane::pane_host: failed to emit \
                             cloud-chat-popup-closed: {e}"
                        );
                    }
                }
            }
        }
    }
}

/// The items a right-click offers: Copy when text is selected; Cut, Paste and
/// Select All when the target is editable.
fn context_menu_items(
    is_editable: bool,
    has_selection: bool,
    link: Option<&ExternalLink>,
) -> Vec<(String, MenuId)> {
    let mut items = Vec::new();
    if let Some(link) = link {
        items.push((link.menu_label(), OPEN_LINK));
    }
    if has_selection {
        items.push(("Copy".to_owned(), MenuId::COPY));
    }
    if is_editable {
        items.push(("Cut".to_owned(), MenuId::CUT));
        items.push(("Paste".to_owned(), MenuId::PASTE));
        items.push(("Select All".to_owned(), MenuId::SELECT_ALL));
    }
    items
}

/// The menu command of QR's own "Open ... in your browser" entry.
const OPEN_LINK: MenuId = MenuId::USER_FIRST;

/// What one answered menu does, apart from answering CEF: returns the command
/// CEF is to run, or `None` when the request is to be cancelled.
fn menu_choice(
    chosen: Option<MenuId>,
    link: Option<&ExternalLink>,
    opener: &dyn UrlOpener,
    copy: &dyn Fn(),
    paste: &dyn Fn(),
) -> Option<MenuId> {
    let action = chosen?;
    if action == OPEN_LINK {
        // The system browser, not the page: nothing for CEF to run.
        if let Some(link) = link {
            log::info!(
                "cloud_chat_gpu_pane::pane_host: menu link to the system browser, host={}",
                link.host
            );
            if let Err(e) = opener.open(&link.url) {
                log::warn!("cloud_chat_gpu_pane::pane_host: system browser open failed: {e}");
            }
        }
        return None;
    }
    if action == MenuId::PASTE {
        // items.id=1026: not CEF's own command (menu_paste).
        paste();
        return None;
    }
    if matches!(action, MenuId::COPY | MenuId::CUT) {
        copy();
    }
    Some(action)
}

/// items.id=379: what a right-click request does, apart from drawing the menu:
/// the items, the OS clipboard write, the system browser, and the answer to CEF. `None`, with the
/// request cancelled, if there is nothing to offer.
fn build_context_menu(
    app_handle: &tauri::AppHandle,
    paste: Box<dyn Fn()>,
    resolved: ResolvedContextMenuRequest,
) -> Option<NativeMenu> {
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
        link,
        callback,
    } = request;

    let items = context_menu_items(is_editable, has_selection, link.as_ref());
    if items.is_empty() {
        callback.cancel();
        return None;
    }

    let (key, is_popup) = match surface {
        ContextMenuSurface::Pane(key) => (key, false),
        ContextMenuSurface::Popup(key) => (key, true),
    };
    let app_handle = app_handle.clone();
    let choose = move |chosen: Option<MenuId>| {
        let copy = || {
            // items.id=369: CEF's own Wayland clipboard *write* path is
            // structurally broken for this OSR embedding -- write through
            // Tauri's own clipboard on this real, focused surface ourselves,
            // the same workaround the existing Ctrl+C/Ctrl+X key handler
            // already applies (see its own doc, `PaneCommand::KeyEvent`).
            // CEF's own attempt, via `cont` below, proceeds independently and
            // is harmless if it silently no-ops.
            let selected = if is_popup {
                crate::cloud_chat_gpu_pane::render::popup_selected_text(&key)
            } else {
                crate::cloud_chat_gpu_pane::render::pane_selected_text(&key)
            };
            if let Some(text) = selected.filter(|t| !t.is_empty()) {
                if let Err(e) = app_handle.clipboard().write_text(text) {
                    log::warn!(
                        "cloud_chat_gpu_pane::pane_host: items.id=379 clipboard write failed, \
                         pane={key}: {e}"
                    );
                }
            }
        };
        match menu_choice(chosen, link.as_ref(), &SystemOpener, &copy, &paste) {
            Some(action) => callback.cont(action.get_raw() as i32, cef::EventFlags::default()),
            None => callback.cancel(),
        }
    };

    // `x`/`y` (ContextMenuParams::xcoord()/ycoord()) and `pane_offset` are both
    // view pixels (items.id=328), so they add directly.
    Some(NativeMenu {
        x: pane_offset.0 as i32 + x,
        y: pane_offset.1 as i32 + y,
        items,
        choose: Rc::new(choose),
    })
}

/// items.id=379: resolves any pending right-click requests and has the
/// platform show a menu for each. `view_size`, not logical pixels -- the menu
/// position adds the pane's offset in it to CEF's own view coordinates.
fn drain_and_show_context_menus(
    pane_host: &PaneHost,
    app_handle: &tauri::AppHandle,
    view_size: (u32, u32),
    layout: &HashMap<PaneKey, PaneRectFraction>,
) {
    let context_menu_requests = {
        let mut mgr = pane_host.manager.borrow_mut();
        mgr.drain_context_menu_requests(view_size, layout)
    };
    for resolved in context_menu_requests {
        let target = match &resolved.request.surface {
            ContextMenuSurface::Pane(key) => FocusTarget::Pane(key.clone()),
            ContextMenuSurface::Popup(key) => FocusTarget::Popup(key.clone()),
        };
        // The browser the menu is for; a Paste chosen later goes to no other.
        let generation = pane_host
            .manager
            .borrow()
            .target_browser(&target)
            .map(|(_, g)| g);
        let host = pane_host.clone();
        let paste = Box::new(move || {
            if let Some(generation) = generation {
                host.menu_paste(target.clone(), generation);
            }
        });
        if let Some(menu) = build_context_menu(app_handle, paste, resolved) {
            pane_host.surface.present_context_menu(menu);
        }
    }
}

/// Only the active pane's popup is drawn (items.id=366).
fn active_popup_layout<'a>(
    popups: impl Iterator<Item = (&'a PaneKey, PaneRectFraction)>,
    active: Option<&PaneKey>,
) -> HashMap<PaneKey, PaneRectFraction> {
    popups
        .filter(|(k, _)| Some(*k) == active)
        .map(|(k, rect)| (k.clone(), rect))
        .collect()
}

/// Forgets every popup that closed itself (`window.close()`, typically at the
/// end of a sign-in): its state, and everything it left in the caches, the
/// same as a popup the person closed (PANE-9). Before this, a self-closed
/// popup's selected text and last paint stayed in memory until the next popup
/// under the same pane replaced them, past sign-out.
fn finish_self_closed_popups(
    popups: &mut HashMap<PaneKey, PopupState>,
    closed_keys: Vec<PaneKey>,
) -> Vec<PopupNotification> {
    let mut notifications = Vec::new();
    for key in closed_keys {
        if let Some(popup) = popups.remove(&key) {
            crate::cloud_chat_gpu_pane::render::forget_popup(&key, popup.generation);
        }
        notifications.push(PopupNotification::Closed { key });
    }
    notifications
}

/// Pumps `send_external_begin_frame()` for every open pane browser, once per
/// render tick. Popups are paced by CEF (`render::configure_popup`).
fn pump_begin_frames(manager: &Rc<RefCell<PaneManager>>) {
    for pane in manager.borrow().panes.values() {
        if let Some(host) = pane.browser_lifecycle.browser().and_then(|b| b.host()) {
            host.send_external_begin_frame();
        }
    }
}

impl PaneHost {
    pub(super) fn new(surface: Rc<dyn PaneSurface>, app_handle: tauri::AppHandle) -> Self {
        let manager = build_pane_manager(app_handle, surface.clone());
        let open_pane_count = manager.borrow().open_pane_count.clone();
        Self {
            surface,
            manager,
            open_pane_count,
        }
    }

    /// The frontend's latest pane layout, as fractions of the content area.
    pub(super) fn layout(&self) -> HashMap<PaneKey, PaneRectFraction> {
        let app_handle = self.manager.borrow().app_handle.clone();
        let layout = app_handle
            .state::<PaneLayoutState>()
            .0
            .lock()
            .unwrap()
            .clone();
        layout
    }

    /// The content area changed size: re-syncs every open pane's and popup's
    /// CEF-side size (items.id=234: popups rescale proportionally).
    pub(super) fn resize(&self, view_size: (u32, u32)) {
        let layout = self.layout();
        let mut mgr = self.manager.borrow_mut();
        mgr.sync_pane_sizes(view_size, &layout);
        mgr.sync_popup_sizes(view_size);
    }

    /// One frame's work before drawing, in this order: new browsers and sizes,
    /// page zoom, popup events, context menus. `view_size` is the content area
    /// in view pixels, and new popups are placed in it too (items.id=1026,
    /// PANE-8: the Linux host passed logical pixels for that, so popups were
    /// oversized at a GTK scale of 2).
    pub(super) fn tick(&self, layout: &HashMap<PaneKey, PaneRectFraction>, view_size: (u32, u32)) {
        sync_frame_sizes(&self.manager, view_size, layout);
        self.emit_unloaded_panes();
        // items.id=1006: after the sizes, which also deliver newly created
        // browsers.
        let k = self.surface.pane_scale();
        self.manager.borrow_mut().sync_zoom(k);
        let app_handle = self.manager.borrow().app_handle.clone();
        drain_and_emit_popup_notifications(&self.manager, &app_handle, view_size, layout);
        drain_and_show_context_menus(self, &app_handle, view_size, layout);
    }

    /// items.id=1093: tells the frontend which panes were just refused their
    /// page. Emitted with the manager released.
    fn emit_unloaded_panes(&self) {
        use tauri::Emitter;
        let (app_handle, newly) = {
            let mut mgr = self.manager.borrow_mut();
            (
                mgr.app_handle.clone(),
                std::mem::take(&mut mgr.newly_unloaded),
            )
        };
        for provider_id in newly {
            let payload = PaneNotLoadedPayload { provider_id };
            if let Err(e) = app_handle.emit("cloud-chat-pane-not-loaded", &payload) {
                log::warn!(
                    "cloud_chat_gpu_pane::pane_host: failed to emit \
                     cloud-chat-pane-not-loaded: {e}"
                );
            }
        }
    }

    pub(super) fn pump_begin_frames(&self) {
        pump_begin_frames(&self.manager);
    }

    /// The popups to draw over the panes: the active pane's own, if it has one.
    pub(super) fn popup_layout(&self) -> HashMap<PaneKey, PaneRectFraction> {
        // items.id=366: unlike the panes (which are only ever drawn when
        // their key has a `layout` entry -- the frontend only reports one for
        // the currently-visible pane, which is what actually enforces the
        // single-active-pane model at paint time, not `was_hidden` itself),
        // this map used to be built from *every* open popup unconditionally.
        // `was_hidden(true)` (items.id=361) stops a deactivated pane's popup
        // from producing new frames, but does nothing about the frame it
        // already produced -- `POPUP_TEXTURES` keeps that last-painted
        // texture until `force_close_popup` explicitly removes it, so with no
        // filter here the stale texture kept compositing every frame
        // regardless of which pane was actually active (confirmed live,
        // 2026-08-30: a Claude login popup stayed on screen after switching
        // to ChatGPT's pane). Filtering to only the active pane's own popup
        // matches the panes' own filtering, just done here instead of on the
        // frontend side since popups have no frontend-owned layout state to
        // omit an entry from.
        let mgr = self.manager.borrow();
        active_popup_layout(
            mgr.popups.iter().map(|(k, p)| (k, p.rect)),
            mgr.active_pane.as_ref(),
        )
    }

    /// The hit layers forward positions and scroll distances in QR's webview
    /// CSS pixels (`PointerEvent.offsetX`/`offsetY`); CEF's mouse events want
    /// view coordinates, which are pane buffer pixels (items.id=328). The
    /// factor between them is the pane scale `k` (items.id=1006), not GTK's
    /// integer scale factor: the two agree on native Wayland, but under
    /// XWayland at 110% GTK says 1 and `k` is 1.1, and clicks landed at 1/1.1
    /// of their position. Without any factor (items.id=362) a click at scale
    /// 2 missed by half. Scaling here keeps CEF's conventions in this file, as
    /// `cef_modifiers_from_dom` does.
    fn dom_pixels_to_cef(&self, x: f64, y: f64) -> (f64, f64) {
        css_to_view(x, y, self.surface.pane_scale())
    }

    /// Opens a pane. `Err` is for the person: the pane is not open
    /// (items.id=1026, PANE-11; a failure used to leave it shown as open).
    fn open(&self, key: PaneKey, url: String, login_hosts: Arc<HostSet>) -> Result<(), String> {
        let Some(size) = self.surface.view_size_for_open() else {
            log::warn!(
                "cloud_chat_gpu_pane::pane_host: open requested before shared RenderState \
                 was ready (GLArea not realized yet) -- pane={key} not opened"
            );
            return Err(OPEN_FAILED_MESSAGE.to_string());
        };
        // `open_pane`'s own already-open guard handles a caller re-opening an
        // already-open pane, which the frontend does routinely.
        self.manager
            .borrow_mut()
            .open_pane(key, url, login_hosts, size)?;
        self.queue_draw();
        Ok(())
    }

    /// Dispatches one `PaneCommand` -- called from `commands::cloud_chat_pane`'s
    /// async IPC handlers via `AppHandle::run_on_main_thread`, which is the
    /// real cross-thread mechanism now (previously a fire-and-forget
    /// `EventLoopProxy::send_event` into a winit user-event queue that
    /// needed a *separate* explicit wake call to actually get dispatched
    /// promptly -- see the old design's `open_cloud_chat_gpu_panes` doc for the wake
    /// bug that required). `run_on_main_thread` already guarantees this
    /// runs on the GTK main thread before returning control, so there is no
    /// analogous wake-timing gap here.
    pub fn dispatch(&self, command: PaneCommand) {
        match command {
            PaneCommand::Close { key } => {
                self.manager.borrow_mut().close_pane(&key);
                self.queue_draw();
            }
            PaneCommand::SetActivePane { key } => {
                self.manager.borrow_mut().set_active_pane(key);
                self.queue_draw();
            }
            PaneCommand::AdjustZoom { key, direction } => {
                self.manager.borrow_mut().adjust_zoom(&key, direction);
            }
            PaneCommand::MouseClick {
                key,
                x,
                y,
                button,
                mouseup,
                click_count,
                buttons,
                modifiers,
            } => {
                let mut mgr = self.manager.borrow_mut();
                if !mouseup {
                    mgr.last_focus = Some(FocusTarget::Pane(key.clone()));
                }
                // items.id=365 (deferred): debug-only, opt-in. Distinguishes
                // "pane not open", "browser still Creating" (the async
                // browser_host_create_browser race), and "host missing though
                // Ready" (shouldn't happen) as three different reasons a
                // click can be silently dropped below.
                #[cfg(debug_assertions)]
                diag::input_dropped("MouseClick", !mouseup, &key, || {
                    pane_input_probe(&mgr, &key)
                });
                if let Some(host) = mgr
                    .panes
                    .get(&key)
                    .and_then(|p| p.browser_lifecycle.browser())
                    .and_then(|b| b.host())
                {
                    // items.id=313: signal CEF's own focus state on
                    // mousedown, folded in alongside items.id=332's keyboard
                    // forwarding per 313's own deferral note. Only on press,
                    // not release -- matches the `last_focus` assignment
                    // above, which is also press-only.
                    if !mouseup {
                        host.set_focus(true as _);
                    }
                    let cef_button = match button {
                        PaneMouseButton::Left => MouseButtonType::LEFT,
                        PaneMouseButton::Middle => MouseButtonType::MIDDLE,
                        PaneMouseButton::Right => MouseButtonType::RIGHT,
                    };
                    let (cx, cy) = self.dom_pixels_to_cef(x, y);
                    let ev = MouseEvent {
                        x: cx.round() as i32,
                        y: cy.round() as i32,
                        modifiers: cef_modifiers_from_dom(
                            modifiers.shift,
                            modifiers.ctrl,
                            modifiers.alt,
                            modifiers.meta,
                            buttons,
                        ),
                    };
                    host.send_mouse_click_event(
                        Some(&ev),
                        cef_button,
                        mouseup as _,
                        click_count as _,
                    );
                }
            }
            PaneCommand::KeyEvent {
                key,
                event_type,
                windows_key_code,
                dom_code,
                character,
                modifiers,
            } => {
                // items.id=365 (deferred): see MouseClick's comment above.
                #[cfg(debug_assertions)]
                diag::input_dropped(
                    "KeyEvent",
                    matches!(event_type, PaneKeyEventType::RawKeyDown),
                    &key,
                    || pane_input_probe(&self.manager.borrow(), &key),
                );
                self.key_event(
                    FocusTarget::Pane(key),
                    KeyInput {
                        event_type,
                        windows_key_code,
                        native_key_code: self.surface.native_key_code(&dom_code),
                        character,
                        modifiers,
                    },
                );
            }
            PaneCommand::MouseMove {
                key,
                x,
                y,
                leaving,
                buttons,
                modifiers,
            } => {
                let mgr = self.manager.borrow();
                if let Some(host) = mgr
                    .panes
                    .get(&key)
                    .and_then(|p| p.browser_lifecycle.browser())
                    .and_then(|b| b.host())
                {
                    let (cx, cy) = self.dom_pixels_to_cef(x, y);
                    let ev = MouseEvent {
                        x: cx.round() as i32,
                        y: cy.round() as i32,
                        modifiers: cef_modifiers_from_dom(
                            modifiers.shift,
                            modifiers.ctrl,
                            modifiers.alt,
                            modifiers.meta,
                            buttons,
                        ),
                    };
                    host.send_mouse_move_event(Some(&ev), leaving as _);
                }
            }
            PaneCommand::MouseWheel {
                key,
                x,
                y,
                delta_x,
                delta_y,
                modifiers,
            } => {
                let mgr = self.manager.borrow();
                if let Some(host) = mgr
                    .panes
                    .get(&key)
                    .and_then(|p| p.browser_lifecycle.browser())
                    .and_then(|b| b.host())
                {
                    let (cx, cy) = self.dom_pixels_to_cef(x, y);
                    let ev = MouseEvent {
                        x: cx.round() as i32,
                        y: cy.round() as i32,
                        modifiers: cef_modifiers_from_dom(
                            modifiers.shift,
                            modifiers.ctrl,
                            modifiers.alt,
                            modifiers.meta,
                            0,
                        ),
                    };
                    // FIX (items.id=329): CEF's wheel-delta convention is
                    // inverted relative to the DOM `WheelEvent.deltaY/deltaX`
                    // this value traces back to (PaneHitLayer.tsx's
                    // `wheelDeltaPixels` -> `forward_pane_mouse_wheel`) --
                    // confirmed live on Claude.ai, scroll direction was
                    // backwards. The superseded Path A code (dead,
                    // `build_pane_hit_widget`) flagged this exact sign as an
                    // unverified assumption; nobody had scroll-tested it
                    // until now.
                    let (cdx, cdy) = self.dom_pixels_to_cef(delta_x, delta_y);
                    host.send_mouse_wheel_event(
                        Some(&ev),
                        -cdx.round() as i32,
                        -cdy.round() as i32,
                    );
                }
            }
            // items.id=234: identical to the MouseClick/MouseMove/MouseWheel
            // arms above, looking up mgr.popups instead of mgr.panes.
            PaneCommand::PopupMouseClick {
                key,
                x,
                y,
                button,
                mouseup,
                click_count,
                buttons,
                modifiers,
            } => {
                let mut mgr = self.manager.borrow_mut();
                if !mouseup {
                    mgr.last_focus = Some(FocusTarget::Popup(key.clone()));
                }
                if let Some(host) = mgr
                    .popups
                    .get(&key)
                    .and_then(|p| p.lifecycle.browser())
                    .and_then(|b| b.host())
                {
                    // items.id=313: same focus signal as the pane MouseClick
                    // arm above.
                    if !mouseup {
                        host.set_focus(true as _);
                    }
                    let cef_button = match button {
                        PaneMouseButton::Left => MouseButtonType::LEFT,
                        PaneMouseButton::Middle => MouseButtonType::MIDDLE,
                        PaneMouseButton::Right => MouseButtonType::RIGHT,
                    };
                    let (cx, cy) = self.dom_pixels_to_cef(x, y);
                    let ev = MouseEvent {
                        x: cx.round() as i32,
                        y: cy.round() as i32,
                        modifiers: cef_modifiers_from_dom(
                            modifiers.shift,
                            modifiers.ctrl,
                            modifiers.alt,
                            modifiers.meta,
                            buttons,
                        ),
                    };
                    host.send_mouse_click_event(
                        Some(&ev),
                        cef_button,
                        mouseup as _,
                        click_count as _,
                    );
                }
            }
            PaneCommand::PopupMouseMove {
                key,
                x,
                y,
                leaving,
                buttons,
                modifiers,
            } => {
                let mgr = self.manager.borrow();
                if let Some(host) = mgr
                    .popups
                    .get(&key)
                    .and_then(|p| p.lifecycle.browser())
                    .and_then(|b| b.host())
                {
                    let (cx, cy) = self.dom_pixels_to_cef(x, y);
                    let ev = MouseEvent {
                        x: cx.round() as i32,
                        y: cy.round() as i32,
                        modifiers: cef_modifiers_from_dom(
                            modifiers.shift,
                            modifiers.ctrl,
                            modifiers.alt,
                            modifiers.meta,
                            buttons,
                        ),
                    };
                    host.send_mouse_move_event(Some(&ev), leaving as _);
                }
            }
            PaneCommand::PopupMouseWheel {
                key,
                x,
                y,
                delta_x,
                delta_y,
                modifiers,
            } => {
                let mgr = self.manager.borrow();
                if let Some(host) = mgr
                    .popups
                    .get(&key)
                    .and_then(|p| p.lifecycle.browser())
                    .and_then(|b| b.host())
                {
                    let (cx, cy) = self.dom_pixels_to_cef(x, y);
                    let ev = MouseEvent {
                        x: cx.round() as i32,
                        y: cy.round() as i32,
                        modifiers: cef_modifiers_from_dom(
                            modifiers.shift,
                            modifiers.ctrl,
                            modifiers.alt,
                            modifiers.meta,
                            0,
                        ),
                    };
                    // FIX (items.id=329): see the `PaneCommand::MouseWheel`
                    // arm above -- same inverted-sign bug, same fix.
                    let (cdx, cdy) = self.dom_pixels_to_cef(delta_x, delta_y);
                    host.send_mouse_wheel_event(
                        Some(&ev),
                        -cdx.round() as i32,
                        -cdy.round() as i32,
                    );
                }
            }
            PaneCommand::PopupKeyEvent {
                key,
                event_type,
                windows_key_code,
                dom_code,
                character,
                modifiers,
            } => self.key_event(
                FocusTarget::Popup(key),
                KeyInput {
                    event_type,
                    windows_key_code,
                    native_key_code: self.surface.native_key_code(&dom_code),
                    character,
                    modifiers,
                },
            ),
            PaneCommand::PaneText { key, input } => self.text_event(FocusTarget::Pane(key), input),
            PaneCommand::PopupText { key, input } => {
                self.text_event(FocusTarget::Popup(key), input)
            }
            PaneCommand::ClosePopup { key } => {
                // A send error means the receiver is gone (app teardown):
                // nothing left to close.
                let _ = self.manager.borrow().popup_close_tx.send(key);
                self.queue_draw();
            }
            PaneCommand::ReassertOsFocus => {
                let mgr = self.manager.borrow();
                let Some(target) = mgr.last_focus.clone() else {
                    return;
                };
                // Reasserts exactly the ONE browser (pane XOR popup) that
                // last_focus says actually held focus -- see FocusTarget's
                // own doc: this fix's first attempt reasserted active_pane's
                // host AND its popup's host unconditionally, which fared
                // worse specifically when a popup was the thing actually
                // focused (the two browsers contending). Falls back from
                // Popup to its parent Pane if that popup has since closed
                // (force_close_popup doesn't eagerly clear last_focus for
                // the popup-closed-but-pane-still-open case).
                let host = match &target {
                    FocusTarget::Popup(key) => mgr
                        .popups
                        .get(key)
                        .and_then(|p| p.lifecycle.browser())
                        .and_then(|b| b.host())
                        .or_else(|| {
                            mgr.panes
                                .get(key)
                                .and_then(|p| p.browser_lifecycle.browser())
                                .and_then(|b| b.host())
                        }),
                    FocusTarget::Pane(key) => mgr
                        .panes
                        .get(key)
                        .and_then(|p| p.browser_lifecycle.browser())
                        .and_then(|b| b.host()),
                };
                if let Some(host) = host {
                    // Same order/semantics as set_active_pane's own
                    // "reclaim after hidden" path -- see PaneCommand's own
                    // doc for why this variant exists.
                    host.was_hidden(false as _);
                    host.set_focus(true as _);
                }
            }
        }
    }

    /// A key forwarded to a pane or popup. items.id=368: it is also the last
    /// thing interacted with, popup or pane (FocusTarget's own doc).
    fn key_event(&self, target: FocusTarget, input: KeyInput) {
        self.manager.borrow_mut().last_focus = Some(target.clone());
        self.route_key(target, input);
    }

    fn route_key(&self, target: FocusTarget, input: KeyInput) {
        let ticket = {
            let mut mgr = self.manager.borrow_mut();
            let Some((host, generation)) = mgr.target_host(&target) else {
                return;
            };
            let Some(Input::Key(input)) = mgr.pastes.hold(&target, generation, Input::Key(input))
            else {
                return;
            };
            let command = self.surface.is_command_modifier(&input.modifiers);
            let chord = key_input::chord(input.event_type, command, input.windows_key_code);
            match chord {
                Chord::PasteChar => return,
                Chord::Paste => mgr.pastes.begin(target, generation, Fallback::Key(input)),
                Chord::Plain | Chord::CopySelection => {
                    self.send_key(&host, &input);
                    if chord == Chord::CopySelection {
                        mgr.copy_selection(&target);
                    }
                    return;
                }
            }
        };
        self.request_paste(ticket);
    }

    /// Composed text for a pane or popup.
    fn text_event(&self, target: FocusTarget, input: TextInput) {
        self.manager.borrow_mut().last_focus = Some(target.clone());
        self.route_text(target, input);
    }

    fn route_text(&self, target: FocusTarget, input: TextInput) {
        let mut mgr = self.manager.borrow_mut();
        let Some((host, generation)) = mgr.target_host(&target) else {
            return;
        };
        let Some(Input::Text(input)) = mgr.pastes.hold(&target, generation, Input::Text(input))
        else {
            return;
        };
        if mgr.compositions.admit(&target, generation, &input) {
            key_input::send_text(&host, &input);
        }
    }

    fn send_key(&self, host: &cef::BrowserHost, input: &KeyInput) {
        host.send_key_event(Some(&key_input::cef_key_event(input)));
    }

    /// The context menu's Paste, for the browser the menu was opened on. It
    /// takes the same path as the key, so it works where CEF cannot read the
    /// clipboard itself (PANE-12).
    fn menu_paste(&self, target: FocusTarget, generation: u64) {
        let ticket = {
            let mut mgr = self.manager.borrow_mut();
            let current = mgr.target_host(&target).map(|(_, g)| g);
            if current != Some(generation) || mgr.pastes.is_pending(&target, generation) {
                return;
            }
            // items.id=1076: the paste replaces the composition.
            mgr.end_composition(&target, TextInput::Cancel);
            mgr.pastes.begin(target, generation, Fallback::Menu)
        };
        self.request_paste(ticket);
    }

    /// Call with the manager not borrowed (`read_clipboard_text`).
    fn request_paste(&self, ticket: u64) {
        // A clipboard owner that never answers must not hold the keyboard.
        let manager = self.manager.clone();
        self.surface.run_on_main_every(
            PASTE_WAIT,
            Box::new(move || {
                if manager.borrow_mut().pastes.expire(ticket) {
                    log::warn!(
                        "cloud_chat_gpu_pane::pane_host: the clipboard did not answer; \
                         the paste and the keys behind it are dropped"
                    );
                }
                false
            }),
        );
        let host = self.clone();
        self.surface
            .read_clipboard_text(Box::new(move |text| host.paste_arrived(ticket, text)));
    }

    fn paste_arrived(&self, ticket: u64, text: Option<String>) {
        let (target, held) = {
            let mut mgr = self.manager.borrow_mut();
            let Some(target) = mgr.pastes.target_of(ticket) else {
                return;
            };
            let browser = mgr.target_browser(&target);
            let current = browser.as_ref().map(|(_, g)| *g);
            let Some((fallback, held)) = mgr.pastes.finish(ticket, current) else {
                return;
            };
            let Some((browser, _)) = browser else {
                return;
            };
            let Some(host) = browser.host() else {
                return;
            };
            match text.filter(|t| !t.is_empty()) {
                // `{u32::MAX, u32::MAX}` is CEF's "insert at the cursor"; a
                // null range silently did nothing (items.id=547).
                Some(text) => host.ime_commit_text(
                    Some(&cef::CefString::from(text.as_str())),
                    Some(&cef::Range {
                        from: u32::MAX,
                        to: u32::MAX,
                    }),
                    0,
                ),
                None => match fallback {
                    Fallback::Key(input) => self.send_key(&host, &input),
                    Fallback::Menu => {
                        if let Some(frame) = browser.focused_frame() {
                            frame.paste();
                        }
                    }
                },
            }
            (target, held)
        };
        for input in held {
            match input {
                Input::Key(input) => self.route_key(target.clone(), input),
                Input::Text(input) => self.route_text(target.clone(), input),
            }
        }
    }

    /// Every popup the host tracks, hidden ones included, with the rect its
    /// opened event carried (items.id=1026, PANE-10).
    fn popups(&self) -> Vec<(PaneKey, PaneRectFraction)> {
        self.manager
            .borrow()
            .popups
            .iter()
            .map(|(key, popup)| (key.clone(), popup.rect))
            .collect()
    }

    /// Every currently-open pane's key, in open order.
    pub fn pane_keys(&self) -> Vec<PaneKey> {
        self.manager.borrow().panes.keys().cloned().collect()
    }

    /// The live count, for the debug rig hooks -- see
    /// `PaneManager::open_pane_count`.
    pub fn open_pane_count(&self) -> Arc<AtomicUsize> {
        self.open_pane_count.clone()
    }

    /// Asks the platform surface for a frame -- called from CEF's paint
    /// callbacks and from
    /// `set_pane_layout` (commands/cloud_chat_pane.rs) for an immediate resync
    /// the moment the frontend reports new layout fractions.
    pub fn queue_draw(&self) {
        self.surface.request_redraw();
    }
}

// ---------------------------------------------------------------------------
// Main-thread-only global access
// ---------------------------------------------------------------------------
//
// `PaneHost` (`Rc` state and the platform's widgets) is not `Send`, so it cannot be reached
// via `tauri::State` from `commands::cloud_chat_pane`'s async (tokio-side)
// handlers the way the old `EventLoopProxy<PaneCommand>` -- Send + Sync by
// winit's own guarantee -- was. The replacement is Tauri's own
// `AppHandle::run_on_main_thread(closure)`: the closure itself must be
// `Send`, but it EXECUTES on the main thread, so it can safely reach a
// thread-local holding the real, non-Send `PaneHost` from inside its own
// body. This is simpler than the old design, not just a substitute for it:
// `run_on_main_thread` is dispatch AND wake in one call (it's Tauri/tao's
// own main-thread queue, serviced as part of GTK's ordinary main-loop
// operation) -- the old design's `EventLoopProxy::send_event` needed a
// *separate*, explicit `run_on_main_thread(|| {})` wake call right after it
// (see the old `open_cloud_chat_gpu_panes` doc), because sending into winit's queue
// alone did not guarantee `tao` would notice and dispatch it promptly. That
// whole class of bug has no equivalent here.

thread_local! {
    static HOST: RefCell<Option<PaneHost>> = const { RefCell::new(None) };
}

/// Installs the process-wide pane host. Must run once, on the main thread,
/// after the main Tauri window exists (the Linux surface needs
/// `WebviewWindow::gtk_window()`/`default_vbox()`). Returns the live open-pane-count handle for the
/// debug rig hooks, which run off the main thread.
/// `None` when the host was skipped (items.id=1010).
pub fn install(
    window: &tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Option<Arc<AtomicUsize>> {
    let host = crate::cloud_chat_gpu_pane::linux::surface::install(window, app_handle)?;
    let count = host.open_pane_count();
    HOST.with(|h| *h.borrow_mut() = Some(host));
    Some(count)
}

/// Opens a pane on the process-wide host. Main thread only, like `dispatch`.
pub fn open(key: PaneKey, url: String, login_hosts: Arc<HostSet>) -> Result<(), String> {
    HOST.with(|h| match h.borrow().as_ref() {
        Some(host) => host.open(key, url, login_hosts),
        None => Err(OPEN_FAILED_MESSAGE.to_string()),
    })
}

/// The process-wide host's popups. Main thread only, like `dispatch`.
pub fn popups() -> Vec<(PaneKey, PaneRectFraction)> {
    HOST.with(|h| {
        h.borrow()
            .as_ref()
            .map(PaneHost::popups)
            .unwrap_or_default()
    })
}

/// The process-wide host's panes whose page was not loaded (items.id=1093).
/// Main thread only, like `dispatch`.
pub fn unloaded() -> Vec<PaneKey> {
    HOST.with(|h| {
        h.borrow()
            .as_ref()
            .map(|host| {
                unloaded_panes(
                    host.manager
                        .borrow()
                        .panes
                        .iter()
                        .map(|(key, pane)| (key, &pane.browser_lifecycle)),
                )
            })
            .unwrap_or_default()
    })
}

/// Runs `command` against the process-wide pane host. Must be called from
/// the main thread -- the intended call site is inside an
/// `AppHandle::run_on_main_thread` closure (see
/// `commands::cloud_chat_pane::open_cloud_chat_gpu_panes`/`close_cloud_chat_gpu_pane`), which
/// guarantees that. A call before `install()` (shouldn't happen -- the main
/// window exists long before any pane can open) is logged and dropped, not a
/// panic.
pub fn dispatch(command: PaneCommand) {
    HOST.with(|h| match h.borrow().as_ref() {
        Some(host) => host.dispatch(command),
        None => log::warn!("cloud_chat_gpu_pane::pane_host: dispatch called before install()"),
    });
}

/// items.id=1006: records QR's webview `devicePixelRatio` for this host.
/// Callable from any thread; read on the main thread at the next redraw.
pub fn report_webview_scale(device_pixel_ratio: f64) {
    crate::cloud_chat_gpu_pane::pane_scale::report_webview_scale(device_pixel_ratio);
}

/// Requests a redraw on the process-wide pane host's surface. Same
/// main-thread-only contract as `dispatch`. Used by
/// `commands::cloud_chat_pane::set_pane_layout` for an immediate resync the
/// moment the frontend reports new layout fractions.
pub fn queue_draw() {
    HOST.with(|h| {
        if let Some(host) = h.borrow().as_ref() {
            host.queue_draw();
        }
    });
}

/// Main thread only, like `dispatch`. Sends every open pane's site-data clear
/// and reports through `tracker` (items.id=622). Returns the origins the clear
/// was sent for, or `None` when no browser was up to send it through; the
/// caller forgets them only once `tracker` confirms (audit M-13).
pub fn clear_site_data_all(
    tracker: &Arc<crate::cloud_chat_gpu_pane::site_data::Tracker>,
) -> Option<Vec<String>> {
    HOST.with(|h| {
        h.borrow()
            .as_ref()
            .and_then(|host| host.manager.borrow().clear_site_data_all(tracker))
    })
}

/// Closes every currently-open pane. Same main-thread-only contract as
/// `dispatch` -- the intended (only) call site is main.rs's `RunEvent::Exit`
/// handler (items.id=315), which already runs synchronously on the main
/// thread, so unlike `dispatch`'s usual callers this does not need
/// `run_on_main_thread` wrapping. Must run before `cef::shutdown()`: closing
/// each pane's browser here is what lets CEF release its own GPU/Vulkan
/// resources cleanly, rather than tao's unconditional `process::exit()`
/// tearing them down while a browser instance is still alive.
pub fn close_all_panes() {
    // items.id=622: closing every pane at once is the key-leave cleanup (which
    // has already cleared and waited) or app exit (which must start no new work).
    let _suppress = crate::cloud_chat_gpu_pane::site_data::suppress_last_close_clear();
    HOST.with(|h| {
        if let Some(host) = h.borrow().as_ref() {
            for key in host.pane_keys() {
                host.dispatch(PaneCommand::Close { key });
            }
        }
    });
    // Handoff 4 task 17: each close above forgot its own pane and popup; this
    // drops anything left over, so no selected text or paint outlives
    // sign-out.
    crate::cloud_chat_gpu_pane::render::forget_all_pane_caches();
}

/// Waits for every pane and popup browser to have closed, at most `bound`, and
/// returns how many were left (items.id=992). For the exit handler only, after
/// `close_all_panes` and before `cef::shutdown()`. It blocks the calling
/// thread; CEF closes browsers on its own UI thread.
///
/// Every browser still open is asked to close first: one whose last-pane
/// site-data clear is waiting on a main-thread timer (`site_data`) would
/// otherwise sit out the bound, as that timer cannot run during this wait.
pub fn wait_for_browsers_closed(bound: std::time::Duration) -> usize {
    for browser in BROWSERS.open() {
        browser.dispose();
    }
    BROWSERS.wait_for_none(bound)
}

#[cfg(test)]
mod popup_tests {
    //! items.id=853: popup placement and the user-close decision. A
    //! `PaneManager` needs a live `tauri::AppHandle`, so the close path is
    //! covered through the pure `popup_close_targets` plus the channel
    //! `PaneCommand::ClosePopup` feeds, not through `force_close_popup`.
    use super::*;
    use crate::cloud_chat_gpu_pane::render::PopupFeatureInts;

    const WINDOW: (u32, u32) = (1600, 1000);
    /// The content-body pane rect (x, y, w, h) inside `WINDOW`, clear of the
    /// rail and the content-head.
    const PANE: (u32, u32, u32, u32) = (300, 120, 800, 600);

    fn features(w: Option<i32>, h: Option<i32>) -> PopupFeatureInts {
        PopupFeatureInts {
            x: None,
            y: None,
            width: w,
            height: h,
        }
    }

    fn pixels(frac: &PaneRectFraction) -> (u32, u32, u32, u32) {
        pane_pixel_rect(WINDOW, frac).expect("popup rect is non-degenerate")
    }

    fn inside(inner: (u32, u32, u32, u32), outer: (u32, u32, u32, u32)) -> bool {
        // One pixel of slack: the rect is stored as fractions and rounded back.
        inner.0 + 1 >= outer.0
            && inner.1 + 1 >= outer.1
            && inner.0 + inner.2 <= outer.0 + outer.2 + 1
            && inner.1 + inner.3 <= outer.1 + outer.3 + 1
    }

    #[test]
    fn huge_request_is_capped_to_the_parent_pane() {
        let r = resolve_popup_rect(WINDOW, Some(PANE), &features(Some(3000), Some(3000)), 1.0);
        let p = pixels(&r);
        assert_eq!((p.2, p.3), (800, 600));
        assert!(inside(p, PANE), "popup {p:?} escapes pane {PANE:?}");
    }

    #[test]
    fn huge_request_in_an_800x600_pane_keeps_the_pane_chrome_clear() {
        // The pane x sits in the content-head directly above the pane body.
        let head = (PANE.0, PANE.1 - 40, PANE.2, 40);
        let p = pixels(&resolve_popup_rect(
            WINDOW,
            Some(PANE),
            &features(Some(3000), Some(3000)),
            1.0,
        ));
        assert!(
            p.1 >= head.1 + head.3,
            "popup {p:?} reaches the head {head:?}"
        );
    }

    #[test]
    fn default_size_is_capped_in_a_small_pane() {
        let small = (400, 300, 300, 300);
        let p = pixels(&resolve_popup_rect(
            WINDOW,
            Some(small),
            &features(None, None),
            1.0,
        ));
        // 480x640 default, capped to the 300x300 pane.
        assert_eq!((p.2, p.3), (300, 300));
        assert!(inside(p, small));
    }

    #[test]
    fn smaller_than_the_pane_request_is_honoured_and_centred() {
        let p = pixels(&resolve_popup_rect(
            WINDOW,
            Some(PANE),
            &features(Some(300), Some(200)),
            1.0,
        ));
        assert_eq!((p.2, p.3), (300, 200));
        assert!(inside(p, PANE));
        // Centred on the pane.
        assert_eq!(p.0 + p.2 / 2, PANE.0 + PANE.2 / 2);
        assert_eq!(p.1 + p.3 / 2, PANE.1 + PANE.3 / 2);
    }

    #[test]
    fn no_parent_keeps_the_window_fallback() {
        // Unchanged behaviour: window cap only, centred on the window.
        let big = pixels(&resolve_popup_rect(
            WINDOW,
            None,
            &features(Some(3000), Some(3000)),
            1.0,
        ));
        assert_eq!((big.2, big.3), WINDOW);
        let default = pixels(&resolve_popup_rect(
            WINDOW,
            None,
            &features(None, None),
            1.0,
        ));
        assert_eq!((default.2, default.3), (480, 640));
        assert_eq!(default.0 + default.2 / 2, WINDOW.0 / 2);
        assert_eq!(default.1 + default.3 / 2, WINDOW.1 / 2);
    }

    #[test]
    fn the_default_and_requested_sizes_are_css_pixels() {
        let default = pixels(&resolve_popup_rect(
            WINDOW,
            None,
            &features(None, None),
            1.5,
        ));
        assert_eq!((default.2, default.3), (720, 960));
        let asked = pixels(&resolve_popup_rect(
            WINDOW,
            Some(PANE),
            &features(Some(300), Some(200)),
            2.0,
        ));
        assert_eq!((asked.2, asked.3), (600, 400));
    }

    #[test]
    fn a_scaled_popup_is_still_capped_to_the_parent_pane() {
        let p = pixels(&resolve_popup_rect(
            WINDOW,
            Some(PANE),
            &features(None, None),
            2.0,
        ));
        assert_eq!((p.2, p.3), (800, 600));
        assert!(inside(p, PANE), "popup {p:?} escapes pane {PANE:?}");
    }

    #[test]
    fn result_never_leaves_the_window() {
        let corner = (1500, 900, 100, 100);
        for parent in [Some(PANE), Some(corner), None] {
            for f in [
                features(None, None),
                features(Some(3000), Some(3000)),
                features(Some(1), Some(1)),
                features(Some(-5), Some(0)),
            ] {
                let p = pixels(&resolve_popup_rect(WINDOW, parent, &f, 1.0));
                assert!(p.0 + p.2 <= WINDOW.0 && p.1 + p.3 <= WINDOW.1, "{p:?}");
            }
        }
        // A tiny window: the popup is never larger than the window.
        let p = pane_pixel_rect(
            (200, 150),
            &resolve_popup_rect((200, 150), None, &features(Some(3000), Some(3000)), 1.0),
        )
        .unwrap();
        assert_eq!((p.2, p.3), (200, 150));
    }

    #[test]
    fn close_targets_keep_open_popups_once_in_order() {
        let open = ["a".to_string(), "b".to_string()];
        let requested = vec![
            "b".to_string(),
            "gone".to_string(),
            "a".to_string(),
            "b".to_string(),
        ];
        let targets = popup_close_targets(requested, |k| open.contains(k));
        assert_eq!(targets, vec!["b".to_string(), "a".to_string()]);
        assert!(popup_close_targets(vec![], |_| true).is_empty());
        assert!(popup_close_targets(vec!["x".to_string()], |_| false).is_empty());
    }

    #[test]
    fn close_popup_key_travels_the_popup_close_channel() {
        // ClosePopup's dispatch arm does exactly this send; the drain reads it
        // back and hands it to popup_close_targets.
        let (tx, rx) = std::sync::mpsc::channel::<PaneKey>();
        tx.send("duckai".to_string()).unwrap();
        tx.send("duckai".to_string()).unwrap();
        let mut requested = Vec::new();
        while let Ok(key) = rx.try_recv() {
            requested.push(key);
        }
        let targets = popup_close_targets(requested, |k| k == "duckai");
        assert_eq!(targets, vec!["duckai".to_string()]);
    }
}

#[cfg(test)]
mod boundary_tests {
    //! items.id=941: the decisions the shared host keeps on its side of
    //! `PaneSurface`.
    use super::*;

    fn labels(is_editable: bool, has_selection: bool) -> Vec<String> {
        context_menu_items(is_editable, has_selection, None)
            .into_iter()
            .map(|(label, _)| label)
            .collect()
    }

    fn link() -> ExternalLink {
        ExternalLink::of("https://a.test/path?q=1#f").unwrap()
    }

    #[derive(Default)]
    struct RecordingOpener(std::sync::Mutex<Vec<String>>);

    impl UrlOpener for RecordingOpener {
        fn open(&self, url: &str) -> Result<(), String> {
            self.0.lock().unwrap().push(url.to_owned());
            Ok(())
        }
    }

    /// The URLs opened and the command left for CEF after one answered menu.
    fn answer(
        chosen: Option<MenuId>,
        link: Option<&ExternalLink>,
    ) -> (Vec<String>, Option<MenuId>) {
        let opener = RecordingOpener::default();
        let cef = menu_choice(chosen, link, &opener, &|| {}, &|| {});
        let opened = opener.0.lock().unwrap().clone();
        (opened, cef)
    }

    #[test]
    fn a_link_adds_one_entry_first_and_leaves_the_rest() {
        let items = context_menu_items(false, false, Some(&link()));
        assert_eq!(
            items,
            [("Open a.test in your browser".to_owned(), OPEN_LINK)]
        );
        let all = context_menu_items(true, true, Some(&link()));
        assert_eq!(all[0].1, OPEN_LINK);
        assert_eq!(all[1..], context_menu_items(true, true, None)[..]);
    }

    #[test]
    fn choosing_the_link_opens_exactly_its_url_once_and_runs_nothing_in_the_page() {
        let (opened, cef) = answer(Some(OPEN_LINK), Some(&link()));
        assert_eq!(opened, ["https://a.test/path?q=1#f"]);
        assert_eq!(cef, None);
    }

    #[test]
    fn a_dismissed_menu_or_another_entry_opens_nothing() {
        let link = link();
        for chosen in [
            None,
            Some(MenuId::COPY),
            Some(MenuId::CUT),
            Some(MenuId::PASTE),
            Some(MenuId::SELECT_ALL),
        ] {
            assert!(answer(chosen, Some(&link)).0.is_empty());
        }
        assert_eq!(answer(None, Some(&link)).1, None);
        assert_eq!(
            answer(Some(MenuId::COPY), Some(&link)).1,
            Some(MenuId::COPY)
        );
        assert_eq!(answer(Some(OPEN_LINK), None), (Vec::new(), None));
    }

    #[test]
    fn the_context_menu_offers_only_what_the_target_allows() {
        assert!(labels(false, false).is_empty());
        assert_eq!(labels(false, true), ["Copy"]);
        assert_eq!(labels(true, false), ["Cut", "Paste", "Select All"]);
        assert_eq!(labels(true, true), ["Copy", "Cut", "Paste", "Select All"]);
        let commands: Vec<MenuId> = context_menu_items(true, true, None)
            .iter()
            .map(|(_, id)| *id)
            .collect();
        assert!(
            commands == [MenuId::COPY, MenuId::CUT, MenuId::PASTE, MenuId::SELECT_ALL],
            "a label is wired to another command"
        );
    }

    #[test]
    fn only_the_active_panes_popup_is_drawn() {
        let rect = PaneRectFraction {
            x: 0.1,
            y: 0.2,
            width: 0.3,
            height: 0.4,
        };
        let (a, b) = ("a".to_string(), "b".to_string());
        let drawn = |active: Option<&PaneKey>| {
            let mut keys: Vec<PaneKey> =
                active_popup_layout([(&a, rect), (&b, rect)].into_iter(), active)
                    .into_keys()
                    .collect();
            keys.sort();
            keys
        };
        assert_eq!(drawn(Some(&b)), std::slice::from_ref(&b));
        assert!(drawn(None).is_empty());
        assert!(drawn(Some(&"c".to_string())).is_empty());
    }

    fn test_popup_state(generation: u64) -> PopupState {
        let (_tx, events_rx) = mailbox();
        PopupState {
            lifecycle: PopupLifecycleState::Creating,
            events_rx,
            size: Arc::new(Mutex::new(
                crate::cloud_chat_gpu_pane::render::LogicalSize::default(),
            )),
            rect: PaneRectFraction {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            last_applied_size: None,
            generation,
        }
    }

    /// PANE-9: reproduced against the old code first (handoff 4 task 17).
    #[test]
    fn a_popup_that_closes_itself_leaves_no_selected_text_or_paint_behind() {
        use crate::cloud_chat_gpu_pane::{cache_gate, render};
        let key: PaneKey = "selfclose-test".to_string();
        let generation = cache_gate::next_generation();
        // What the popup's handlers had cached while it was open.
        render::test_cache_popup(&key, generation, "signed-in text the person selected");
        let mut popups = HashMap::new();
        popups.insert(key.clone(), test_popup_state(generation));

        let notes = finish_self_closed_popups(&mut popups, vec![key.clone()]);

        assert_eq!(notes.len(), 1);
        assert!(popups.is_empty());
        assert_eq!(
            render::popup_selected_text(&key),
            None,
            "selected text outlived the popup"
        );
        assert!(
            !render::test_popup_paint_pending(&key),
            "a paint outlived the popup"
        );
        // A selection or paint CEF delivers after the close is dropped.
        render::test_cache_popup(&key, generation, "late");
        assert_eq!(render::popup_selected_text(&key), None);
        assert!(!render::test_popup_paint_pending(&key));
        // The next popup under the same pane still works.
        let next = cache_gate::next_generation();
        render::test_cache_popup(&key, next, "next popup");
        assert_eq!(
            render::popup_selected_text(&key).as_deref(),
            Some("next popup")
        );
        render::forget_popup(&key, next);
    }

    #[test]
    fn a_closed_panes_late_selection_is_not_kept() {
        use crate::cloud_chat_gpu_pane::{cache_gate, render};
        let key: PaneKey = "pane-close-test".to_string();
        let generation = cache_gate::next_generation();
        render::test_cache_pane(&key, generation, "selected in the pane");
        render::forget_pane(&key, generation);
        assert_eq!(render::pane_selected_text(&key), None);
        assert!(!render::test_pane_paint_pending(&key));
        render::test_cache_pane(&key, generation, "arrived after the close");
        assert_eq!(render::pane_selected_text(&key), None);
        assert!(!render::test_pane_paint_pending(&key));
    }

    #[test]
    fn forgetting_all_caches_leaves_no_selection_or_paint() {
        use crate::cloud_chat_gpu_pane::{cache_gate, render};
        let (pane, popup): (PaneKey, PaneKey) = ("all-pane".into(), "all-popup".into());
        let generation = cache_gate::next_generation();
        render::test_cache_pane(&pane, generation, "pane text");
        render::test_cache_popup(&popup, generation, "popup text");
        render::forget_all_pane_caches();
        assert_eq!(render::pane_selected_text(&pane), None);
        assert_eq!(render::popup_selected_text(&popup), None);
        assert!(!render::test_pane_paint_pending(&pane));
        assert!(!render::test_popup_paint_pending(&popup));
    }
}

#[cfg(test)]
mod first_load_tests {
    use super::{panes_free_to_load, BrowserLifecycle};
    use crate::cloud_chat_gpu_pane::site_data::must_clear_before_first_load;

    fn a_new_pane_must_wait(open: &[&BrowserLifecycle]) -> bool {
        must_clear_before_first_load(panes_free_to_load(open.iter().copied()), 1)
    }

    #[test]
    fn a_second_pane_opened_while_the_first_is_still_clearing_waits_too() {
        let mut first = BrowserLifecycle::new();
        first.hold_first_load();
        assert!(a_new_pane_must_wait(&[&first]));
    }

    #[test]
    fn a_pane_opened_after_an_unanswered_clear_waits_too() {
        let mut first = BrowserLifecycle::new();
        first.hold_first_load();
        first.drop_first_load();
        assert!(a_new_pane_must_wait(&[&first]));
    }

    /// items.id=1093: what "Try again" relies on. With the refused pane closed
    /// (gone from the list), its replacement is held for a new clear.
    #[test]
    fn only_a_refused_pane_is_reported_and_its_replacement_waits() {
        let refused_key = "duckai".to_string();
        let loading_key = "gemini".to_string();
        let held_key = "claude".to_string();
        let mut refused = BrowserLifecycle::new();
        refused.hold_first_load();
        refused.drop_first_load();
        let loading = BrowserLifecycle::new();
        let mut held = BrowserLifecycle::new();
        held.hold_first_load();
        assert_eq!(
            super::unloaded_panes(
                [
                    (&refused_key, &refused),
                    (&loading_key, &loading),
                    (&held_key, &held)
                ]
                .into_iter()
            ),
            std::slice::from_ref(&refused_key)
        );
        assert!(a_new_pane_must_wait(&[]));
    }

    #[test]
    fn a_pane_that_is_loading_keeps_the_listed_data() {
        let loading = BrowserLifecycle::new();
        let mut held = BrowserLifecycle::new();
        held.hold_first_load();
        assert!(!a_new_pane_must_wait(&[&loading, &held]));
    }
}

#[cfg(test)]
mod redraw_timer_tests {
    //! items.id=1093: the timer runs exactly while a pane is open.

    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use super::{RedrawTimer, REDRAW_EVERY};
    use crate::cloud_chat_gpu_pane::platform::{NativeMenu, PaneSurface};
    use crate::cloud_chat_gpu_pane::render::LogicalSize;
    use crate::commands::cloud_chat_pane::PaneEventModifiers;

    type Tick = Box<dyn FnMut() -> bool>;

    #[derive(Default)]
    struct FakeSurface {
        /// The running timers, as the platform's main loop holds them.
        timers: RefCell<Vec<(Duration, Tick)>>,
        redraws: Cell<usize>,
    }

    impl FakeSurface {
        /// One pass of the main loop: every timer fires, and those that
        /// answer false are dropped. Returns how many are left.
        fn fire(&self) -> usize {
            let mut timers = self.timers.borrow_mut();
            timers.retain_mut(|(_, tick)| tick());
            timers.len()
        }
    }

    impl PaneSurface for FakeSurface {
        fn view_size_for_open(&self) -> Option<LogicalSize> {
            None
        }
        fn pane_scale(&self) -> f64 {
            1.0
        }
        fn request_redraw(&self) {
            self.redraws.set(self.redraws.get() + 1);
        }
        fn release_pointer_grab(&self) {}
        fn present_context_menu(&self, _menu: NativeMenu) {}
        fn run_on_main_every(&self, interval: Duration, tick: Tick) {
            self.timers.borrow_mut().push((interval, tick));
        }
        fn read_clipboard_text(&self, _done: Box<dyn FnOnce(Option<String>)>) {}
        fn is_command_modifier(&self, _modifiers: &PaneEventModifiers) -> bool {
            false
        }
        fn native_key_code(&self, _dom_code: &str) -> i32 {
            0
        }
    }

    fn rig() -> (
        RedrawTimer,
        Rc<FakeSurface>,
        Rc<dyn PaneSurface>,
        Arc<AtomicUsize>,
    ) {
        let fake = Rc::new(FakeSurface::default());
        let surface: Rc<dyn PaneSurface> = fake.clone();
        (
            RedrawTimer::default(),
            fake,
            surface,
            Arc::new(AtomicUsize::new(0)),
        )
    }

    fn close(open_panes: &AtomicUsize) {
        open_panes.fetch_sub(1, Ordering::Relaxed);
    }

    #[test]
    fn no_timer_runs_until_a_pane_opens() {
        let (_timer, fake, _surface, _open) = rig();
        assert!(fake.timers.borrow().is_empty());
    }

    #[test]
    fn an_open_pane_is_redrawn_on_every_tick() {
        let (timer, fake, surface, open) = rig();
        timer.pane_opened(&surface, &open);
        assert_eq!(open.load(Ordering::Relaxed), 1);
        assert_eq!(fake.timers.borrow()[0].0, REDRAW_EVERY);
        for _ in 0..100 {
            assert_eq!(fake.fire(), 1);
        }
        assert_eq!(fake.redraws.get(), 100);
    }

    #[test]
    fn a_second_pane_shares_the_timer_and_keeps_it_after_the_first_closes() {
        let (timer, fake, surface, open) = rig();
        timer.pane_opened(&surface, &open);
        timer.pane_opened(&surface, &open);
        assert_eq!(fake.timers.borrow().len(), 1);
        close(&open);
        assert_eq!(fake.fire(), 1);
        assert_eq!(fake.redraws.get(), 1);
    }

    #[test]
    fn the_last_close_ends_the_timer_and_the_next_open_starts_it_again() {
        let (timer, fake, surface, open) = rig();
        timer.pane_opened(&surface, &open);
        close(&open);
        assert_eq!(fake.fire(), 0);
        assert_eq!(fake.redraws.get(), 0);
        timer.pane_opened(&surface, &open);
        assert_eq!(fake.fire(), 1);
        assert_eq!(fake.redraws.get(), 1);
    }

    /// Close and reopen inside one interval: the timer never saw zero.
    #[test]
    fn a_reopen_before_the_next_tick_does_not_start_a_second_timer() {
        let (timer, fake, surface, open) = rig();
        timer.pane_opened(&surface, &open);
        close(&open);
        timer.pane_opened(&surface, &open);
        assert_eq!(fake.fire(), 1);
        assert_eq!(fake.redraws.get(), 1);
    }

    /// A pane counted any other way would never be redrawn.
    #[test]
    fn the_open_pane_count_goes_up_only_in_pane_opened() {
        let source = include_str!("pane_host.rs");
        let production = source
            .split("#[cfg(test)]")
            .next()
            .expect("split always yields a first part");
        assert_eq!(production.matches("fetch_add(1").count(), 1);
    }
}
