//! Cloud Chat external session embedding -- CEF off-screen rendering.
//!
//! Traces to: items.id=3 (Frontend SPA build), States 4-5 (split screen /
//! pane compaction) in 03_ProjectDocs/Specifications/TIER3_ACCESS_MODEL.md.
//! Mechanism decided by decisions.id=699 (Option 3b, CEF OSR) after the
//! research track documented in full in
//! Working/ADR_TIER3_EXTERNAL_SESSION_MODEL_20260730.md.
//!
//! # Phase A scope (this module, as of 2026-08-01)
//! Get a single CEF OSR pane rendering and coexisting correctly alongside
//! the Tauri app window. No compaction, no multi-pane, no popups, no IPC
//! command surface yet -- those are later phases (B/C) per the plan agreed
//! with Jason this session. Phase A's own exit criteria (agreed before any
//! code was written):
//!   - Application starts without deadlock.
//!   - Tauri/React UI remains responsive.
//!   - One CEF pane renders continuously.
//!   - Keyboard/mouse input reaches the pane.
//!   - Tauri UI remains interactive while the pane is active.
//!   - Cookie-jar isolation and persistence reconfirmed via the same
//!     independent SQLite ground-truth method items.id=195 used -- not
//!     just CEF's own API self-report.
//!   - No crashes across repeated move/resize of the Tauri window.
//!   - Message pump continues servicing both CEF and Tauri without one
//!     starving the other, checked over a sustained run (minutes, not
//!     seconds).
//!
//! # Architecture (decided 2026-08-01, see handoff for full writeup)
//! Two questions were resolved before any code was written here:
//!
//! 1. **Process/thread model**: CEF and Tauri's underlying GUI toolkit
//!    (GTK/Cocoa/Win32) both require their own work to happen on the OS
//!    main thread. This is satisfied by interleaving both into ONE shared
//!    main-thread loop, not by each owning a separate loop or process.
//!    CEF's `external_message_pump` + `on_schedule_message_pump_work()`
//!    (reused from the proven spike pattern, items.id=200) is interleaved
//!    into Tauri's own `RunEvent::MainEventsCleared`. This assumption is
//!    NOT yet verified inside an actual Tauri process -- Phase A is where
//!    that gets tested, not assumed from primary-source docs alone.
//!
//! 2. **Windowing/compositing**: no supported path was identified for
//!    compositing CEF's OSR output directly into Tauri's own webview
//!    surface (wry/Tauri expose no hook for injecting arbitrary GPU
//!    content into the system webview's compositor surface). Native
//!    OS-level child-window reparenting is unavailable on Wayland (the
//!    project's primary dev/test platform) in both `winit`
//!    (`with_parent_window` docs: "Wayland: Unsupported") and CEF's own
//!    windowed mode (chromiumembedded/cef#2804, an unshipped, years-old
//!    embedding proposal). Windows/X11 reparenting gives positional
//!    confinement only, not auto-sync on move/resize. macOS's native
//!    `NSWindow addChildWindow:` gives genuine OS-driven auto-sync, but
//!    `winit` does not expose it (open request since 2017, issue #220).
//!
//!    Decision (2026-08-01, SUPERSEDED 2026-08-07, see below): build ONE
//!    manually-synced separate window architecture across all platforms,
//!    rather than forking into a "good path" for some platforms and a
//!    workaround for others -- because except for macOS, no platform
//!    actually gets a free ride from native reparenting (Windows/X11 still
//!    need the same manual sync logic to avoid lag). Native macOS
//!    `addChildWindow:` is a tracked future optimization opportunity, not
//!    an architectural dependency of that phase.
//!
//! # Real positioning fix, Linux (2026-08-07) -- supersedes the "separate
//! # window" half of the decision above
//! The separate-window design's `window.set_outer_position()`/
//! `request_inner_size()` sync depended on
//! `tauri::Window::inner_position()`/`inner_size()` to locate the main
//! window on screen -- confirmed broken on Wayland by manual verification
//! (pinned, wrong `x=0,y=0` plus an oversized rect on this dev machine's
//! KDE/Wayland session, consistent with the real upstream issues
//! tauri-apps/tauri#12411 and tauri-apps/tao#566). A same-night spike
//! proved the real fix: wgpu can present into a `gtk::GLArea` overlaid on
//! Tauri's own webview, in Tauri's own window, via wgpu-hal's
//! external-GL-context interop (`wgpu_hal::gles::Adapter::new_external`) --
//! confirmed with matched `glReadPixels` values across 19 frames and direct
//! visual confirmation of a wgpu-rendered pane composited over a real
//! webview. See `pane_host.rs`'s own module doc for the full architecture
//! and what it replaces.
//!
//! **This reverses the "one architecture across all platforms" policy
//! above, for Linux specifically.** `gtk::GLArea` has no equivalent on
//! Windows (WebView2/HWND) or macOS (WKWebView/NSWindow) -- consistent with
//! every other result in this track being Linux-only (isolation, native
//! Wayland, NVIDIA/GBM, popup delegation), this fix ships for Linux now;
//! Windows/macOS need their own equivalent single-window host mechanism,
//! not designed here.
//!
//! `winit` is dropped from this module entirely as a consequence (see
//! `pane_host.rs`) -- CEF's panes were always off-screen-rendered, so the
//! per-pane `winit::Window` this decision originally required only ever
//! existed to give wgpu a presentation surface and a window to
//! position-sync; neither is needed once wgpu presents into GTK's own
//! framebuffer instead.
//!
//! # Known limitations carried forward, not solved this phase
//! - **RESOLVED on Linux (2026-08-07):** sync lag on rapid resize -- no
//!   longer a *separate OS window* being resized (there isn't one), just
//!   ordinary GTK widget layout.
//! - macOS/Windows: this fix is Linux-only (see above) -- both platforms
//!   still need their own single-window host mechanism designed, not just
//!   the old manual-sync behavior this phase originally left them with.
//! - Popups/dropdowns, IME: still out of scope, unchanged.
//! - Mouse/keyboard/focus input forwarding into CEF (items.id=257):
//!   click/mouse forwarding redesigned twice. Path A (2026-08-22, first
//!   cut) followed the sibling-overlay-widget approach's confirmed-blocked
//!   finding (see the KNOWN BLOCKER doc on `build_pane_hit_widget` in linux/hit_widget.rs,
//!   kept in place, unused, as a preserved investigation artifact -- not
//!   deleted) by having `glarea` itself claim pointer events, hit-tested
//!   against `pane_pixel_rect`, with chrome-area clicks kept out of its
//!   reach via a GDK input-shape restriction on its own private
//!   `event_window`. That input shape was confirmed this session, via live
//!   `gdb`, to freeze the whole client's Wayland pointer input the moment
//!   it became non-empty -- `event_window` is a non-native, client-side-only
//!   child `GdkWindow` under GTK3's CSW model, and Wayland's backend never
//!   gives non-native child windows a real compositor surface to route
//!   input through. Path A is fully removed as a result (its failure mode
//!   is documented in items.id=257's own tracking record and this file's
//!   git history, so no dead code was kept for it, unlike the still-open
//!   `build_pane_hit_widget` artifact above).
//!
//!   Path B (2026-08-22, current) moves hit-testing into the frontend's own
//!   DOM instead: one invisible, precisely-positioned `<div>` per open pane,
//!   kept in sync with the exact same geometry `set_pane_layout` already
//!   reports (see `paneLayout.ts`), receiving real native pointer events the
//!   browser's own hit-testing scopes correctly -- no GDK involvement at
//!   all. Those events are forwarded over
//!   `forward_pane_mouse_click`/`forward_pane_mouse_move`/
//!   `forward_pane_mouse_wheel` (commands/cloud_chat_pane.rs) to
//!   `PaneHost::dispatch`, which forwards to CEF via the same
//!   `send_mouse_click_event`/`send_mouse_move_event`/`send_mouse_wheel_event`
//!   accessors Path A used. `glarea` itself is a pure compositor now -- it
//!   claims no pointer events of any kind. Keyboard forwarding remains out
//!   of scope (click/mouse only); `PaneManager::focused_pane` is updated on
//!   every mouse press so that scope boundary is a small addition, not a
//!   redesign, when it's eventually picked up. Implemented but **not yet
//!   manually verified against a real running app** -- pending a manual
//!   test pass (real login, seeded provider, click/drag/scroll inside an
//!   open pane) on a live Wayland session.
//! - Windows/macOS: entirely untested by any prior spike in this track:
//!   every proven result (isolation, Wayland, NVIDIA/GBM, single-window
//!   compositing) is Linux-only.
//!
//! # Platform boundary (items.id=941, decisions.id=960 point 1)
//! `pane_host`, `render` and `platform` are the shared half; `linux/` is the
//! only `platform::PaneSurface` implementer. `platform`'s module doc says what
//! a host supplies outside the trait. tests/pane_boundary_gate.rs keeps GTK
//! and GL names out of the shared files. The shared half is still compiled
//! only on Linux until a second host exists.

pub mod bootstrap;
#[cfg(target_os = "linux")]
mod cache_gate;
mod chromium_privacy;
mod command_line;
// Only the Linux host calls into these two.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[cfg(debug_assertions)]
mod diag;
// items.id=1076: what kind of box has the focus in a pane's page.
#[cfg(target_os = "linux")]
pub mod field_kind;
#[cfg(target_os = "linux")]
pub mod gl_loader;
#[cfg(target_os = "linux")]
pub mod key_input;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::keycodes;
#[cfg(target_os = "linux")]
pub mod live_browsers;
#[cfg(target_os = "linux")]
pub mod mailbox;
pub mod nav_hosts;
// Registered by bootstrap.rs on every platform; qr-cef-helper includes it too.
pub mod page_field;
mod pane_command;
#[cfg(target_os = "linux")]
pub mod pane_host;
#[cfg(target_os = "linux")]
mod platform;
// items.id=706: SCAFFOLDING, must not ship in R1 (see the file).
#[cfg(not(target_os = "linux"))]
#[path = "pane_host_stub.rs"]
pub mod pane_host;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod pane_scale;
#[cfg(target_os = "linux")]
pub mod profile_dir;
#[cfg(target_os = "linux")]
pub mod render;
pub mod sandbox;
pub mod session_hygiene;
#[cfg(target_os = "linux")]
mod signal_removal;
pub mod site_data;
pub mod text_input;

pub use bootstrap::dispatch_cef_subprocess;

/// Identifies one pane across `pane_host`/`render`/CEF `RequestContext`
/// wiring. Deliberately the provider's own `provider_store::Provider::id`
/// (a stable, meaningful string already unique across the selector's cap-of-3
/// distinct providers, decisions.id=681) -- not a positional index (fragile:
/// which pane is "index 1" once a different pane closes?) and not a UUID
/// (adds indirection with no payoff, since providers are already uniquely
/// identified and multi-account was resolved as logout/login-managed, not
/// simultaneous same-provider panes -- decided 2026-08-04, handoff id=148).
pub type PaneKey = String;

/// Locks `m`, recovering the data if a previous holder panicked.
///
/// CEF callbacks are `extern "C"`: a panic unwinding out of one aborts the
/// whole process, so `.lock().unwrap()` on a poisoned mutex there turns one
/// earlier panic into a crash (items.id=646). Every mutex that a CEF callback
/// locks uses this at every site that locks it, callback or not, so the two
/// sides agree. The guarded data (plain maps, sizes, one-shot senders) has no
/// invariant a half-finished critical section can break. The poison flag is
/// cleared after the first recovery, so a later lock does not warn again.
pub(crate) fn lock_recover<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| {
        log::warn!("cloud_chat_gpu_pane: recovered a poisoned mutex");
        m.clear_poison();
        poisoned.into_inner()
    })
}

#[cfg(test)]
mod tests {
    use super::lock_recover;
    use std::sync::{Arc, Mutex};

    #[test]
    fn lock_recover_returns_the_data_of_a_poisoned_mutex() {
        let m = Arc::new(Mutex::new(vec![1, 2, 3]));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let mut g = m2.lock().unwrap();
            g.push(4);
            panic!("poison the mutex while holding the guard");
        })
        .join();
        assert!(m.is_poisoned());

        {
            let mut g = lock_recover(&m);
            assert_eq!(*g, vec![1, 2, 3, 4]);
            g.push(5);
        }
        // The flag is cleared, so a plain lock works again and sees the write.
        assert!(!m.is_poisoned());
        assert_eq!(*m.lock().unwrap(), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn lock_recover_on_a_healthy_mutex_is_a_plain_lock() {
        let m = Mutex::new(7);
        assert_eq!(*lock_recover(&m), 7);
    }
}
