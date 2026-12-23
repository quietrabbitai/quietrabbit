//! The Linux pane surface: one `gtk::GLArea` over QR's webview, its signal
//! handlers, and the install that builds it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;

#[cfg(debug_assertions)]
use crate::cloud_chat_gpu_pane::diag;
use crate::cloud_chat_gpu_pane::linux::context_menu::show_context_menu;
use crate::cloud_chat_gpu_pane::linux::gl_target::RenderState;
use crate::cloud_chat_gpu_pane::linux::webview_fixes::fix_webview_click_handlers;
use crate::cloud_chat_gpu_pane::pane_host::PaneHost;
use crate::cloud_chat_gpu_pane::platform::{NativeMenu, PaneSurface};
use crate::cloud_chat_gpu_pane::render::LogicalSize;
use crate::cloud_chat_gpu_pane::PaneKey;
use crate::commands::cloud_chat_pane::{PaneEventModifiers, PaneRectFraction};

/// [`PaneSurface`] over the one shared `GLArea`.
struct GtkSurface {
    glarea: gtk::GLArea,
    render_state: Rc<RefCell<Option<RenderState>>>,
}

impl PaneSurface for GtkSurface {
    /// The GLArea's size in physical pixels for
    /// this new pane's initial `PaneRenderHandler` size. `None` if the
    /// GLArea hasn't realized yet (its GL context, and therefore the shared
    /// `RenderState`, doesn't exist until then) -- shouldn't happen in
    /// practice (the main window realizes long before any pane can be
    /// opened), but not assumed.
    fn view_size_for_open(&self) -> Option<LogicalSize> {
        let scale = self.glarea.scale_factor().max(1) as f32;
        // items.id=328: the `LogicalSize` returned here becomes this pane's
        // *initial* `PaneRenderHandler.size`, which feeds CEF's
        // `GetViewRect` directly -- confirmed live that CEF wants the real
        // physical pixel size there (see `sync_pane_sizes`'s own comment for
        // the full finding), not DIP. `allocated_width`/`allocated_height`
        // are GTK *logical* pixels (`connect_render`'s own comment), so
        // scale up to physical here, same as `glarea_size_physical`
        // elsewhere in this file. Self-corrects within this pane's first
        // `sync_pane_sizes` tick regardless (its `last_applied_size` starts
        // `None`), but there's no reason to seed CEF's very first
        // `GetViewRect` with a wrong value on purpose.
        let width = self.glarea.allocated_width().max(1) as f32 * scale;
        let height = self.glarea.allocated_height().max(1) as f32 * scale;
        self.render_state
            .borrow()
            .is_some()
            .then_some(LogicalSize { width, height })
    }

    fn pane_scale(&self) -> f64 {
        crate::cloud_chat_gpu_pane::pane_scale::current_scale(self.glarea.scale_factor())
    }

    /// Requests the next GTK frame draw of the GLArea -- called
    /// from main.rs's GLib timeout, gated on `open_pane_count() > 0`, and
    /// from `set_pane_layout` (commands/cloud_chat_pane.rs) for an immediate
    /// resync the moment the frontend reports new layout fractions, same
    /// intent as the old design's immediate `sync_tx` push. No longer also
    /// rebuilds a GDK input shape (items.id=257 Path A, removed) -- pane
    /// click/mouse routing is IPC-driven now (Path B, see `dispatch`'s
    /// `PaneCommand::MouseClick`/`MouseMove`/`MouseWheel` arms), with
    /// nothing left here for a layout change to resync.
    ///
    /// items.id=257 Failure 2 root cause (2026-08-28): `glarea` is
    /// configured with `set_auto_render(false)` (see its construction
    /// above), which per GtkGLArea's own documented contract means the
    /// `render` signal fires ONLY on an explicit `gtk_gl_area_queue_render()`
    /// call or an actual window resize -- a plain `queue_draw()` just
    /// re-composites whatever was last rendered. This called `queue_draw()`
    /// (`GtkWidget`'s generic, unconditional invalidate) instead, so once
    /// window-resize events stopped, `render` stopped firing permanently,
    /// confirmed live: 0 `connect_render` firings across 2000+ `queue_draw()`
    /// calls and 780+ timer ticks with a pane open, resuming instantly only
    /// for the duration of an interactive resize. `queue_render()` is
    /// `GtkGLArea`'s own API for exactly this -- it marks the previous
    /// render invalid AND queues the draw, guaranteeing `render` fires.
    fn request_redraw(&self) {
        self.glarea.queue_render();
    }

    fn release_pointer_grab(&self) {
        if let Some(seat) = gtk::gdk::Display::default().and_then(|d| d.default_seat()) {
            seat.ungrab();
        }
    }

    fn present_context_menu(&self, menu: NativeMenu) {
        show_context_menu(&self.glarea, menu);
    }

    fn run_on_main_every(&self, interval: Duration, mut tick: Box<dyn FnMut() -> bool>) {
        glib::source::timeout_add_local(interval, move || {
            if tick() {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }

    fn read_clipboard_text(&self, done: Box<dyn FnOnce(Option<String>)>) {
        // GTK's own request: it answers from the main loop, or at once when
        // QR itself owns the clipboard. A blocking read froze the app there
        // (PANE-2), and `wait_for_text` would nest a main loop.
        gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD)
            .request_text(move |_, text| done(text.map(str::to_owned)));
    }

    fn is_command_modifier(&self, modifiers: &PaneEventModifiers) -> bool {
        modifiers.ctrl
    }

    /// items.id=332: no real native/hardware keycode is available here (input
    /// arrives over IPC from a DOM event, not a native GTK/X11 event) --
    /// mirroring the Windows key code is a documented best-effort stand-in,
    /// not a claim this is a real scancode.
    fn native_key_code(&self, windows_key_code: i32) -> i32 {
        windows_key_code
    }
}

/// Creates the `Overlay`/`GLArea` pair `surface::install` composites: the
/// reparented webview becomes the overlay's base child, the `GLArea` is
/// added as a transparent overlay child above it and configured for
/// on-demand (not every-frame-clock-tick) rendering, matching
/// items.id=223's on-demand-cost discipline.
fn build_overlay_and_glarea(webview_widget: gtk::Widget) -> (gtk::Overlay, gtk::GLArea) {
    let overlay = gtk::Overlay::new();
    overlay.add(&webview_widget);

    let glarea = gtk::GLArea::new();
    glarea.set_has_alpha(true);
    glarea.set_hexpand(true);
    glarea.set_vexpand(true);
    // items.id=225 (2026-08-07): the GLArea overlay appeared to swallow all
    // pointer input across the whole window even with overlay pass-through
    // set below. set_can_focus(false) rules out one candidate cause (the
    // GLArea grabbing keyboard/click-to-focus before pass-through routing);
    // kept as it was.
    glarea.set_can_focus(false);
    // Redraw only on an explicit queue_draw() call (from the GLib
    // timeout below, gated on open_pane_count > 0) -- not on every GTK
    // frame-clock tick regardless of whether any pane is open. Matches
    // items.id=223's on-demand-cost discipline: a user who never opens
    // Cloud Chat should not pay for a continuously re-rendering GLArea.
    glarea.set_auto_render(false);

    overlay.add_overlay(&glarea);
    // Input forwarding into CEF does not exist yet at any layer (a real,
    // pre-existing gap -- see cloud_chat_gpu_pane/mod.rs docs) -- until it does,
    // mouse/keyboard events must keep reaching the webview underneath,
    // not be swallowed by an overlay child that can't yet do anything
    // with them.
    overlay.set_overlay_pass_through(&glarea, true);

    (overlay, glarea)
}

/// Body of the GLArea's `realize` signal handler, wired up in
/// `surface::install`. Runs once per GLArea realization: activates the
/// GL context, re-applies the private-event-window input-shape fix GTK
/// forces a realize to redo, and builds the one shared `RenderState`/
/// `glow::Context` from the process's `GlProcLoader`.
fn handle_glarea_realize(
    area: &gtk::GLArea,
    render_state: &Rc<RefCell<Option<RenderState>>>,
    gl_context: &Rc<RefCell<Option<glow::Context>>>,
) {
    area.make_current();
    if let Some(err) = area.error() {
        disable_cloud_chat(area, &format!("GLArea realize error: {err}"));
        return;
    }
    // ROOT CAUSE FOUND (items.id=227, 2026-08-08, confirmed against
    // GTK 3.24's actual C source, not just black-box testing):
    // items.id=225's reassertion below (window.set_pass_through)
    // was never wrong, it was just aimed at the wrong window.
    // GtkGLArea sets has_window=FALSE (gtk_gl_area_init) -- for a
    // no-window widget, area.window() resolves to its
    // *parent_window*, which GtkOverlay explicitly points at a
    // dedicated per-overlay-child GdkWindow it creates for us
    // (gtk_overlay_create_child_window) and *already* pass-throughs
    // correctly on our behalf (that's what
    // overlay.set_overlay_pass_through() actually does under the
    // hood). Confirmed via live click capture: both pass-through
    // calls report is_pass_through=true and are telling the
    // truth -- for that window. But gtk_gl_area_realize() (see
    // gtk/gtkglarea.c upstream) *unconditionally* creates a
    // second, private GDK_INPUT_ONLY window of its own
    // (priv->event_window, sized to the widget's own allocation,
    // parented one level *inside* the window pass-through was set
    // on) specifically to catch input for this has_window=FALSE
    // widget -- gtk_widget_register_window() ties it back to the
    // GLArea widget for signal dispatch, which is exactly why
    // GLArea's own button-press-event fired on every real click
    // during this investigation (confirmed via a now-removed
    // temporary widget-level trace) while the webview's never
    // did. This private window has no public accessor
    // anywhere in GTK3's API (gtk_gl_area_*, gtk_overlay_*, no
    // getter) and pass-through is a per-window flag, not
    // inherited by descendants -- so nothing reachable from
    // application code had ever touched it; it silently keeps
    // its GTK default of FALSE regardless of what we do to its
    // parent. Real fix: find it anyway via the one public GDK
    // API that can see it (gdk_window_get_children() on the
    // window pass-through already worked on) and set
    // pass-through on it directly. (items.id=257 Path A,
    // 2026-08-22, refines this further: instead of a blanket
    // pass-through -- which would make glarea and its panes
    // unable to receive input at all -- event_window's GDK
    // input SHAPE is restricted below to just the open panes'
    // rects, rebuilt as panes open/close/resize; see the
    // click/mouse-forwarding section doc above
    // `build_pane_hit_widget`.) gtk_gl_area_realize()
    // (upstream) only ever creates the one INPUT_ONLY child,
    // so today that means exactly one match -- but the code
    // below verifies that rather than assuming it (external
    // review, 2026-08-09): collect every INPUT_ONLY child and
    // match on the count, so a future GTK version creating
    // more than one can't get silently mis-handled the same
    // way the original wry ancestry assumption that started
    // this whole item was -- an unverified "there's only one
    // of these" is exactly the class of bug items.id=227 has
    // been chasing all along.
    //
    // connect_realize only fires once per realization, so this
    // fix only re-applies if GTK ever fires realize again.
    // Confirmed directly (not just asserted) that this app's
    // lifecycle never does that in practice: install() itself
    // only ever runs once, gated on tauri::RunEvent::Ready
    // (fires once per app lifetime -- see main.rs's app.run()
    // closure, the only call site), and nothing else in this
    // codebase hides, removes, or reparents the GLArea
    // afterward. GTK3 doesn't unrealize child widgets on
    // iconify/minimize either -- only on actual removal from a
    // realized parent, which never happens here post-install.
    //
    // Walked through what WOULD happen if a second realize
    // ever did occur, rather than just trusting "it's inside
    // connect_realize so it must be fine": gtk_gl_area_realize
    // (the class handler, runs before this closure on every
    // firing -- see GTK_WIDGET_CLASS(...)->realize(widget) at
    // the top of gtk_gl_area_realize upstream) unconditionally
    // creates a brand new priv->event_window every time it
    // runs, unrealize destroys the old one first. Nothing in
    // this closure caches the old event_window across calls --
    // `window.children()` below is a live GDK query issued
    // fresh every time this closure fires, so on a
    // hypothetical second realize it would enumerate whatever
    // INPUT_ONLY children exist at that moment (the new
    // event_window, not a stale reference to the destroyed
    // one) and correctly pass-through it again. area.window()
    // itself (the Overlay's own per-child window, not GLArea's
    // private one) is also queried fresh each call, not read
    // from a captured variable -- so even in the unlikely case
    // the Overlay recreated that window too, this would still
    // resolve correctly. This fix is structurally correct for
    // a second realize even though one never actually happens.
    if let Some(window) = area.window() {
        window.set_pass_through(true);
        let input_only_children: Vec<gtk::gdk::Window> = window
            .children()
            .into_iter()
            .filter(|child| child.is_input_only())
            .collect();
        match input_only_children.as_slice() {
            [event_window] => {
                // pass_through(false) (GTK's own default -- set
                // explicitly rather than left implicit, matching
                // this codebase's defensive style elsewhere) is
                // moot in practice now: this input shape is set
                // empty here once and never rebuilt afterward
                // (items.id=257 Path B -- pane click routing no
                // longer goes through GDK at all, see the "Pane
                // content click/mouse forwarding" section doc
                // above), so there is no non-empty shape for
                // pass-through to ever apply to. Kept explicit,
                // and kept as exactly this one confirmed-safe
                // `input_shape_combine_region` call (this
                // session's own `gdb` work confirmed an EMPTY
                // region here does not freeze Wayland pointer
                // input; only a non-empty one did) rather than
                // removed, since a permanently-empty shape is the
                // smallest change that provably avoids the freeze.
                event_window.set_pass_through(false);
                event_window.input_shape_combine_region(&gtk::cairo::Region::create(), 0, 0);
                log::info!(
                    "cloud_chat_gpu_pane::pane_host: GLArea private event_window \
                     found, input shape set permanently empty (items.id=257 \
                     Path B -- glarea is a pure compositor now, pane click \
                     routing goes through the frontend's DOM hit-layer \
                     instead), is_pass_through={} \
                     (parent GdkWindow is_pass_through={})",
                    event_window.is_pass_through(),
                    window.is_pass_through(),
                );
            }
            [] => log::warn!(
                "cloud_chat_gpu_pane::pane_host: GLArea's parent_window has no \
                 INPUT_ONLY child at realize -- expected \
                 priv->event_window (see gtk_gl_area_realize upstream) \
                 was not found. Harmless to pane click/mouse forwarding \
                 (items.id=257 Path B routes that through the frontend's \
                 DOM hit-layer, not this window) -- logged in case a \
                 future GTK version's changed behavior here matters for \
                 some other reason."
            ),
            multiple => log::error!(
                "cloud_chat_gpu_pane::pane_host: GLArea's parent_window has \
                 {} INPUT_ONLY children at realize -- expected exactly \
                 one (priv->event_window). Refusing to guess which one \
                 is the real one; none had their input shape reset to \
                 empty. This means GTK's own gtk_gl_area_realize() \
                 behavior has changed from what items.id=227 verified \
                 against (GTK 3.24) -- investigate. Does not affect pane \
                 click/mouse forwarding (items.id=257 Path B routes that \
                 through the frontend's DOM hit-layer, not this window).",
                multiple.len()
            ),
        }
    } else {
        log::warn!(
            "cloud_chat_gpu_pane::pane_host: GLArea has no GdkWindow at realize -- \
             cannot reassert pass_through"
        );
    }
    let width = area.allocated_width().max(1) as u32;
    let height = area.allocated_height().max(1) as u32;
    // items.id=1026 (PANE-1): this runs in a GTK signal handler, where an
    // unwinding panic aborts the process, so an error or a panic from the GPU
    // setup turns Cloud Chat off and leaves the app running.
    let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Both consumers below cache pointers from the process's one loader,
        // which is never dropped (`GlProcLoader`'s own doc, items.id=1021).
        let loader = crate::cloud_chat_gpu_pane::gl_loader::GlProcLoader::shared()?;
        let state = pollster::block_on(RenderState::new(loader.loader_fn(), (width, height)))?;
        let gl = unsafe { glow::Context::from_loader_function(loader.loader_fn()) };
        Ok::<_, String>((state, gl))
    }));
    match built {
        Ok(Ok((state, gl))) => {
            *render_state.borrow_mut() = Some(state);
            *gl_context.borrow_mut() = Some(gl);
            log::info!("cloud_chat_gpu_pane::pane_host: shared RenderState constructed from GTK's external GL context ({width}x{height})");
        }
        Ok(Err(reason)) => disable_cloud_chat(area, &reason),
        Err(_) => disable_cloud_chat(area, "the GPU setup panicked"),
    }
}

/// Pane opens are refused from here on (`bootstrap::ensure_cef_available`),
/// and the `GLArea` is taken off the window so it cannot cover QR's own UI.
fn disable_cloud_chat(area: &gtk::GLArea, reason: &str) {
    log::error!("cloud_chat_gpu_pane::pane_host: Cloud Chat is unavailable: {reason}");
    crate::cloud_chat_gpu_pane::bootstrap::mark_pane_host_skipped();
    area.set_no_show_all(true);
    let area = area.clone();
    // Not from inside its own realize handler.
    glib::idle_add_local_once(move || area.hide());
}

/// Body of the GLArea's `resize` signal handler: resizes the shared
/// `RenderState`'s target, then the panes.
fn handle_glarea_resize(
    width: i32,
    height: i32,
    render_state: &Rc<RefCell<Option<RenderState>>>,
    host: &PaneHost,
) {
    let (width, height) = (width.max(1) as u32, height.max(1) as u32);
    if let Some(rs) = render_state.borrow_mut().as_mut() {
        rs.resize((width, height));
    }
    host.resize((width, height));
}

/// CRITICAL (confirmed this session): must be called before any wgpu
/// device/queue call this render tick. wgpu-hal's own internal calls
/// silently rebind `GL_DRAW_FRAMEBUFFER` to their own scratch target --
/// GTK's own compositing would read from the wrong framebuffer once the
/// `render` signal handler returns otherwise. `render_and_present`
/// explicitly rebinds what this captures, after every wgpu call it makes.
fn capture_draw_framebuffer(gl_context: &Rc<RefCell<Option<glow::Context>>>) -> Option<i32> {
    use glow::HasContext as _;
    gl_context
        .borrow()
        .as_ref()
        .map(|gl| unsafe { gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) })
}

/// Takes the popup layout, calls `RenderState::render`, then rebinds
/// `GL_DRAW_FRAMEBUFFER` to what `capture_draw_framebuffer` captured and
/// resets scissor/viewport. Kept as one function, not split further, so
/// "capture before any wgpu call, rebind immediately after render" can't
/// be separated across a function boundary by a future edit inserting
/// something in between.
fn render_and_present(
    render_state: &Rc<RefCell<Option<RenderState>>>,
    gl_context: &Rc<RefCell<Option<glow::Context>>>,
    host: &PaneHost,
    layout: &HashMap<PaneKey, PaneRectFraction>,
    captured_fbo: Option<i32>,
) {
    use glow::HasContext as _;

    if let Some(rs) = render_state.borrow_mut().as_mut() {
        let popup_layout = host.popup_layout();
        rs.render(layout, &popup_layout, captured_fbo.map(|fbo| fbo as u32));
    }

    if let (Some(gl), Some(fbo)) = (gl_context.borrow().as_ref(), captured_fbo) {
        let framebuffer = std::num::NonZeroU32::new(fbo as u32).map(glow::NativeFramebuffer);
        unsafe {
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, framebuffer);
            // items.id=257: wgpu's render pass leaves SCISSOR_TEST
            // enabled and the viewport clamped to whichever pane was
            // drawn last -- reset both so nothing else sharing this GL
            // context (GTK's own subsequent presentation, any other
            // widget drawing through it) inherits a stale scissor/
            // viewport rect.
            gl.disable(glow::SCISSOR_TEST);
            if let Some(rs) = render_state.borrow().as_ref() {
                let (w, h) = rs.size();
                gl.viewport(0, 0, w as i32, h as i32);
            }
        }
    }
}

/// Reparents Tauri's own webview widget into a `gtk::Overlay` and adds
/// the shared `GLArea` as a transparent overlay child above it, then
/// wires the GLArea's `realize`/`resize`/`render` signals. Must run on
/// the main thread, after the Tauri window has been built (needs
/// `WebviewWindow::gtk_window()`/`default_vbox()`, both real APIs but
/// only valid once the window exists).
///
/// The riskiest step in this whole rewrite: reparenting wry's
/// already-constructed webview widget (not a bespoke throwaway GTK app,
/// which is what this session's own spike validated) into a new
/// `gtk::Overlay` inside the real Tauri app. wry may hold invariants
/// tied to the widget's original parent that this doesn't currently
/// know about -- flagged explicitly, not glossed over, per this
/// project's own review-before-trusting-a-first-attempt discipline.
/// Manual verification (see the harness) must confirm the webview is
/// still fully interactive after this, not just that it still paints.
///
/// items.id=1010: `None`, with the webview left where it was, if wry's
/// click handlers could not be removed.
pub(crate) fn install(
    window: &tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
) -> Option<PaneHost> {
    let vbox = window
        .default_vbox()
        .expect("cloud_chat_gpu_pane::pane_host: could not get main window's default_vbox");

    let webview_widget = vbox.children().into_iter().next().expect(
        "cloud_chat_gpu_pane::pane_host: main window's default_vbox has no child to overlay",
    );
    // Before the move: the handlers are only dangerous once it has moved.
    if !fix_webview_click_handlers(&webview_widget) {
        log::error!(
            "cloud_chat_gpu_pane::pane_host: not installed -- Cloud Chat is unavailable \
             this run"
        );
        return None;
    }
    vbox.remove(&webview_widget);

    let (overlay, glarea) = build_overlay_and_glarea(webview_widget.clone());

    // ROOT CAUSE FOUND (items.id=225, 2026-08-07): every signal handler
    // below (`connect_realize`/`connect_resize`/`connect_render`) was
    // previously connected AFTER `vbox.add(&overlay); overlay.show_all();`
    // -- confirmed via diagnostic logging that `overlay.show_all()`
    // itself synchronously realizes the whole subtree (GtkOverlay/
    // GtkGLArea/the reparented webview all report realized=true
    // immediately after it returns). GTK does not replay a signal for
    // handlers connected after it already fired, so `connect_realize`'s
    // body -- the ONLY place `RenderState`/`gl_context` ever get
    // constructed -- has never once executed in the live app (confirmed:
    // its own log lines never appeared in any run). All signal
    // connections now happen BEFORE `show_all()`, matching ordinary GTK
    // usage (connect signals, then show).
    let render_state: Rc<RefCell<Option<RenderState>>> = Rc::new(RefCell::new(None));
    // Separate from RenderState's own internal glow::Context (built
    // inside wgpu_hal::gles::Adapter::new_external, never exposed back
    // out) -- this one is only for the raw GL_DRAW_FRAMEBUFFER_BINDING
    // capture/rebind calls single-window compositing needs outside
    // wgpu's own abstraction (see the `render` handler below and
    // gl_loader.rs's module doc).
    let gl_context: Rc<RefCell<Option<glow::Context>>> = Rc::new(RefCell::new(None));
    let host = PaneHost::new(
        Rc::new(GtkSurface {
            glarea: glarea.clone(),
            render_state: render_state.clone(),
        }),
        app_handle,
    );
    {
        let render_state = render_state.clone();
        let gl_context = gl_context.clone();
        glarea.connect_realize(move |area| {
            handle_glarea_realize(area, &render_state, &gl_context);
        });
    }

    {
        let render_state = render_state.clone();
        let host = host.clone();
        glarea.connect_resize(move |_area, width, height| {
            handle_glarea_resize(width, height, &render_state, &host);
        });
    }

    {
        let render_state = render_state.clone();
        let gl_context = gl_context.clone();
        let host = host.clone();
        glarea.connect_render(move |area, _gtk_gl_context| {
            // CRITICAL (confirmed this session): capture GTK's real
            // bound draw framebuffer BEFORE any wgpu device/queue call
            // -- see `capture_draw_framebuffer`'s own doc. Explicitly
            // rebound in `render_and_present` below, after every wgpu
            // call this frame.
            let captured_fbo = capture_draw_framebuffer(&gl_context);

            let layout = host.layout();
            let glarea_size = (
                area.allocated_width().max(1) as u32,
                area.allocated_height().max(1) as u32,
            );
            // `allocated_width`/`allocated_height` are GTK *logical*
            // pixels; `sync_pane_sizes`/`sync_popup_sizes` (and CEF's
            // `was_resized()`/browser_size contract generally) expect
            // *physical* GL framebuffer pixels, same as `connect_resize`
            // passes them -- scale up before using for anything
            // CEF-facing.
            let scale_u32 = area.scale_factor().max(1) as u32;
            let glarea_size_physical = (glarea_size.0 * scale_u32, glarea_size.1 * scale_u32);

            // items.id=1006: debug-only, opt-in diagnostics.
            #[cfg(debug_assertions)]
            diag::scale_inputs(
                area.scale_factor(),
                gtk::Settings::default().map(|s| s.gtk_xft_dpi()),
                crate::cloud_chat_gpu_pane::pane_scale::current_scale(area.scale_factor()),
            );

            host.tick(&layout, glarea_size, glarea_size_physical);
            host.pump_begin_frames();
            render_and_present(&render_state, &gl_context, &host, &layout, captured_fbo);

            glib::Propagation::Stop
        });
    }

    // Realize/map/show happens LAST, now that every signal handler
    // above is already connected -- see the ROOT CAUSE FOUND comment
    // near this function's start.
    vbox.add(&overlay);
    overlay.show_all();
    log::info!(
        "cloud_chat_gpu_pane::pane_host: post-show_all state -- overlay(realized={}, mapped={}, visible={}) glarea(realized={}, mapped={}, visible={}) webview(realized={}, mapped={}, visible={})",
        overlay.is_realized(), overlay.is_mapped(), overlay.get_visible(),
        glarea.is_realized(), glarea.is_mapped(), glarea.get_visible(),
        webview_widget.is_realized(), webview_widget.is_mapped(), webview_widget.get_visible(),
    );

    Some(host)
}
