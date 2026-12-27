//! OSR render pipeline: imports CEF's paint output into a wgpu texture and
//! composites every open pane into the one shared target the platform gives
//! it (on Linux, GTK's `GLArea` framebuffer, wrapped by `linux/gl_target.rs`).
//!
//! Adapted from the retained spike's proven pipeline
//! (qr-spike-192/cef-rs/examples/osr/src/{main,webrender}.rs). Phase A
//! (single pane, in-memory CEF context) narrowed this to one static texture
//! slot and no cookie-jar wiring; Phase B (items.id=202 piece 5 / items.id=
//! 223) generalized both -- one texture slot per pane, keyed by
//! `cloud_chat_gpu_pane::PaneKey`, and real per-provider `RequestContext` isolation
//! (see pane_host.rs). items.id=234 (host-owned popup subsystem) added a
//! second, parallel texture slot per pane (`POPUP_TEXTURES`, keyed by the
//! *parent* pane's `PaneKey`) for `window.open()`-style OAuth popups --
//! `<select>` dropdown/same-browser popups remain out of scope (see
//! `PopupRenderHandler`'s own doc for the scope boundary).
//!
//! `RenderState` itself (items.id=202 real positioning fix, 2026-08-07):
//! previously one instance per pane, each owning its own `winit::Window` and
//! `wgpu::Surface`, manually position-synced against the main Tauri window --
//! the code path with the confirmed Wayland positioning bug (see
//! pane_host.rs's module docs). Now a single shared instance for the whole
//! app, constructed once from GTK's own external GL context
//! (`wgpu_hal::gles::Adapter::new_external`) rather than from a
//! `winit::Window`. `render()` draws every open pane's texture from
//! `PANE_TEXTURES` into its own `glViewport`-scoped region of ONE shared
//! framebuffer -- GTK's `GLArea`, not a separate surface per pane -- in a
//! single render pass, using `RenderPass::set_viewport`/`set_scissor_rect`
//! rather than raw GL calls (wgpu normalizes viewport coordinate space --
//! origin top-left -- consistently across backends, matching the
//! top-left-origin fractions `paneLayout.ts` already computes from DOM
//! `getBoundingClientRect()`, so no axis flip is needed).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use cef::*;
// items.id=379: explicit, not just relied on via the glob above -- matches
// this codebase's established practice elsewhere (pane_host.rs's own
// `use cef::{ImplBrowser, ImplBrowserHost, ImplFrame, ...}`) of naming the
// trait a method call actually needs. `RunContextMenuCallback::cont`/
// `cancel` (ImplRunContextMenuCallback) are only ever called from
// pane_host.rs, which imports that trait itself -- this file only clones
// the callback.
use cef::ImplContextMenuParams;
use wgpu::util::DeviceExt;

use crate::cloud_chat_gpu_pane::cache_gate::GatedCache;
use crate::cloud_chat_gpu_pane::field_kind::{self, FieldSurface};
use crate::cloud_chat_gpu_pane::linux::gl_target::{
    capture_accelerated_paint, DupedAcceleratedPaintInfo,
};
use crate::cloud_chat_gpu_pane::live_browsers::BROWSERS;
use crate::cloud_chat_gpu_pane::mailbox::{mailbox, Dispose, MailReceiver, MailSender};
use crate::cloud_chat_gpu_pane::nav_hosts::{
    classify, classify_new_window, log_host, BounceGuard, ExternalLink, HostSet, NavDecision,
    NewWindowDecision, WindowKind,
};
use crate::cloud_chat_gpu_pane::pane_scale::ViewSizeCheck;
use crate::cloud_chat_gpu_pane::{lock_recover, PaneKey};
use crate::commands::cloud_chat_pane::PaneCaretPayload;
use crate::commands::cloud_chat_pane::PaneRectFraction;
use crate::provider_credentials::opener::{SystemOpener, UrlOpener};

/// items.id=334: `on_paint`/`on_accelerated_paint` only ever stashed fresh
/// pixels into `PANE_PENDING_PAINT`/`POPUP_PENDING_PAINT` -- nothing told
/// GTK to actually redraw with them. The only things that ever called
/// `queue_draw()` were pane open/close and the frontend's `set_pane_layout`
/// IPC call, so after a resize CEF re-renders asynchronously in the
/// background but the stale, wrong-size texture stays on screen until some
/// unrelated event happens to force a redraw. Mirrors `set_pane_layout`'s
/// own `app_handle.run_on_main_thread(pane_host::queue_draw)` pattern --
/// `queue_draw()` is main-thread-only (a thread-local lookup) and these
/// paint callbacks run on CEF's own thread, so this marshals across.
fn request_redraw(app_handle: &tauri::AppHandle) {
    if let Err(e) = app_handle.run_on_main_thread(crate::cloud_chat_gpu_pane::pane_host::queue_draw)
    {
        log::warn!("cloud_chat_gpu_pane::render: run_on_main_thread(queue_draw) failed: {e}");
    }
}

/// The platform-neutral half of drawing: the single-textured-quad pipeline,
/// the ingest of CEF's captured paints into textures, and the draw of those
/// textures into a target view the platform host supplies. One device and
/// queue serve every target.
pub(crate) struct Compositor {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    quad: Geometry,
}

impl Compositor {
    /// `surface_format` is the format of every view `draw_into` is given.
    pub(crate) fn new(
        device: wgpu::Device,
        queue: wgpu::Queue,
        surface_format: wgpu::TextureFormat,
    ) -> Self {
        let texture_bind_group_layout = texture_bind_group_layout(&device);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("cloud_chat_gpu_pane cef texture shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("cloud_chat_gpu_pane cef pipeline layout"),
            bind_group_layouts: &[Some(&texture_bind_group_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("cloud_chat_gpu_pane cef render pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[Some(Vertex::layout())],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: Some(wgpu::BlendState {
                        color: wgpu::BlendComponent::OVER,
                        alpha: wgpu::BlendComponent::OVER,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Cw,
                cull_mode: Some(wgpu::Face::Back),
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview_mask: None,
            cache: None,
        });
        let quad = Geometry::new(&device);

        Self {
            device,
            queue,
            pipeline,
            quad,
        }
    }

    pub(crate) fn device(&self) -> &wgpu::Device {
        &self.device
    }

    /// Turns this frame's captured paints into textures. Call once per frame,
    /// however many targets are drawn: it empties the paint mailbox.
    pub(crate) fn ingest_pending(&self) {
        // items.id=312: drain this tick's CEF-thread paint captures into
        // PANE_TEXTURES/POPUP_TEXTURES *before* the render pass below reads
        // them -- this is the only place any of that captured data reaches
        // the device/GL context (see `resolve_bind_group`, `PendingPaint`).
        // A pane/popup with no new frame this tick simply has no entry
        // here, so its previous BindGroup is left untouched and reused --
        // this *is* the dirty tracking, no separate bookkeeping needed.
        //
        // `.drain().collect()` into a `Vec`, not a bare `for .. in
        // MAP.lock().unwrap().drain()`: the latter's `MutexGuard` (a
        // temporary in the for-loop's head expression) lives for the
        // *entire* loop body under Rust's temporary-lifetime-extension
        // rules -- holding PANE_PENDING_PAINT/POPUP_PENDING_PAINT locked
        // across every iteration's `resolve_bind_group` GPU-import work.
        // CEF's UI thread needs that same lock on every single paint to
        // stash the next frame, so a slow import would leave it blocked
        // for the whole drain, not just a moment -- collecting first keeps
        // the lock held only as long as it takes to drain the map.
        let pending_panes = PANE_PENDING_PAINT.take_all();
        for (key, paint) in pending_panes {
            if let Some(resolved) = resolve_bind_group(&self.device, &self.queue, paint) {
                PANE_TEXTURES.lock().unwrap().insert(key, resolved);
            }
        }
        let pending_popups = POPUP_PENDING_PAINT.take_all();
        for (key, paint) in pending_popups {
            if let Some(resolved) = resolve_bind_group(&self.device, &self.queue, paint) {
                POPUP_TEXTURES.lock().unwrap().insert(key, resolved);
            }
        }
    }

    /// Draws every pane in `layout`, then every popup in `popup_layout`, into
    /// `view`, whose pixel size is `size`. The maps hold fractions (0..1) of
    /// that size, measured from the top left. `y_from_bottom` is true for a
    /// target whose viewport counts y from the bottom (GL).
    pub(crate) fn draw_into(
        &self,
        view: &wgpu::TextureView,
        size: (u32, u32),
        layout: &HashMap<PaneKey, PaneRectFraction>,
        popup_layout: &HashMap<PaneKey, PaneRectFraction>,
        y_from_bottom: bool,
    ) {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("cloud_chat_gpu_pane render encoder"),
            });
        {
            let pane_textures = PANE_TEXTURES.lock().unwrap();
            // Alpha-blended (see the pipeline's BlendComponent::OVER,
            // unchanged) over a transparent clear -- outside every pane's
            // own viewport, this frame draws nothing at all, so Tauri's own
            // webview (stacked underneath the GLArea in the same window,
            // see pane_host.rs) shows through untouched. This is the actual
            // single-window coexistence mechanism, not an approximation of
            // it.
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("cloud_chat_gpu_pane render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_vertex_buffer(0, self.quad.vertex_buffer.slice(..));

            for (key, (bind_group, (tex_w, tex_h))) in pane_textures.iter() {
                let Some(frac) = layout.get(key) else {
                    continue;
                };
                let (w, h) = (size.0 as f64, size.1 as f64);
                let x = (frac.x * w).round().clamp(0.0, w) as f32;
                let y = (frac.y * h).round().clamp(0.0, h) as f32;
                let frac_width = (frac.width * w).round().clamp(0.0, w - x as f64) as f32;
                let frac_height = (frac.height * h).round().clamp(0.0, h - y as f64) as f32;
                // items.id=328: size the draw to whichever is smaller, this
                // pane's actual texture or its allotted rect -- never more
                // than the texture's own native size (no upscale-and-blur if
                // CEF's real buffer came out smaller than expected) and never
                // more than the allotted rect (no bleeding into a
                // neighboring pane's row if it came out larger). See
                // `resolve_bind_group`'s own doc for why this can't just be
                // trusted to already match.
                let width = frac_width.min(*tex_w as f32);
                let height = frac_height.min(*tex_h as f32);
                if width <= 0.0 || height <= 0.0 {
                    continue;
                }
                // items.id=329: `y` above is top-down (CSS/DOM convention --
                // matches the fraction PaneHitLayer's hit-div also uses, see
                // paneLayout.ts). glViewport/glScissor measure y from the
                // BOTTOM of the target regardless of framebuffer type
                // (confirmed against wgpu-hal/wgpu-core 30.0.0 source:
                // neither applies any Y-flip for either the
                // default_framebuffer() or ExternalNativeFramebuffer path),
                // so flip here, once, right before the GL calls -- this is
                // what was making the pane render far from its hit-div.
                let target_y = if y_from_bottom {
                    h as f32 - y - height
                } else {
                    y
                };

                pass.set_viewport(x, target_y, width, height, 0.0, 1.0);
                pass.set_scissor_rect(x as u32, target_y as u32, width as u32, height as u32);
                pass.set_bind_group(0, bind_group, &[]);
                pass.draw(0..self.quad.vertex_count, 0..1);
            }

            // items.id=234: open popups, drawn after every pane so they
            // always composite on top of their parent -- same viewport/
            // scissor math, reading POPUP_TEXTURES/popup_layout instead.
            let popup_textures = POPUP_TEXTURES.lock().unwrap();
            for (key, (bind_group, (tex_w, tex_h))) in popup_textures.iter() {
                let Some(frac) = popup_layout.get(key) else {
                    continue;
                };
                let (w, h) = (size.0 as f64, size.1 as f64);
                let x = (frac.x * w).round().clamp(0.0, w) as f32;
                let y = (frac.y * h).round().clamp(0.0, h) as f32;
                let frac_width = (frac.width * w).round().clamp(0.0, w - x as f64) as f32;
                let frac_height = (frac.height * h).round().clamp(0.0, h - y as f64) as f32;
                // items.id=328: same texture-vs-allotted-rect clamp as the
                // pane loop above -- see its own comment.
                let width = frac_width.min(*tex_w as f32);
                let height = frac_height.min(*tex_h as f32);
                if width <= 0.0 || height <= 0.0 {
                    continue;
                }
                // items.id=329: same Y-flip as the pane loop above -- see
                // its comment for why.
                let target_y = if y_from_bottom {
                    h as f32 - y - height
                } else {
                    y
                };

                pass.set_viewport(x, target_y, width, height, 0.0, 1.0);
                pass.set_scissor_rect(x as u32, target_y as u32, width as u32, height as u32);
                pass.set_bind_group(0, bind_group, &[]);
                pass.draw(0..self.quad.vertex_count, 0..1);
            }
        }
        self.queue.submit(std::iter::once(encoder.finish()));
    }
}

fn texture_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("cloud_chat_gpu_pane cef texture bind group layout"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    })
}

// Phase B (items.id=202 piece 5): one texture slot per pane, keyed by
// PaneKey -- the Vec<Option<_>>/HashMap<PaneId, _> multi-instance form
// items.id=195 step 1 already anticipated. Plain HashMap, not IndexMap:
// this is a pure key->value lookup (each pane's own RenderState only ever
// reads its own key), never iterated, so insertion order has no observer.
//
// A plain (not thread_local!) static: on_paint/on_accelerated_paint write
// this from CEF's own UI thread while RenderState::render reads it from the
// main thread (see multi_threaded_message_loop docs in bootstrap.rs). A
// thread_local! here would give each thread its own independent cell, so
// the main thread would never observe CEF's writes -- found during the
// items.id=203 thread-safety audit (2026-08-03).
// items.id=328: value also carries the bind group's underlying texture's
// exact pixel dimensions -- see `resolve_bind_group`'s own doc for why
// `RenderState::render()` needs this alongside the bind group itself.
type PaneTextureEntry = (wgpu::BindGroup, (u32, u32));

static PANE_TEXTURES: LazyLock<Mutex<HashMap<PaneKey, PaneTextureEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Drops a closed pane's texture entry. Must be called as part of that
/// pane's teardown (pane_host.rs), before/alongside dropping its
/// RenderState/wgpu::Device -- leaving a stale entry around risks a future
/// redraw (of some *other* pane, since this pane's own window is gone and
/// can no longer trigger one) finding a BindGroup built from an
/// already-dropped device. Not currently reachable that way (each pane's
/// render() only ever reads its own key), but removing eagerly costs
/// nothing and closes off the failure mode by construction rather than by
/// argument.
fn remove_pane_texture(key: &PaneKey) {
    PANE_TEXTURES.lock().unwrap().remove(key);
}

/// items.id=234: mirrors `PANE_TEXTURES` exactly, but for open OAuth
/// popups -- a separate map, keyed by the *parent* pane's `PaneKey` (one
/// active popup per pane, see `pane_host::PaneManager.popups`'s own doc),
/// not a repurposed key scheme on `PANE_TEXTURES`.
static POPUP_TEXTURES: LazyLock<Mutex<HashMap<PaneKey, PaneTextureEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Mirrors `remove_pane_texture` -- must be called as part of a popup's own
/// teardown (`pane_host.rs`'s `force_close_popup`).
fn remove_popup_texture(key: &PaneKey) {
    POPUP_TEXTURES.lock().unwrap().remove(key);
}

// ---------------------------------------------------------------------------
// items.id=312: CEF-thread paint mailbox
// ---------------------------------------------------------------------------
//
// CEF's UI thread (on_accelerated_paint/on_paint, both Pane and Popup
// variants) used to call directly into the shared wgpu::Device/GL context
// to build each frame's BindGroup -- the confirmed source of items.id=312's
// crash (see the GL-context single-thread-ownership guard above). Those
// callbacks now do CPU-only capture (dup the accelerated path's dmabuf
// fds, memcpy the software path's pixel buffer) and stash it here; only
// `RenderState::render()`, on the main/GTK thread, ever turns a capture
// into a `BindGroup`.
//
// Latest-value-wins, not a queue: CEF always delivers a complete current
// frame, never a delta, so an undrained previous entry is simply stale and
// safe to overwrite -- the same assumption PANE_TEXTURES/POPUP_TEXTURES
// already make.
enum PendingPaint {
    Software {
        pixels: Vec<u8>,
        width: u32,
        height: u32,
    },
    Accelerated {
        info: DupedAcceleratedPaintInfo,
    },
}

/// Turns a captured `PendingPaint` into a `BindGroup` plus the exact pixel
/// dimensions of the texture it wraps -- the only place any of this data
/// touches `device`/`queue` (the GL context), always called from
/// `RenderState::render()` on the main/GTK thread. Consumes `paint` by value
/// so `PendingPaint::Accelerated`'s dup'd fds are always closed (via `Drop`)
/// once this returns, whether the import succeeded or not.
///
/// items.id=328: the returned size is CEF's own actual render-buffer
/// dimensions, not anything recomputed from `PaneRectFraction`/GLArea size --
/// `RenderState::render()`'s draw loops use it to size the destination
/// viewport/scissor to match this texture exactly, rather than trusting that
/// CEF's DIP-quantized buffer size round-trips back to the same physical
/// pixel count our own layout math independently arrived at (it doesn't
/// always -- see this item's own investigation notes on `view_rect`/
/// `sync_pane_sizes`). Guarantees 1:1 sampling regardless of that rounding,
/// rather than trying to make the two sides agree by construction.
fn resolve_bind_group(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    paint: PendingPaint,
) -> Option<PaneTextureEntry> {
    match paint {
        PendingPaint::Software {
            pixels,
            width,
            height,
        } => {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("cloud_chat_gpu_pane cef paint texture (software path)"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * width),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            Some((build_bind_group(device, &texture), (width, height)))
        }
        PendingPaint::Accelerated { info } => {
            use cef::osr_texture_import::shared_texture_handle::SharedTextureHandle;
            let shared_handle = SharedTextureHandle::new(&info.info);
            // SAFETY (items.id=872; crate files unchanged in cef 158, items.id=1049):
            // the cef crate's `import_texture`
            // is unsafe and requires the import to run inside the originating
            // `on_accelerated_paint` callback, while CEF's source frame is
            // still valid, with a device/queue on the same GPU as CEF. This
            // call breaks that contract: the import runs later, on the GTK
            // thread, from dup'd fds (see `capture_accelerated_paint`). It is
            // sound to ship only because the path is unreachable on Linux:
            // `shared_texture_enabled` is false for panes and popups
            // (items.id=257), so CEF never calls `on_accelerated_paint`.
            // items.id=721 and items.id=868 must redesign this import (inside
            // the callback) before the accelerated path is enabled on any OS
            // (decisions.id=933 leads with the GPU path on macOS).
            match unsafe { shared_handle.import_texture(device, queue) } {
                Ok(texture) => {
                    let size = (texture.width(), texture.height());
                    Some((build_bind_group(device, &texture), size))
                }
                Err(e) => {
                    log::warn!(
                        "cloud_chat_gpu_pane::render: items.id=312: failed to import shared texture: {e:?}"
                    );
                    None
                }
            }
            // `info` drops here regardless of which branch was taken above
            // -- closes the dup'd fds, see `DupedAcceleratedPaintInfo`'s
            // `Drop` impl.
        }
    }
}

/// Mirrors `PANE_TEXTURES`'s own doc: a plain (not `thread_local!`) static
/// so CEF's UI thread (writer) and the main/GTK thread (reader, via
/// `RenderState::render()`) observe the same map.
///
/// Gated (cache_gate): a paint from a pane already closed is dropped.
static PANE_PENDING_PAINT: LazyLock<GatedCache<PendingPaint>> = LazyLock::new(GatedCache::new);

/// items.id=369: the OS clipboard has no route into a windowless/OSR CEF
/// pane on Wayland -- `wl_data_device.set_selection` requires the serial of
/// a real input event delivered to a focused `wl_surface`, which this pane
/// structurally never has (see this item's own research writeup). This
/// caches each pane's current in-page text selection, fed by CEF's
/// `on_text_selection_changed` (below) purely as a side channel independent
/// of the platform clipboard -- `pane_host.rs`'s `KeyEvent` dispatch reads
/// this on Ctrl+C/Ctrl+X and writes it to the OS clipboard itself via
/// QR's own already-working native clipboard path (a real, focused GTK/
/// Tauri surface, unlike the pane). Same plain-static/writer-thread-vs-
/// reader-thread shape as `PANE_PENDING_PAINT` above.
///
/// Gated (cache_gate): a selection reported by a pane already closed is
/// dropped, so it cannot be copied from the next pane under the same key.
static PANE_SELECTED_TEXT: LazyLock<GatedCache<String>> = LazyLock::new(GatedCache::new);

/// Read by `pane_host.rs`'s `KeyEvent` dispatch on Ctrl+C/Ctrl+X.
pub fn pane_selected_text(key: &PaneKey) -> Option<String> {
    PANE_SELECTED_TEXT.get(key)
}

/// items.id=379: mirrors `PANE_SELECTED_TEXT` exactly, but for an open
/// popup's own in-page selection -- keyed by the *parent* pane's `PaneKey`,
/// same convention as `POPUP_TEXTURES`. Needed so the context menu's Copy/
/// Cut items can write a popup's selection to the OS clipboard the same
/// (Wayland-safe) way a pane's own selection already does -- see
/// `PaneContextMenuHandler`'s own doc for why CEF's internal clipboard
/// write can't be trusted here.
static POPUP_SELECTED_TEXT: LazyLock<GatedCache<String>> = LazyLock::new(GatedCache::new);

/// Read by `pane_host.rs`'s context-menu Copy/Cut handling.
pub fn popup_selected_text(key: &PaneKey) -> Option<String> {
    POPUP_SELECTED_TEXT.get(key)
}

/// Mirrors `POPUP_TEXTURES`'s own doc: keyed by the *parent* pane's
/// `PaneKey`, same as `POPUP_TEXTURES` itself.
static POPUP_PENDING_PAINT: LazyLock<GatedCache<PendingPaint>> = LazyLock::new(GatedCache::new);

/// Everything a closed pane leaves in the caches: its texture, its
/// not-yet-drawn paint (`PendingPaint::Drop` closes any owned fds) and its
/// selected text. Retires `generation`, the pane's render handler, so a paint
/// or selection CEF delivers after the close cannot repopulate them and be
/// shown or copied in the next pane opened under the same key (cache_gate).
/// Called from `pane_host.rs`'s `close_pane`.
pub fn forget_pane(key: &PaneKey, generation: u64) {
    remove_pane_texture(key);
    PANE_PENDING_PAINT.retire(key, generation);
    PANE_SELECTED_TEXT.retire(key, generation);
    field_kind::forget(key, false, generation);
}

/// The same for a popup, keyed by its parent pane, however it closed: the
/// person's close, its parent closing or navigating away, a second popup
/// replacing it, or the popup closing itself (`window.close()` after a
/// sign-in). Called from `pane_host.rs`.
pub fn forget_popup(key: &PaneKey, generation: u64) {
    remove_popup_texture(key);
    POPUP_PENDING_PAINT.retire(key, generation);
    POPUP_SELECTED_TEXT.retire(key, generation);
    field_kind::forget(key, true, generation);
}

/// Drops every pane's and popup's not-yet-drawn paint and selected text, and
/// their textures. Called after every pane has been closed at once (sign-out
/// and app exit), as a backstop to the per-pane `forget_pane`.
pub fn forget_all_pane_caches() {
    PANE_PENDING_PAINT.clear_all();
    POPUP_PENDING_PAINT.clear_all();
    PANE_SELECTED_TEXT.clear_all();
    POPUP_SELECTED_TEXT.clear_all();
    lock_recover(&PANE_TEXTURES).clear();
    lock_recover(&POPUP_TEXTURES).clear();
}

#[cfg(test)]
pub fn test_cache_popup(key: &PaneKey, generation: u64, text: &str) {
    POPUP_SELECTED_TEXT.put(key, generation, text.to_owned());
    POPUP_PENDING_PAINT.put(
        key,
        generation,
        PendingPaint::Software {
            pixels: vec![0; 4],
            width: 1,
            height: 1,
        },
    );
}

#[cfg(test)]
pub fn test_cache_pane(key: &PaneKey, generation: u64, text: &str) {
    PANE_SELECTED_TEXT.put(key, generation, text.to_owned());
    PANE_PENDING_PAINT.put(
        key,
        generation,
        PendingPaint::Software {
            pixels: vec![0; 4],
            width: 1,
            height: 1,
        },
    );
}

#[cfg(test)]
pub fn test_popup_paint_pending(key: &PaneKey) -> bool {
    POPUP_PENDING_PAINT.contains(key)
}

#[cfg(test)]
pub fn test_pane_paint_pending(key: &PaneKey) -> bool {
    PANE_PENDING_PAINT.contains(key)
}

/// The host of a CEF-supplied page address, for a log line: never its path,
/// query or fragment (handoff 4 task 17, audit L-11, items.id=1025).
fn logged_host(address: Option<&CefString>) -> String {
    address.map_or_else(|| "-".to_owned(), |a| log_host(&a.to_string()))
}

/// Replaces `winit::dpi::LogicalSize<f32>` (winit dropped from `cloud_chat_gpu_pane`
/// entirely, items.id=202 real positioning fix, 2026-08-07 -- see
/// pane_host.rs's module docs) -- same two fields, no winit dependency.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LogicalSize {
    pub width: f32,
    pub height: f32,
}

// ---------------------------------------------------------------------------
// items.id=234: host-owned popup subsystem
// ---------------------------------------------------------------------------
//
// Scope: `window.open()`-style new-browser-window popups only (CEF
// `LifeSpanHandler::on_before_popup`, see `PaneLifeSpanHandler::on_before_popup`
// below) -- used for OAuth provider logins launched from an open Cloud Chat
// pane. NOT `<select>` dropdowns/autofill/context menus: those are a
// structurally different, same-browser CEF mechanism
// (`RenderHandler::on_popup_show`/`on_popup_size` + `PaintElementType::Popup`
// on the *parent's own* RenderHandler, not a separate `Browser`) -- the
// `type_ != PaintElementType::default()` guards in `PaneRenderHandler::
// on_paint`/`on_accelerated_paint` above stay untouched and still discard
// that surface; a host-owned dropdown subsystem is a separate future item.
//
// Mechanism: on `on_before_popup`, the popup's own `WindowInfo` is forced
// windowless (`windowless_rendering_enabled = true`, matching the parent
// pane's own `accelerated_osr` setting) and handed a fresh `PopupClientBuilder`
// -- so the popup becomes a second, host-managed, windowless `cef::Browser`,
// composited into the same shared `gtk::GLArea`/wgpu pipeline as regular
// panes (`POPUP_TEXTURES`, `RenderState::render`'s second draw loop) rather
// than a real native OS window. This is the design items.id=192's original
// spike recommended and the ADR's final disposition chose to ship --
// deliberately not the separate "Views-based popup delegation" avenue
// (items.id=199/200/201), which hit an unresolved CEF compositor defect
// specific to constructing a Views browser synchronously inside
// `on_before_popup` and was parked as non-blocking, deferred future work.

/// Extracted, plain-int copy of the `PopupFeatures` CEF hands to
/// `on_before_popup` -- not the CEF struct itself, matching this codebase's
/// established practice (see `commands/cloud_chat_pane.rs`'s `CollectCookiesVisitor`
/// doc) of never forwarding a CEF-owned type across the CEF-UI-thread ->
/// GTK-main-thread boundary. `x`/`y` are captured but currently unused --
/// `pane_host::resolve_popup_rect` centers the popup over its parent pane
/// rather than honoring a page-requested position, see that function's own
/// doc.
#[derive(Debug, Clone, Copy, Default)]
pub struct PopupFeatureInts {
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

/// Signals a popup browser's lifecycle to `pane_host.rs`'s per-tick drain --
/// analogous to `PaneLifeSpanHandler`'s plain `cef::Browser` channel, but a
/// popup needs two distinct signals where a pane's own channel only ever
/// needed one ("here is your browser"): a popup can also self-close (a real
/// browser window navigating away or calling `window.close()`), which a
/// pane's own channel has no equivalent of.
#[derive(Clone)]
pub enum PopupLifecycleEvent {
    Ready(cef::Browser),
    Closed,
}

wrap_task! {
    struct CloseBrowserTask {
        browser: cef::Browser,
    }

    impl Task {
        fn execute(&self) {
            if let Some(host) = self.browser.host() {
                host.close_browser(true as _);
            }
        }
    }
}

/// A browser nobody will hold is closed (mailbox.rs). Forced: there is no page
/// to ask.
///
/// The close is POSTED to CEF's UI thread. A send into a closed mailbox happens
/// inside `on_after_created`, and closing there frees the browser while CEF is
/// still creating it: a segfault on CEF 158 (tests/cef_key_input.rs).
impl Dispose for cef::Browser {
    fn dispose(self) {
        let mut task = CloseBrowserTask::new(self);
        if post_task(ThreadId::UI, Some(&mut task)) == 0 {
            log::error!("cloud_chat_gpu_pane::render: could not post a browser close");
        }
    }
}

impl Dispose for PopupLifecycleEvent {
    fn dispose(self) {
        if let PopupLifecycleEvent::Ready(browser) = self {
            browser.dispose();
        }
    }
}

/// One `on_before_popup` request, handed from CEF's UI thread (where that
/// callback runs -- see `PaneLifeSpanHandler::on_before_popup`'s own doc for
/// why it cannot touch `PaneManager`/GTK directly) to `pane_host.rs`'s
/// per-tick `drain_popup_requests`, which does have GTK-main-thread access
/// to `glarea_size` for resolving the popup's actual on-screen rect.
pub struct PopupRequested {
    pub parent_key: PaneKey,
    pub events_rx: MailReceiver<PopupLifecycleEvent>,
    pub size: Arc<Mutex<LogicalSize>>,
    pub features: PopupFeatureInts,
    /// The popup render handler's generation, retired when the popup closes
    /// (cache_gate).
    pub generation: u64,
}

/// CEF `RenderHandler` implementation: receives paint callbacks and imports
/// the result into `CEF_TEXTURE` for `RenderState::render` to draw.
#[derive(Clone)]
pub struct PaneRenderHandler {
    /// items.id=1006: shared by CEF's clones of this handler.
    size_check: Arc<Mutex<ViewSizeCheck>>,
    // Arc<Mutex<>>, not Rc<RefCell<>>: view_rect (CEF's UI thread) reads this
    // while PaneApp::apply_resize (main thread) writes it -- Rc's non-atomic
    // refcount would race across those two real OS threads under
    // multi_threaded_message_loop=true. Found during the items.id=203
    // thread-safety audit (2026-08-03).
    size: std::sync::Arc<std::sync::Mutex<LogicalSize>>,
    /// Which `PANE_TEXTURES` slot on_paint/on_accelerated_paint (CEF's own
    /// UI thread) write into. See PaneKey docs (cloud_chat_gpu_pane::mod) -- this is
    /// the provider ID the pane this handler belongs to was opened for.
    pane_key: PaneKey,
    /// This handler's generation (cache_gate): its writes are dropped once
    /// `forget_pane` retires it.
    generation: u64,
    /// items.id=334: needed for `request_redraw` -- see its own doc.
    app_handle: tauri::AppHandle,
}

impl PaneRenderHandler {
    pub fn new(
        initial_size: LogicalSize,
        pane_key: PaneKey,
        app_handle: tauri::AppHandle,
    ) -> (Self, std::sync::Arc<std::sync::Mutex<LogicalSize>>) {
        let size = std::sync::Arc::new(std::sync::Mutex::new(initial_size));
        (
            Self {
                size_check: Arc::default(),
                size: size.clone(),
                pane_key,
                generation: super::cache_gate::next_generation(),
                app_handle,
            },
            size,
        )
    }

    /// The generation `close_pane` retires (cache_gate).
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// items.id=1006: see `ViewSizeCheck`. Neither handler implements
/// `GetScreenInfo`, so CEF uses a device scale factor of 1.0.
fn warn_on_view_size_mismatch(check: &Mutex<ViewSizeCheck>, width: i32, height: i32) {
    if lock_recover(check).first_mismatch((width, height)) {
        log::warn!(
            "cloud_chat_gpu_pane::render: paint buffer {width}x{height} matches no recent \
             view_rect size; CEF may be applying a device scale factor"
        );
    }
}

wrap_render_handler! {
    pub struct RenderHandlerBuilder {
        handler: PaneRenderHandler,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let size = lock_recover(&self.handler.size);
                if size.width > 0.0 && size.height > 0.0 {
                    // items.id=328: round, not truncate. This size is the
                    // paint buffer's size (items.id=1006: CEF runs at a
                    // device scale factor of 1.0), so truncating (Rust's `as`
                    // cast for f32->int) would undersize the buffer against
                    // the pixel rect it is drawn into. See
                    // `resolve_bind_group`'s own doc for the draw side, which
                    // doesn't depend on this rounding being exact.
                    rect.width = size.width.round() as _;
                    rect.height = size.height.round() as _;
                    lock_recover(&self.handler.size_check).reported((rect.width, rect.height));
                }
            }
        }

        fn screen_point(
            &self,
            _browser: Option<&mut Browser>,
            _view_x: ::std::os::raw::c_int,
            _view_y: ::std::os::raw::c_int,
            _screen_x: Option<&mut ::std::os::raw::c_int>,
            _screen_y: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            false as _
        }

        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            let Some(info) = info else { return };
            if type_ != PaintElementType::default() {
                // Popup paint surface -- items.id=192's known deferred cost
                // (host-owned popup subsystem). Not handled this phase.
                return;
            }

            // items.id=312: CPU-only capture (dup every plane's fd) -- the
            // actual import into a wgpu texture happens later, on the
            // main/GTK thread inside RenderState::render(). See
            // capture_accelerated_paint's own doc for why the dup is
            // mandatory here rather than deferred.
            let Some(info) = capture_accelerated_paint(info) else {
                return;
            };
            let pending = PendingPaint::Accelerated { info };
            PANE_PENDING_PAINT.put(&self.handler.pane_key, self.handler.generation, pending);
            request_redraw(&self.handler.app_handle);
        }

        // items.id=1076: numbers only; the composed text is not passed on.
        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            _selected_range: Option<&cef::Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            report_caret(
                &self.handler.app_handle,
                &self.handler.pane_key,
                false,
                character_bounds,
            );
        }

        // items.id=207: on_paint's signature (including the raw `buffer:
        // *const u8` parameter) is generated by the wrap_render_handler!
        // macro above to match CEF's own C++ callback ABI -- it cannot be
        // changed to `unsafe fn` without breaking that FFI contract. The
        // null/bounds checks immediately below (buffer.is_null(), width/
        // height <= 0) are this function's actual safety enforcement for
        // the from_raw_parts call further down; the lint just can't see
        // that from the signature alone.
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        fn on_paint(
            &self,
            _browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if type_ != PaintElementType::default() {
                return; // popup surface, not handled this phase
            }
            if buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            warn_on_view_size_mismatch(&self.handler.size_check, width, height);

            let buffer_size = (width * height * 4) as usize;
            let buffer_slice = unsafe { std::slice::from_raw_parts(buffer, buffer_size) };

            // items.id=312: CPU-only capture (owned memcpy) -- texture
            // upload happens later, on the main/GTK thread inside
            // RenderState::render().
            let pending = PendingPaint::Software {
                pixels: buffer_slice.to_vec(),
                width: width as u32,
                height: height as u32,
            };
            PANE_PENDING_PAINT.put(&self.handler.pane_key, self.handler.generation, pending);
            request_redraw(&self.handler.app_handle);
        }

        // items.id=369: fires on every in-page selection change, independent
        // of the platform clipboard -- see `PANE_SELECTED_TEXT`'s own doc
        // for why this pane needs a non-clipboard side channel at all.
        // Cache-only: no clipboard write happens here, since CEF's own UI
        // thread should never block on/reach across into GTK's clipboard
        // APIs. `pane_host.rs`'s `KeyEvent` dispatch (main thread) does the
        // actual write, on Ctrl+C/Ctrl+X.
        fn on_text_selection_changed(
            &self,
            _browser: Option<&mut Browser>,
            selected_text: Option<&CefString>,
            _selected_range: Option<&Range>,
        ) {
            let text = selected_text.map(|s| s.to_string()).unwrap_or_default();
            PANE_SELECTED_TEXT.put(&self.handler.pane_key, self.handler.generation, text);
        }
    }
}

impl RenderHandlerBuilder {
    pub fn build(handler: PaneRenderHandler) -> RenderHandler {
        Self::new(handler)
    }
}

/// items.id=234: near-copy of `PaneRenderHandler`, writing into
/// `POPUP_TEXTURES` (keyed by the *parent* pane's `PaneKey`) instead of
/// `PANE_TEXTURES`.
///
/// **Dual capture path**, built in from the start rather than as a
/// follow-up: items.id=199's spike found `on_after_created` never fired for
/// a naive *windowed* popup attempt. This design uses a windowless/OSR
/// popup (a materially different CEF code path regular panes already prove
/// reliable), so `on_after_created` firing here is expected but not yet
/// separately proven -- see this item's plan, Step 1 ("verification
/// spike"). Rather than gate the whole feature on that answer, both paths
/// are wired unconditionally: on this handler's *first* paint callback, it
/// also sends `PopupLifecycleEvent::Ready` (a fallback capture, using the
/// `browser` paint callbacks already receive); `PopupLifeSpanHandler::
/// on_after_created` sends the same event independently. Whichever fires
/// first wins; a duplicate `Ready` (if both do) is a harmless no-op
/// transition in `PopupLifecycleState`.
#[derive(Clone)]
pub struct PopupRenderHandler {
    size_check: Arc<Mutex<ViewSizeCheck>>,
    size: Arc<Mutex<LogicalSize>>,
    /// The *parent* pane's key -- which `POPUP_TEXTURES` slot this popup's
    /// paint output belongs to.
    pane_key: PaneKey,
    events_tx: MailSender<PopupLifecycleEvent>,
    /// Guards the dual-capture `Ready` send above (send at most once, on
    /// this handler's first paint callback) -- `Arc<AtomicBool>`, not a
    /// plain `bool` field, since this handler is `Clone` (CEF's own
    /// ref-counting clones it) but every clone must observe the same
    /// "already sent" state.
    captured: Arc<AtomicBool>,
    /// This handler's generation (cache_gate), carried to `pane_host` in
    /// `PopupRequested` and retired by `forget_popup`.
    generation: u64,
    /// items.id=334: needed for `request_redraw` -- see its own doc.
    app_handle: tauri::AppHandle,
}

impl PopupRenderHandler {
    pub fn new(
        initial_size: LogicalSize,
        pane_key: PaneKey,
        events_tx: MailSender<PopupLifecycleEvent>,
        app_handle: tauri::AppHandle,
    ) -> (Self, Arc<Mutex<LogicalSize>>) {
        let size = Arc::new(Mutex::new(initial_size));
        (
            Self {
                size_check: Arc::default(),
                size: size.clone(),
                pane_key,
                events_tx,
                captured: Arc::new(AtomicBool::new(false)),
                generation: super::cache_gate::next_generation(),
                app_handle,
            },
            size,
        )
    }

    /// The generation `forget_popup` retires (cache_gate).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    fn maybe_capture(&self, browser: &Option<&mut Browser>) {
        if self.captured.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Some(browser) = browser {
            let _ = self
                .events_tx
                .send(PopupLifecycleEvent::Ready((*browser).clone()));
        }
    }
}

wrap_render_handler! {
    pub struct PopupRenderHandlerBuilder {
        handler: PopupRenderHandler,
    }

    impl RenderHandler {
        fn view_rect(&self, _browser: Option<&mut Browser>, rect: Option<&mut Rect>) {
            if let Some(rect) = rect {
                let size = lock_recover(&self.handler.size);
                if size.width > 0.0 && size.height > 0.0 {
                    // items.id=328: round, not truncate. This size is the
                    // paint buffer's size (items.id=1006: CEF runs at a
                    // device scale factor of 1.0), so truncating (Rust's `as`
                    // cast for f32->int) would undersize the buffer against
                    // the pixel rect it is drawn into. See
                    // `resolve_bind_group`'s own doc for the draw side, which
                    // doesn't depend on this rounding being exact.
                    rect.width = size.width.round() as _;
                    rect.height = size.height.round() as _;
                    lock_recover(&self.handler.size_check).reported((rect.width, rect.height));
                }
            }
        }

        fn screen_point(
            &self,
            _browser: Option<&mut Browser>,
            _view_x: ::std::os::raw::c_int,
            _view_y: ::std::os::raw::c_int,
            _screen_x: Option<&mut ::std::os::raw::c_int>,
            _screen_y: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            false as _
        }

        #[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
        fn on_accelerated_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            info: Option<&AcceleratedPaintInfo>,
        ) {
            // Same defensive guard as PaneRenderHandler -- this popup IS its
            // own browser (not a same-browser popup-paint-layer surface), so
            // type_ is expected to always be the default view, but guarding
            // costs nothing and matches the established pattern.
            if type_ != PaintElementType::default() {
                return;
            }
            self.handler.maybe_capture(&browser);

            let Some(info) = info else { return };

            // items.id=312: CPU-only capture -- see PaneRenderHandler's
            // on_accelerated_paint for the full rationale.
            let Some(info) = capture_accelerated_paint(info) else {
                return;
            };
            let pending = PendingPaint::Accelerated { info };
            POPUP_PENDING_PAINT.put(&self.handler.pane_key, self.handler.generation, pending);
            request_redraw(&self.handler.app_handle);
        }

        // items.id=1076: numbers only; the composed text is not passed on.
        fn on_ime_composition_range_changed(
            &self,
            _browser: Option<&mut Browser>,
            _selected_range: Option<&cef::Range>,
            character_bounds: Option<&[Rect]>,
        ) {
            report_caret(
                &self.handler.app_handle,
                &self.handler.pane_key,
                true,
                character_bounds,
            );
        }

        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        fn on_paint(
            &self,
            browser: Option<&mut Browser>,
            type_: PaintElementType,
            _dirty_rects: Option<&[Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if type_ != PaintElementType::default() {
                return;
            }
            self.handler.maybe_capture(&browser);

            if buffer.is_null() || width <= 0 || height <= 0 {
                return;
            }
            warn_on_view_size_mismatch(&self.handler.size_check, width, height);

            let buffer_size = (width * height * 4) as usize;
            let buffer_slice = unsafe { std::slice::from_raw_parts(buffer, buffer_size) };

            // items.id=312: CPU-only capture -- see PaneRenderHandler's
            // on_paint for the full rationale.
            let pending = PendingPaint::Software {
                pixels: buffer_slice.to_vec(),
                width: width as u32,
                height: height as u32,
            };
            POPUP_PENDING_PAINT.put(&self.handler.pane_key, self.handler.generation, pending);
            request_redraw(&self.handler.app_handle);
        }

        // items.id=379: mirrors PaneRenderHandler's own
        // on_text_selection_changed -- see POPUP_SELECTED_TEXT's own doc
        // for why a popup needs this same cache.
        fn on_text_selection_changed(
            &self,
            _browser: Option<&mut Browser>,
            selected_text: Option<&CefString>,
            _selected_range: Option<&Range>,
        ) {
            let text = selected_text.map(|s| s.to_string()).unwrap_or_default();
            POPUP_SELECTED_TEXT.put(&self.handler.pane_key, self.handler.generation, text);
        }
    }
}

impl PopupRenderHandlerBuilder {
    pub fn build(handler: PopupRenderHandler) -> RenderHandler {
        Self::new(handler)
    }
}

fn build_bind_group(device: &wgpu::Device, texture: &wgpu::Texture) -> wgpu::BindGroup {
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        mipmap_filter: wgpu::MipmapFilterMode::Linear,
        ..Default::default()
    });
    let layout = texture_bind_group_layout(device);
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("cloud_chat_gpu_pane cef texture bind group"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&texture.create_view(
                    &wgpu::TextureViewDescriptor {
                        label: Some("cloud_chat_gpu_pane cef texture view"),
                        ..Default::default()
                    },
                )),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    })
}

wrap_client! {
    pub(crate) struct ClientBuilder {
        render_handler: RenderHandler,
        life_span_handler: LifeSpanHandler,
        load_handler: LoadHandler,
        context_menu_handler: ContextMenuHandler,
        request_handler: RequestHandler,
        display_handler: DisplayHandler,
        field: FieldSurface,
    }

    impl Client {
        // items.id=1076: what the page process says about the focused box.
        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            self.field.on_message(frame, message) as _
        }

        fn render_handler(&self) -> Option<cef::RenderHandler> {
            Some(self.render_handler.clone())
        }

        // items.id=873: the pane's navigation scope (decisions.id=934 addendum 2).
        fn request_handler(&self) -> Option<cef::RequestHandler> {
            Some(self.request_handler.clone())
        }

        fn life_span_handler(&self) -> Option<cef::LifeSpanHandler> {
            Some(self.life_span_handler.clone())
        }

        fn load_handler(&self) -> Option<cef::LoadHandler> {
            Some(self.load_handler.clone())
        }

        fn context_menu_handler(&self) -> Option<cef::ContextMenuHandler> {
            Some(self.context_menu_handler.clone())
        }

        // Handoff 4 task 17 (audit M-14): swallows the page's console output.
        fn display_handler(&self) -> Option<cef::DisplayHandler> {
            Some(self.display_handler.clone())
        }
    }
}

impl ClientBuilder {
    pub(crate) fn build(
        render_handler: PaneRenderHandler,
        browser_ready_tx: MailSender<cef::Browser>,
        popup_requested_tx: std::sync::mpsc::Sender<PopupRequested>,
        load_signals: LoadSignals,
        context_menu_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
        app_handle: tauri::AppHandle,
        nav: PaneNav,
    ) -> Client {
        // The nav scope carries this pane's own key.
        let pane_key = nav.pane_key().clone();
        let field = field_surface(&app_handle, &pane_key, false, render_handler.generation());
        Self::new(
            RenderHandlerBuilder::build(render_handler),
            LifeSpanHandlerBuilder::build(PaneLifeSpanHandler::new(
                browser_ready_tx,
                pane_key.clone(),
                popup_requested_tx,
                context_menu_tx.clone(),
                app_handle,
                nav.clone(),
                load_signals.page_loaded.clone(),
            )),
            LoadHandlerBuilder::build(PaneLoadHandler::new(
                pane_key.clone(),
                load_signals,
                field.clone(),
            )),
            ContextMenuHandlerBuilder::build(PaneContextMenuHandler::new(
                pane_key,
                context_menu_tx,
            )),
            RequestHandlerBuilder::build(nav, true, field.clone()),
            ConsoleSilencer::new(),
            field,
        )
    }
}

// items.id=234: mirrors `ClientBuilder`, for a popup's own browser -- wires
// `PopupRenderHandler`/`PopupLifeSpanHandler`/`PopupLoadHandler`
// (deliberately *not* the parent's `PaneLoadHandler` -- see
// `PopupLoadHandler`'s own doc for why reusing it would have been wrong).
// A plain comment, not a doc comment: `wrap_client!` (a macro invocation in
// item position) does not forward an outer `///` doc comment to anything,
// which trips the `unused_doc_comments` lint.
wrap_client! {
    pub(crate) struct PopupClientBuilder {
        render_handler: RenderHandler,
        life_span_handler: LifeSpanHandler,
        load_handler: LoadHandler,
        context_menu_handler: ContextMenuHandler,
        request_handler: RequestHandler,
        display_handler: DisplayHandler,
        field: FieldSurface,
    }

    impl Client {
        // items.id=1076: what the page process says about the focused box.
        fn on_process_message_received(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            _source_process: ProcessId,
            message: Option<&mut ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            self.field.on_message(frame, message) as _
        }

        fn render_handler(&self) -> Option<cef::RenderHandler> {
            Some(self.render_handler.clone())
        }

        // items.id=873: a popup only gets the new-tab rule, never the main-frame
        // scope (in-place navigation inside a popup stays ungated, the residual
        // decisions.id=934 addendum 2 names).
        fn request_handler(&self) -> Option<cef::RequestHandler> {
            Some(self.request_handler.clone())
        }

        fn life_span_handler(&self) -> Option<cef::LifeSpanHandler> {
            Some(self.life_span_handler.clone())
        }

        fn load_handler(&self) -> Option<cef::LoadHandler> {
            Some(self.load_handler.clone())
        }

        fn context_menu_handler(&self) -> Option<cef::ContextMenuHandler> {
            Some(self.context_menu_handler.clone())
        }

        // Handoff 4 task 17 (audit M-14): swallows the page's console output.
        fn display_handler(&self) -> Option<cef::DisplayHandler> {
            Some(self.display_handler.clone())
        }
    }
}

impl PopupClientBuilder {
    pub(crate) fn build(
        render_handler: PopupRenderHandler,
        events_tx: MailSender<PopupLifecycleEvent>,
        parent_key: PaneKey,
        context_menu_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
        nav: PaneNav,
        page_loaded_tx: std::sync::mpsc::Sender<PaneKey>,
        field: FieldSurface,
    ) -> Client {
        Self::new(
            PopupRenderHandlerBuilder::build(render_handler),
            PopupLifeSpanHandlerBuilder::build(PopupLifeSpanHandler::new(events_tx, nav.clone())),
            PopupLoadHandlerBuilder::build(PopupLoadHandler {
                pane_key: parent_key.clone(),
                page_loaded_tx,
                field: field.clone(),
            }),
            PopupContextMenuHandlerBuilder::build(PopupContextMenuHandler::new(
                parent_key,
                context_menu_tx,
            )),
            RequestHandlerBuilder::build(nav, false, field.clone()),
            ConsoleSilencer::new(),
            field,
        )
    }
}

// Handoff 4 task 17 (audit M-14): a provider page's console messages can
// hold page text (prompts, replies, account details). Without a handler CEF
// writes them to its log, which reaches stderr and from there the system
// journal, or a debug.log beside the executable. Returning true stops CEF
// from writing them anywhere; nothing in Quiet Rabbit reads them. A plain
// comment for the same reason as `PopupClientBuilder`'s.
wrap_display_handler! {
    pub(crate) struct ConsoleSilencer;

    impl DisplayHandler {
        fn on_console_message(
            &self,
            _browser: Option<&mut Browser>,
            _level: LogSeverity,
            _message: Option<&CefString>,
            _source: Option<&CefString>,
            _line: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            true as _
        }
    }
}

/// items.id=873 (decisions.id=934 addendum 2): one pane's navigation scope, shared
/// by the pane's own handlers and its popup's. Holds the host set the pane opened
/// with (a snapshot: handlers run on CEF's UI thread and never read the database),
/// the loop guard, and the opener for rule 3. Rule 1 (main-frame scope) is in
/// `nav_hosts::classify`, rule 3 (new tab from a user click) in
/// `nav_hosts::classify_new_window`: this type only carries them to CEF.
#[derive(Clone)]
pub struct PaneNav {
    pane_key: PaneKey,
    hosts: Arc<HostSet>,
    guard: Arc<BounceGuard>,
    opener: Arc<dyn UrlOpener>,
}

impl PaneNav {
    pub fn new(pane_key: PaneKey, hosts: Arc<HostSet>) -> Self {
        Self::with_opener(pane_key, hosts, Arc::new(SystemOpener))
    }

    /// The seam tests use to record the URL instead of launching a browser.
    pub fn with_opener(pane_key: PaneKey, hosts: Arc<HostSet>, opener: Arc<dyn UrlOpener>) -> Self {
        Self {
            pane_key,
            hosts,
            guard: Arc::new(BounceGuard::new()),
            opener,
        }
    }

    /// The pane this scope belongs to.
    pub(crate) fn pane_key(&self) -> &PaneKey {
        &self.pane_key
    }

    /// Rule 1 for one main-frame navigation. Returns true when the navigation is
    /// cancelled (the row's launch_url is then loaded in its place). Logs the host
    /// and a reason code only, never a path or query.
    fn main_frame_target(&self, frame: &Frame, url: &str, is_redirect: bool) -> bool {
        if !self.hosts.is_restricted() {
            return false;
        }
        let NavDecision::Bounce { reason, host } = classify(&self.hosts, url) else {
            return false;
        };
        let source = if is_redirect { "redirect" } else { "browse" };
        if !self.guard.permit(std::time::Instant::now()) {
            // Deliberate fail-open (nav_hosts.rs): a second bounce inside the window is
            // let through, so an unlisted login host cannot lock a user out.
            log::warn!(
                "cloud_chat_gpu_pane::nav_hosts: pane={} source={source} host={host} \
                 reason={} second bounce inside the window, allowed (fail-open)",
                self.pane_key,
                reason.as_str(),
            );
            return false;
        }
        log::info!(
            "cloud_chat_gpu_pane::nav_hosts: pane={} source={source} host={host} reason={} \
             bounce to the launch url",
            self.pane_key,
            reason.as_str(),
        );
        let mut task = LoadLaunchUrl::new(frame.clone(), self.hosts.launch_url().to_owned());
        cef::post_task(cef::ThreadId::UI, Some(&mut task));
        true
    }

    /// Rule 3 for one new window or tab the page asked for. Returns true when the
    /// request is cancelled because the target went to the system browser. Logs
    /// the kind, the gesture and the host only: this line is also the rig record
    /// of how each provider opens its sign-in window.
    fn new_window(
        &self,
        source: &str,
        disposition: &WindowOpenDisposition,
        user_gesture: bool,
        features_set: bool,
        target: &str,
    ) -> bool {
        let kind = window_kind(disposition);
        let decision = classify_new_window(kind, user_gesture, target);
        let verdict = match decision {
            NewWindowDecision::StayInPane => "stay",
            NewWindowDecision::SystemBrowser { .. } => "system_browser",
        };
        log::info!(
            "cloud_chat_gpu_pane::nav_hosts: new window pane={} source={source} kind={} \
             gesture={user_gesture} sized={features_set} host={} decision={verdict}",
            self.pane_key,
            kind.as_str(),
            log_host(target),
        );
        match decision {
            NewWindowDecision::StayInPane => false,
            NewWindowDecision::SystemBrowser { url, .. } => {
                if let Err(e) = self.opener.open(&url) {
                    log::warn!("cloud_chat_gpu_pane::nav_hosts: system browser open failed: {e}");
                }
                true
            }
        }
    }
}

/// CEF's disposition as the CEF-free `WindowKind`.
fn window_kind(d: &WindowOpenDisposition) -> WindowKind {
    if *d == WindowOpenDisposition::NEW_FOREGROUND_TAB
        || *d == WindowOpenDisposition::NEW_BACKGROUND_TAB
    {
        WindowKind::Tab
    } else if *d == WindowOpenDisposition::NEW_POPUP || *d == WindowOpenDisposition::NEW_WINDOW {
        WindowKind::Popup
    } else {
        WindowKind::Other
    }
}

// Loads the row's launch_url into a frame, on CEF's UI thread, after the cancelled
// navigation has finished unwinding (`on_before_browse` must not start a load of
// its own).
wrap_task! {
    struct LoadLaunchUrl {
        frame: Frame,
        url: String,
    }

    impl Task {
        fn execute(&self) {
            self.frame.load_url(Some(&CefString::from(self.url.as_str())));
        }
    }
}

// items.id=873: `gate_main_frame` is true for a pane and false for its popup. A
// pane's main-frame navigations are scoped by rule 1 (redirects included, so a
// listed host that redirects to an unlisted one bounces too). Both get rule 3 for
// ctrl or middle click (`on_open_urlfrom_tab`). Subframe navigations and
// subresources are page traffic and are never touched.
wrap_request_handler! {
    pub(crate) struct RequestHandlerBuilder {
        nav: PaneNav,
        gate_main_frame: bool,
        field: FieldSurface,
    }

    impl RequestHandler {
        fn on_before_browse(
            &self,
            _browser: Option<&mut Browser>,
            frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _user_gesture: ::std::os::raw::c_int,
            is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            // items.id=1025 (M-13): every frame of a pane or its popup lists its
            // origin before it loads, so a clear can reach what it stores; a
            // frame whose origin cannot be listed (the list is full) does not load.
            let url = request
                .as_deref()
                .map(|r| CefString::from(&r.url()).to_string())
                .unwrap_or_default();
            if !crate::cloud_chat_gpu_pane::site_data::may_load(self.nav.pane_key(), &url) {
                log::warn!(
                    "cloud_chat_gpu_pane::render: a frame load was refused: the list of origins \
                     to clear is full"
                );
                return 1;
            }
            if !self.gate_main_frame {
                return 0;
            }
            let (Some(frame), Some(_)) = (frame, request) else {
                return 0;
            };
            if frame.is_main() == 0 {
                return 0;
            }
            if self.nav.main_frame_target(frame, &url, is_redirect != 0) { 1 } else { 0 }
        }

        // items.id=1076: with the page process gone, the box is not known.
        fn on_render_process_terminated(
            &self,
            _browser: Option<&mut Browser>,
            _status: TerminationStatus,
            _error_code: ::std::os::raw::c_int,
            _error_string: Option<&CefString>,
        ) {
            self.field.reset();
        }

        fn on_open_urlfrom_tab(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            target_url: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let target = target_url.map(|u| u.to_string()).unwrap_or_default();
            if self.nav.new_window("open_url_from_tab", &target_disposition, user_gesture != 0, false, &target) {
                1
            } else {
                0
            }
        }
    }
}

impl RequestHandlerBuilder {
    pub(crate) fn build(
        nav: PaneNav,
        gate_main_frame: bool,
        field: FieldSurface,
    ) -> cef::RequestHandler {
        Self::new(nav, gate_main_frame, field)
    }
}

/// Delivers the `Browser` back to the pane's main (GTK) thread once CEF's
/// UI thread has actually constructed it.
///
/// FOUND THE HARD WAY (2026-08-01, after switching to
/// multi_threaded_message_loop=true): `browser_host_create_browser_sync`
/// requires being called FROM CEF's own UI thread and returns `None`
/// otherwise -- confirmed directly (real run: `-> false`, no crash, no
/// error, just silent failure to construct a browser). With
/// multi_threaded_message_loop, CEF's UI thread is no longer whatever
/// thread calls into CEF, so sync creation from our own thread cannot
/// work. Fix: use the async `browser_host_create_browser` (callable from
/// any thread) and receive the constructed `Browser` via
/// `LifeSpanHandler::on_after_created`, which CEF calls once the browser
/// actually exists on its own UI thread. That callback fires on CEF's UI
/// thread, not ours -- hence the channel (mpsc::Sender is Send + Sync;
/// cef::Browser itself is designed to be used from any thread per CEF's
/// own thread-safety model for CefBrowser, unlike CefBrowserHost's
/// UI-thread-only methods).
#[derive(Clone)]
pub struct PaneLifeSpanHandler {
    browser_ready_tx: MailSender<cef::Browser>,
    /// This pane's own key -- identifies which pane an `on_before_popup`
    /// request (items.id=234) belongs to, since `PopupRequested` is
    /// dispatched to `pane_host.rs`'s per-tick drain rather than handled
    /// synchronously here (this callback runs on CEF's UI thread, which
    /// must not touch `PaneManager`/GTK directly).
    pane_key: PaneKey,
    popup_requested_tx: std::sync::mpsc::Sender<PopupRequested>,
    /// items.id=379: threaded through to a popup's own `PopupContextMenuHandler`
    /// (via `PopupClientBuilder::build`) when `on_before_popup` fires -- see
    /// `PaneContextMenuHandler`'s own doc.
    context_menu_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
    /// items.id=334: needed to construct a fresh `PopupRenderHandler` (see
    /// `request_redraw`'s own doc) when `on_before_popup` fires -- cheap
    /// clone, same handle `PaneRenderHandler` itself holds.
    app_handle: tauri::AppHandle,
    /// items.id=873: rule 3, a new tab from a user click goes to the system browser.
    nav: PaneNav,
    /// items.id=1006: handed to a popup's own load handler.
    page_loaded_tx: std::sync::mpsc::Sender<PaneKey>,
}

impl PaneLifeSpanHandler {
    fn new(
        browser_ready_tx: MailSender<cef::Browser>,
        pane_key: PaneKey,
        popup_requested_tx: std::sync::mpsc::Sender<PopupRequested>,
        context_menu_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
        app_handle: tauri::AppHandle,
        nav: PaneNav,
        page_loaded_tx: std::sync::mpsc::Sender<PaneKey>,
    ) -> Self {
        Self {
            page_loaded_tx,
            browser_ready_tx,
            pane_key,
            popup_requested_tx,
            context_menu_tx,
            app_handle,
            nav,
        }
    }
}

wrap_life_span_handler! {
    pub(crate) struct LifeSpanHandlerBuilder {
        handler: PaneLifeSpanHandler,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut cef::Browser>) {
            let Some(browser) = browser else { return; };
            log::info!("cloud_chat_gpu_pane::render: on_after_created fired, browser constructed");
            BROWSERS.pane_created(browser.identifier(), browser.clone());
            // items.id=1026 (PANE-3): false means the pane was closed while
            // this browser was being created; the send closed it.
            if !self.handler.browser_ready_tx.send(browser.clone()) {
                log::info!(
                    "cloud_chat_gpu_pane::render: pane browser created after its pane closed, \
                     closing it"
                );
            }
        }

        // items.id=234: intercepts `window.open()`-style OAuth popups.
        // Forces the popup windowless/OSR (matching the parent pane's own
        // configuration -- see pane_host.rs's `open_pane`) rather than
        // letting CEF create a real native popup window, and hands it a
        // fresh `PopupClientBuilder` so its paint output flows into
        // POPUP_TEXTURES exactly like a regular pane's does. Runs on CEF's
        // UI thread (multi_threaded_message_loop=true, bootstrap.rs) --
        // dispatches a `PopupRequested` over a channel rather than touching
        // `PaneManager`/GTK directly; `pane_host.rs`'s `drain_popup_requests`
        // (GTK main thread, which does have `glarea_size`) resolves the
        // popup's actual on-screen rect and inserts its `PopupState`.
        //
        // Returns 0 (allow) unconditionally -- every popup this callback
        // sees is treated as this item's in-scope case (see this file's
        // "items.id=234" section doc for the scope boundary; dropdown/
        // context-menu popups never reach `on_before_popup` at all, so
        // there is nothing to filter by `target_disposition` here for v1).
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
            popup_features: Option<&PopupFeatures>,
            window_info: Option<&mut WindowInfo>,
            client: Option<&mut Option<Client>>,
            settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            // Host only: a sign-in popup's address carries OAuth state
            // (handoff 4 task 17, audit L-11).
            log::info!(
                "cloud_chat_gpu_pane::render: on_before_popup fired for pane={} host={}",
                self.handler.pane_key,
                logged_host(target_url),
            );

            // items.id=873 rule 3: a new tab from a user click goes to the system
            // browser and no pane popup is built. A sized popup stays (below).
            let sized = popup_features.is_some_and(|f| {
                f.width_set != 0 || f.height_set != 0 || f.x_set != 0 || f.y_set != 0
            });
            let target = target_url.map(|u| u.to_string()).unwrap_or_default();
            if self
                .handler
                .nav
                .new_window("popup", &target_disposition, user_gesture != 0, sized, &target)
            {
                return 1;
            }

            if let Some(window_info) = window_info {
                configure_popup(window_info, settings);
            }

            let features = popup_features
                .map(|f| PopupFeatureInts {
                    x: (f.x_set != 0).then_some(f.x),
                    y: (f.y_set != 0).then_some(f.y),
                    width: (f.width_set != 0).then_some(f.width),
                    height: (f.height_set != 0).then_some(f.height),
                })
                .unwrap_or_default();

            let (events_tx, events_rx) = mailbox();
            // Initial size is a placeholder -- pane_host.rs's
            // `drain_popup_requests`/`sync_popup_sizes` apply the real
            // resolved size (and push it into this same `size` handle) on
            // the very next GTK render tick, same as a freshly-opened
            // pane's initial `PaneRenderHandler` size is never load-bearing
            // for more than one frame.
            let (render_handler, size) = PopupRenderHandler::new(
                LogicalSize {
                    width: 480.0,
                    height: 640.0,
                },
                self.handler.pane_key.clone(),
                events_tx.clone(),
                self.handler.app_handle.clone(),
            );

            let generation = render_handler.generation();
            if let Some(client_slot) = client {
                *client_slot = Some(PopupClientBuilder::build(
                    render_handler,
                    events_tx,
                    self.handler.pane_key.clone(),
                    self.handler.context_menu_tx.clone(),
                    self.handler.nav.clone(),
                    self.handler.page_loaded_tx.clone(),
                    field_surface(
                        &self.handler.app_handle,
                        &self.handler.pane_key,
                        true,
                        generation,
                    ),
                ));
            }

            let _ = self.handler.popup_requested_tx.send(PopupRequested {
                parent_key: self.handler.pane_key.clone(),
                events_rx,
                size,
                features,
                generation,
            });

            0
        }

        fn on_before_close(&self, browser: Option<&mut cef::Browser>) {
            if let Some(browser) = browser {
                BROWSERS.closed(browser.identifier());
            }
        }
    }
}

impl LifeSpanHandlerBuilder {
    pub(crate) fn build(handler: PaneLifeSpanHandler) -> cef::LifeSpanHandler {
        Self::new(handler)
    }
}

/// items.id=1076: one browser's focused-box kind, told to the frontend.
fn field_surface(
    app_handle: &tauri::AppHandle,
    pane_key: &PaneKey,
    popup: bool,
    generation: u64,
) -> FieldSurface {
    use tauri::Emitter;
    let app_handle = app_handle.clone();
    let surface = FieldSurface::new(
        pane_key.clone(),
        popup,
        generation,
        Arc::new(move |payload| {
            if let Err(e) = app_handle.emit("cloud-chat-field-kind", payload) {
                log::warn!(
                    "cloud_chat_gpu_pane::render: failed to emit cloud-chat-field-kind: {e}"
                );
            }
        }),
    );
    surface.announce();
    surface
}

/// items.id=1076: tells the frontend where the composed text ends.
fn report_caret(
    app_handle: &tauri::AppHandle,
    pane_key: &PaneKey,
    popup: bool,
    bounds: Option<&[Rect]>,
) {
    use tauri::Emitter;
    let Some(caret) = PaneCaretPayload::at_end_of(pane_key, popup, bounds) else {
        return;
    };
    if let Err(e) = app_handle.emit("cloud-chat-caret", &caret) {
        log::warn!("cloud_chat_gpu_pane::render: failed to emit cloud-chat-caret: {e}");
    }
}

/// Frames a second a windowless browser is painted at.
pub const WINDOWLESS_FRAME_RATE: i32 = 60;

/// How a popup's off-screen browser is set up. CEF paces its frames itself
/// (items.id=1076). Paced by QR (`send_external_begin_frame`), a popup that
/// navigated back into a renderer another page was using got no more frames: a
/// Google sign-in stayed white after its passkey step, on the page with the
/// Continue button. tests/cef_popup_frames.rs runs this on real CEF.
pub fn configure_popup(window_info: &mut WindowInfo, settings: Option<&mut BrowserSettings>) {
    window_info.windowless_rendering_enabled = true as _;
    // items.id=257: matches pane_host.rs's `open_pane` -- the `cef` crate's
    // DMA-BUF shared-texture import only works for a Vulkan-backed wgpu
    // Device, never this app's GLES-backed one, so shared-texture mode always
    // silently produces a blank placeholder. Forced off so popups use the
    // working software (`on_paint`) path instead.
    window_info.shared_texture_enabled = false as _;
    window_info.external_begin_frame_enabled = false as _;
    if let Some(settings) = settings {
        settings.windowless_frame_rate = WINDOWLESS_FRAME_RATE;
    }
}

/// items.id=234: the popup's own `LifeSpanHandler` -- reports its lifecycle
/// (`on_after_created`, the primary capture path; `on_before_close`, the
/// only signal for a self-closing popup, e.g. the OAuth page itself calling
/// `window.close()`) back through the same `events_tx` channel
/// `PopupRenderHandler`'s dual-capture path also feeds -- see that
/// handler's own doc for why both are wired.
#[derive(Clone)]
pub struct PopupLifeSpanHandler {
    events_tx: MailSender<PopupLifecycleEvent>,
    /// items.id=873: the parent pane's rule 3.
    nav: PaneNav,
}

impl PopupLifeSpanHandler {
    fn new(events_tx: MailSender<PopupLifecycleEvent>, nav: PaneNav) -> Self {
        Self { events_tx, nav }
    }
}

wrap_life_span_handler! {
    pub(crate) struct PopupLifeSpanHandlerBuilder {
        handler: PopupLifeSpanHandler,
    }

    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut cef::Browser>) {
            let Some(browser) = browser else { return; };
            log::info!("cloud_chat_gpu_pane::render: popup on_after_created fired");
            BROWSERS.popup_created(browser.identifier(), browser.clone());
            // items.id=853: false means the pane host already dropped this
            // popup (the user closed it, its pane closed, or a second popup
            // replaced it) while it was still being created; the send closed
            // the browser.
            if !self
                .handler
                .events_tx
                .send(PopupLifecycleEvent::Ready(browser.clone()))
            {
                log::info!(
                    "cloud_chat_gpu_pane::render: popup created after its host dropped it, \
                     closing the browser"
                );
            }
        }

        // items.id=873 rule 3 inside a popup: a link that opens a new tab from a user
        // click goes to the system browser. Nothing else opens (items.id=1076):
        // CEF's default for a popup inside a popup is a native window that shares
        // this client, so its browser took the first popup's place here and left
        // that one running where nothing could close it.
        fn on_before_popup(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _popup_id: ::std::os::raw::c_int,
            target_url: Option<&CefString>,
            _target_frame_name: Option<&CefString>,
            target_disposition: WindowOpenDisposition,
            user_gesture: ::std::os::raw::c_int,
            popup_features: Option<&PopupFeatures>,
            _window_info: Option<&mut WindowInfo>,
            _client: Option<&mut Option<Client>>,
            _settings: Option<&mut BrowserSettings>,
            _extra_info: Option<&mut Option<DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let sized = popup_features.is_some_and(|f| {
                f.width_set != 0 || f.height_set != 0 || f.x_set != 0 || f.y_set != 0
            });
            let target = target_url.map(|u| u.to_string()).unwrap_or_default();
            if !self
                .handler
                .nav
                .new_window("nested_popup", &target_disposition, user_gesture != 0, sized, &target)
            {
                log::info!(
                    "cloud_chat_gpu_pane::render: a popup asked for by a popup is not opened, host={}",
                    logged_host(target_url),
                );
            }
            1
        }

        fn on_before_close(&self, browser: Option<&mut cef::Browser>) {
            log::info!("cloud_chat_gpu_pane::render: popup on_before_close fired");
            if let Some(browser) = browser {
                BROWSERS.closed(browser.identifier());
            }
            let _ = self.handler.events_tx.send(PopupLifecycleEvent::Closed);
        }
    }
}

impl PopupLifeSpanHandlerBuilder {
    pub(crate) fn build(handler: PopupLifeSpanHandler) -> cef::LifeSpanHandler {
        Self::new(handler)
    }
}

/// Load diagnostics for a pane's browser. Previously nothing wired a
/// `LoadHandler` at all -- a stalled or failed pane load (DNS failure, TLS
/// error, a bad redirect) produced zero log signal, indistinguishable from
/// a page that was simply still loading. `on_load_error`/`on_load_end` are
/// the two `ImplLoadHandler` methods with a diagnostic payload worth
/// logging.
///
/// items.id=234 added `on_load_start`, filtered to the main frame: the
/// navigate-away popup-close trigger (that item's plan, Judgment call 6.2).
/// This is deliberately attached ONLY to a parent pane's own browser, never
/// to a popup's own browser -- see `PopupLoadHandler`'s doc for why a first
/// draft that reused this same type for both was wrong, and why the fix is
/// two distinct types rather than a runtime check.
#[derive(Clone)]
pub struct PaneLoadHandler {
    pane_key: PaneKey,
    signals: LoadSignals,
    /// items.id=1076: reset by a new page.
    field: FieldSurface,
}

impl PaneLoadHandler {
    fn new(pane_key: PaneKey, signals: LoadSignals, field: FieldSurface) -> Self {
        Self {
            pane_key,
            signals,
            field,
        }
    }
}

/// What a pane's load handler tells `pane_host`, each message carrying the
/// pane's key.
#[derive(Clone)]
pub struct LoadSignals {
    /// items.id=234: the pane navigated, so its popup closes. Never given to a
    /// popup's load handler.
    pub popup_close: std::sync::mpsc::Sender<PaneKey>,
    /// items.id=1006: a main frame started or finished loading, so page zoom
    /// has to be applied. A popup sends its parent's key here too.
    pub page_loaded: std::sync::mpsc::Sender<PaneKey>,
}

/// items.id=1006: tells `pane_host` to apply page zoom if `frame` is the main
/// frame.
fn signal_main_frame_load(
    frame: Option<&mut cef::Frame>,
    key: &PaneKey,
    page_loaded: &std::sync::mpsc::Sender<PaneKey>,
) {
    if frame.is_some_and(|f| f.is_main() != 0) {
        let _ = page_loaded.send(key.clone());
    }
}

wrap_load_handler! {
    pub(crate) struct LoadHandlerBuilder {
        handler: PaneLoadHandler,
    }

    impl LoadHandler {
        fn on_load_error(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            error_code: cef::Errorcode,
            error_text: Option<&cef::CefString>,
            failed_url: Option<&cef::CefString>,
        ) {
            log::warn!(
                "cloud_chat_gpu_pane::render: on_load_error: code={error_code:?} host={} \
                 text={error_text:?}",
                logged_host(failed_url),
            );
        }

        fn on_load_end(
            &self,
            _browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            http_status_code: ::std::os::raw::c_int,
        ) {
            log::info!("cloud_chat_gpu_pane::render: on_load_end: status={http_status_code}");
            // items.id=622: remember every origin this pane loaded (main frame
            // and iframes) so its site data can be cleared when it goes.
            if let Some(frame) = frame {
                let url: cef::CefString = (&frame.url()).into();
                crate::cloud_chat_gpu_pane::site_data::note_origin(
                    &self.handler.pane_key,
                    &url.to_string(),
                );
                signal_main_frame_load(
                    Some(frame),
                    &self.handler.pane_key,
                    &self.handler.signals.page_loaded,
                );
            }
        }

        // items.id=234: unconditional -- any main-frame navigation of this
        // PANE's own browser closes that pane's popup, if one is open (a
        // no-op send if none is; pane_host.rs's drain simply finds nothing
        // to close). Filtered to the main frame only: an iframe navigation
        // inside the pane's own page must not close an unrelated popup.
        fn on_load_start(
            &self,
            _browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            _transition_type: cef::TransitionType,
        ) {
            let mut frame = frame;
            self.handler.field.on_load_start(frame.as_deref_mut());
            let is_main = frame.map(|f| f.is_main() != 0).unwrap_or(false);
            if is_main {
                let key = &self.handler.pane_key;
                let _ = self.handler.signals.popup_close.send(key.clone());
                let _ = self.handler.signals.page_loaded.send(key.clone());
            }
        }
    }
}

impl LoadHandlerBuilder {
    pub(crate) fn build(handler: PaneLoadHandler) -> cef::LoadHandler {
        Self::new(handler)
    }
}

/// items.id=234: the popup's own `LoadHandler` -- same diagnostic-only
/// `on_load_error`/`on_load_end` behavior as `PaneLoadHandler`, but
/// deliberately WITHOUT an `on_load_start` close-trigger. A popup's own
/// internal navigations (an OAuth flow is itself a chain of main-frame
/// navigations -- the consent screen, redirects, the final callback URL)
/// must never close the popup they're happening inside; only its PARENT
/// pane's navigation should. Reusing `PaneLoadHandler` for both roles (this
/// design's first draft) would have made that impossible to distinguish
/// safely: main-frame navigation is main-frame navigation regardless of
/// which browser it fires on, so the close-trigger would have fired on the
/// popup's own first internal hop and broken every real login. The fix is
/// structural, not a runtime check: parent-pane browsers and popup browsers
/// are wired to two different Rust types at two different construction
/// sites (`PaneManager::open_pane` vs. `PaneLifeSpanHandler::on_before_popup`),
/// so the close-trigger code path simply does not exist here.
#[derive(Clone)]
pub struct PopupLoadHandler {
    /// The parent pane's key.
    pane_key: PaneKey,
    /// items.id=1006: the popup's one signal. It has no popup-close sender.
    page_loaded_tx: std::sync::mpsc::Sender<PaneKey>,
    /// items.id=1076: reset by a new page.
    field: FieldSurface,
}

wrap_load_handler! {
    pub(crate) struct PopupLoadHandlerBuilder {
        handler: PopupLoadHandler,
    }

    impl LoadHandler {
        fn on_load_error(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            error_code: cef::Errorcode,
            error_text: Option<&cef::CefString>,
            failed_url: Option<&cef::CefString>,
        ) {
            log::warn!(
                "cloud_chat_gpu_pane::render: popup on_load_error: code={error_code:?} \
                 host={} text={error_text:?}",
                logged_host(failed_url),
            );
        }

        fn on_load_end(
            &self,
            _browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            http_status_code: ::std::os::raw::c_int,
        ) {
            log::info!("cloud_chat_gpu_pane::render: popup on_load_end: status={http_status_code}");
            // Handoff 4 task 17 (audit M-13): a sign-in popup's origins are
            // recorded under its parent pane, so the pane's clears reach them.
            if let Some(frame) = frame.as_deref() {
                let url: cef::CefString = (&frame.url()).into();
                crate::cloud_chat_gpu_pane::site_data::note_origin(
                    &self.handler.pane_key,
                    &url.to_string(),
                );
            }
            signal_main_frame_load(frame, &self.handler.pane_key, &self.handler.page_loaded_tx);
        }

        fn on_load_start(
            &self,
            _browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            _transition_type: cef::TransitionType,
        ) {
            let mut frame = frame;
            self.handler.field.on_load_start(frame.as_deref_mut());
            signal_main_frame_load(frame, &self.handler.pane_key, &self.handler.page_loaded_tx);
        }
    }
}

impl PopupLoadHandlerBuilder {
    pub(crate) fn build(handler: PopupLoadHandler) -> cef::LoadHandler {
        Self::new(handler)
    }
}

// ---------------------------------------------------------------------------
// items.id=379: custom context menu (`run_context_menu`)
// ---------------------------------------------------------------------------
//
// CEF's built-in default-display context menu never renders in this app's
// windowless/OSR Linux setup -- a prior, reverted investigation confirmed
// `ContextMenuHandler` itself wires correctly and receives a live
// `MenuModel`, the on-screen menu is simply never drawn by whatever
// fallback the OSR pipeline falls back to. The fix implemented here is
// CEF's *custom-display* callback (`run_context_menu`, not
// `on_before_context_menu`): return 1 (handled) immediately, without
// blocking, and draw the menu ourselves -- a real `gtk::Menu` (see
// `pane_host.rs`'s `show_context_menu`), not a texture composited into the
// shared wgpu/GLArea pipeline the way items.id=234's popups are. A context
// menu is ~4 static text rows this app draws, never CEF-rendered content,
// so mirroring the popup subsystem's browser-compositing approach would be
// substantial unnecessary work; `gtk::Menu` is a real native popup surface
// (`xdg_popup` under Wayland) GTK already owns positioning/dismissal/
// keyboard-nav for, unlike the abandoned CSW-child-window hit-testing
// overlay (items.id=257 Path A) that froze pointer input -- a structurally
// different, GTK-sanctioned mechanism that failure does not apply to.
//
// Same CEF-UI-thread -> GTK-main-thread channel handoff every other
// callback in this file uses (`run_context_menu` fires on CEF's UI thread
// and must not touch GTK directly): `ContextMenuRequested` carries only
// plain data plus the `RunContextMenuCallback` itself, which is safe to
// hold past this call's return -- it's a newtype over
// `RefGuard<_cef_run_context_menu_callback_t>`, and `RefGuard<T: Rc>` has a
// blanket `unsafe impl Send + Sync` in the `cef` crate, the same fact that
// already lets `PopupLifecycleEvent::Ready` carry a `cef::Browser` across
// this same kind of channel.
//
// Two handler types, not one with a runtime flag, mirroring
// `PaneLoadHandler`/`PopupLoadHandler`'s own precedent (two structurally
// different roles: a pane's own key vs. a popup's *parent* key) -- both
// funnel into the one `context_menu_requested_tx/rx` channel pair on
// `PaneManager`.

/// Which open surface a `ContextMenuRequested` belongs to -- `Popup`'s
/// `PaneKey` is the *parent* pane's key, same convention as
/// `PopupMouseClick`/`FocusTarget::Popup`, not a separate popup-id
/// keyspace (a pane has at most one open popup, see `PopupState`'s own
/// doc).
#[derive(Debug, Clone)]
pub enum ContextMenuSurface {
    Pane(PaneKey),
    Popup(PaneKey),
}

/// Extracted, plain-data copy of what `run_context_menu` needs from
/// `ContextMenuParams` -- not the CEF type itself, matching this
/// codebase's established practice (see `PopupFeatureInts`'s own doc) of
/// never forwarding a CEF-owned type across the CEF-UI-thread -> GTK-
/// main-thread boundary. `x`/`y` are `ContextMenuParams::xcoord()`/
/// `ycoord()` verbatim -- CEF's OSR view coordinate space, which this app
/// already reports/consumes in real physical pixels rather than DIPs (see
/// `sync_pane_sizes`'s items.id=328 doc), so no additional scale-factor
/// multiplication is applied here; confirm against a real right-click
/// during manual testing rather than trusting that by construction.
/// `callback` is *not* invoked here -- `pane_host.rs`'s
/// `drain_context_menu_requests`/`show_context_menu` call `.cont()`/
/// `.cancel()` on it once the GTK menu is actually dismissed.
pub struct ContextMenuRequested {
    pub surface: ContextMenuSurface,
    pub x: i32,
    pub y: i32,
    pub is_editable: bool,
    pub has_selection: bool,
    /// items.id=1093: the right-clicked link, if it may go to the system
    /// browser. Held here: it is never sent to the frontend.
    pub link: Option<ExternalLink>,
    pub callback: RunContextMenuCallback,
}

/// What a right-click asks for, the same for a pane and a popup.
fn menu_request(
    surface: ContextMenuSurface,
    params: &ContextMenuParams,
    callback: &RunContextMenuCallback,
) -> ContextMenuRequested {
    // `selection_text()` and `link_url()` return an owned `CefStringUserfree`,
    // which has no `Display` impl of its own -- `CefString::from(&_)` (i.e.
    // `CefStringUtf16`) does.
    let selection_text = params.selection_text();
    let link_url = params.link_url();
    ContextMenuRequested {
        surface,
        x: params.xcoord(),
        y: params.ycoord(),
        is_editable: params.is_editable() != 0,
        has_selection: !CefString::from(&selection_text).to_string().is_empty(),
        link: ExternalLink::of(&CefString::from(&link_url).to_string()),
        callback: callback.clone(),
    }
}

/// A pane's own `ContextMenuHandler` -- wired into `ClientBuilder`.
#[derive(Clone)]
pub struct PaneContextMenuHandler {
    pane_key: PaneKey,
    context_menu_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
}

impl PaneContextMenuHandler {
    fn new(
        pane_key: PaneKey,
        context_menu_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
    ) -> Self {
        Self {
            pane_key,
            context_menu_tx,
        }
    }
}

wrap_context_menu_handler! {
    pub(crate) struct ContextMenuHandlerBuilder {
        handler: PaneContextMenuHandler,
    }

    impl ContextMenuHandler {
        fn run_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            _model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(params), Some(callback)) = (params, callback) else {
                return 0;
            };
            let surface = ContextMenuSurface::Pane(self.handler.pane_key.clone());
            let request = menu_request(surface, params, callback);
            let _ = self.handler.context_menu_tx.send(request);
            1
        }
    }
}

impl ContextMenuHandlerBuilder {
    pub(crate) fn build(handler: PaneContextMenuHandler) -> cef::ContextMenuHandler {
        Self::new(handler)
    }
}

/// items.id=379: popup counterpart to `PaneContextMenuHandler` -- `pane_key`
/// here is the *parent* pane's key, same convention as
/// `PopupMouseClick`/`PopupKeyEvent`.
#[derive(Clone)]
pub struct PopupContextMenuHandler {
    pane_key: PaneKey,
    context_menu_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
}

impl PopupContextMenuHandler {
    fn new(
        pane_key: PaneKey,
        context_menu_tx: std::sync::mpsc::Sender<ContextMenuRequested>,
    ) -> Self {
        Self {
            pane_key,
            context_menu_tx,
        }
    }
}

wrap_context_menu_handler! {
    pub(crate) struct PopupContextMenuHandlerBuilder {
        handler: PopupContextMenuHandler,
    }

    impl ContextMenuHandler {
        fn run_context_menu(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            params: Option<&mut ContextMenuParams>,
            _model: Option<&mut MenuModel>,
            callback: Option<&mut RunContextMenuCallback>,
        ) -> ::std::os::raw::c_int {
            let (Some(params), Some(callback)) = (params, callback) else {
                return 0;
            };
            let surface = ContextMenuSurface::Popup(self.handler.pane_key.clone());
            let request = menu_request(surface, params, callback);
            let _ = self.handler.context_menu_tx.send(request);
            1
        }
    }
}

impl PopupContextMenuHandlerBuilder {
    pub(crate) fn build(handler: PopupContextMenuHandler) -> cef::ContextMenuHandler {
        Self::new(handler)
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct Vertex {
    position: [f32; 3],
    tex_coords: [f32; 2],
}

impl Vertex {
    const ATTRIBS: [wgpu::VertexAttribute; 2] =
        wgpu::vertex_attr_array![0 => Float32x3, 1 => Float32x2];

    fn layout<'a>() -> wgpu::VertexBufferLayout<'a> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<Self>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &Self::ATTRIBS,
        }
    }
}

struct Geometry {
    vertex_buffer: wgpu::Buffer,
    vertex_count: u32,
}

impl Geometry {
    fn new(device: &wgpu::Device) -> Self {
        let (x, y, width, height, z) = (-1.0f32, 1.0f32, 2.0f32, 2.0f32, 1.0f32);
        let vertices = [
            Vertex {
                position: [x, y, z],
                tex_coords: [0.0, 1.0],
            },
            Vertex {
                position: [x + width, y, z],
                tex_coords: [1.0, 1.0],
            },
            Vertex {
                position: [x, y - height, z],
                tex_coords: [0.0, 0.0],
            },
            Vertex {
                position: [x + width, y - height, z],
                tex_coords: [1.0, 0.0],
            },
        ];
        let vertex_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("cloud_chat_gpu_pane quad vertex buffer"),
            contents: bytemuck::cast_slice(&vertices),
            usage: wgpu::BufferUsages::VERTEX,
        });
        Self {
            vertex_buffer,
            vertex_count: vertices.len() as u32,
        }
    }
}

#[cfg(test)]
mod popup_tests {
    /// items.id=1093: no test can right-click a pane, so this holds that both
    /// menu handlers read the link, through the one function.
    #[test]
    fn a_pane_and_its_popup_build_the_menu_request_the_same_way() {
        let src = include_str!("render.rs");
        let production = src.split("#[cfg(test)]\nmod popup_tests").next().unwrap();
        for variant in ["Pane", "Popup"] {
            let call = format!(
                "let surface = ContextMenuSurface::{variant}(self.handler.pane_key.clone());\n            \
                 let request = menu_request(surface, params, callback);"
            );
            assert_eq!(production.matches(&call).count(), 1, "{variant}");
        }
        assert!(production.contains("ExternalLink::of(&CefString::from(&link_url).to_string())"));
    }

    /// items.id=1076: neither can be reached without a running app.
    #[test]
    fn a_popup_opens_no_popup_and_is_not_paced_by_the_host() {
        let src = include_str!("render.rs");
        let handler = src
            .split("pub(crate) struct PopupLifeSpanHandlerBuilder {")
            .nth(1)
            .unwrap();
        let body = handler.split("fn on_before_popup(").nth(1).unwrap();
        let body = body.split("fn on_before_close(").next().unwrap();
        assert!(body.trim_end().ends_with("1\n        }"), "it can open one");
        assert!(!body.contains("return"), "another way out");

        let host = include_str!("pane_host.rs");
        let pump = host.split("\nfn pump_begin_frames(").nth(1).unwrap();
        let pump = pump.split("\n}").next().unwrap();
        assert!(pump.contains(".panes"));
        assert!(!pump.contains("popups"), "popups are paced by CEF");
    }
}
