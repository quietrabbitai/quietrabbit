//! The Linux render target: a wgpu device built from GTK's external GL
//! context, GTK's own framebuffer wrapped as the target view, and the dmabuf
//! capture of CEF's accelerated paint.

use std::collections::HashMap;

use wgpu_hal::Adapter as _;

use crate::cloud_chat_gpu_pane::render::Compositor;
use crate::cloud_chat_gpu_pane::PaneKey;
use crate::commands::cloud_chat_pane::PaneRectFraction;

/// Single shared wgpu render state for the whole app: device/queue (from
/// GTK's own external GL context, not a `winit`-owned surface), the
/// single-textured-quad pipeline that draws CEF's paint output, and the
/// current size of GTK's `GLArea` (the one shared framebuffer every open
/// pane composites into).
pub(crate) struct RenderState {
    compositor: Compositor,
    surface_format: wgpu::TextureFormat,
    size: (u32, u32),
}

impl RenderState {
    /// `loader` must be a valid GL proc-address function -- GTK's `GLArea`
    /// guarantees its GL context is current for the duration of the
    /// `realize`/`render` signal handlers this is called from (see
    /// pane_host.rs), which is `wgpu_hal::gles::Adapter::new_external`'s own
    /// safety requirement.
    ///
    /// Constructs the wgpu `Device`/`Queue` by hand-wiring wgpu-hal's
    /// external-GLES-adapter path (`Adapter::new_external` ->
    /// `hal::Adapter::open` -> `Instance::create_adapter_from_hal` ->
    /// `Adapter::create_device_from_hal`) rather than the usual
    /// `Instance::request_adapter`/`request_device` -- there is no
    /// `wgpu::Surface` here at all (see `render()`'s doc): GTK owns the
    /// actual GL context and framebuffer, wgpu is a guest renderer inside it.
    pub async fn new(
        loader: impl FnMut(&str) -> *const std::ffi::c_void,
        initial_size: (u32, u32),
    ) -> Self {
        let exposed = unsafe {
            wgpu_hal::gles::Adapter::new_external(loader, wgpu_types::GlBackendOptions::default())
        }
        .expect(
            "cloud_chat_gpu_pane::render: failed to create wgpu-hal GLES adapter from GTK's external GL context",
        );

        let required_limits = wgpu_types::Limits {
            max_non_sampler_bindings: 2048,
            ..Default::default()
        };
        let open_device = unsafe {
            exposed
                .adapter
                .open(exposed.features, &required_limits, &Default::default())
        }
        .expect("cloud_chat_gpu_pane::render: failed to open wgpu-hal GLES device");

        // `flags` deliberately overridden to `empty()` instead of taking
        // `new_without_display_handle()`'s own default --
        // that default is `InstanceFlags::from_build_config()`, which includes
        // `VALIDATION` in every debug build. `VALIDATION` is what makes wgpu-hal's
        // GLES backend call `eglDebugMessageControlKHR`, registering a *process-wide*
        // EGL debug callback (see wgpu-hal's `gles/egl.rs`) that logs every EGL
        // diagnostic on the default display -- not just this instance's own, but
        // GTK/glycin's unrelated EGL calls too, which is the confirmed source of the
        // constant `[ERROR wgpu_hal::gles::egl] EGL 'eglSwapInterval' ...
        // EGL_BAD_SURFACE` log spam (verified live: bursts occurred during glycin
        // icon loading with zero Cloud Chat panes open, so unrelated to this instance's
        // own render path). This `instance` is only ever used for
        // `create_adapter_from_hal` below -- the real adapter/device are hand-wired
        // from GTK's external GL context via `Adapter::new_external`/`open_device`
        // above, entirely bypassing this instance's own validation layer -- so
        // dropping `VALIDATION` here loses nothing this codepath ever used.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            flags: wgpu::InstanceFlags::empty(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = unsafe { instance.create_adapter_from_hal::<wgpu_hal::api::Gles>(exposed) };
        let (device, queue) = unsafe {
            adapter.create_device_from_hal::<wgpu_hal::api::Gles>(
                open_device,
                &wgpu::DeviceDescriptor {
                    required_limits,
                    ..Default::default()
                },
            )
        }
        .expect(
            "cloud_chat_gpu_pane::render: failed to create wgpu Device/Queue from external GLES adapter",
        );

        // GL's own default framebuffer is natively RGBA (unlike Vulkan/D3D/
        // Metal swapchains, which commonly prefer BGRA) -- Bgra8Unorm was
        // Phase A/B's format for a real wgpu::Surface swapchain and does not
        // apply here.
        let surface_format = wgpu::TextureFormat::Rgba8Unorm;

        Self {
            compositor: Compositor::new(device, queue, surface_format),
            surface_format,
            size: initial_size,
        }
    }

    /// Called from the GLArea's own `resize` signal (fires when GTK's
    /// widget layout actually changes its allocated size) -- not from a
    /// raw native `WindowEvent::Resized` flood the way Phase A/B's
    /// per-pane `winit::Window` needed `RESIZE_DEBOUNCE` to coalesce.
    /// Normal GTK widget layout, not a second OS window being fought with
    /// the window manager -- if manual verification shows this firing at a
    /// similarly pathological rate, a debounce can be reintroduced here, but
    /// there is no evidence yet that it's needed.
    pub fn resize(&mut self, new_size: (u32, u32)) {
        if new_size.0 > 0 && new_size.1 > 0 {
            self.size = new_size;
        }
    }

    /// The `GLArea`'s physical pixel size as of the last `resize`.
    /// `pane_host.rs` reads it to reset the GL viewport after `render`.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// Composites every open pane's current CEF paint texture into its own
    /// `glViewport`/scissor-scoped region of GTK's `GLArea` framebuffer, in
    /// one render pass. `layout` is `PaneLayoutState`'s live contents --
    /// fractions (0..1) of the whole window's content area, unchanged
    /// semantics from the old per-window `sync_to` design (see
    /// `commands::cloud_chat_pane::PaneRectFraction`'s own doc) -- multiplied
    /// here against `self.size` (the GLArea's own physical pixel size,
    /// which already *is* the window's content area, since the GLArea fills
    /// it) instead of against a `PhysicalRect` obtained from
    /// `window.inner_position()`/`inner_size()` the old design needed and
    /// that's confirmed broken on Wayland. A pane with no reported layout
    /// yet is skipped, not drawn at a placeholder position -- matches the
    /// old design's same choice (see main.rs's prior `MainEventsCleared`
    /// handler).
    ///
    /// Renders into GTK's OWN current draw framebuffer (via
    /// `wgpu_hal::gles::Texture::default_framebuffer`), not a `wgpu::Surface`
    /// -- there is no swapchain here, GTK already owns presentation for this
    /// widget. The caller (pane_host.rs's `GLArea::render` signal handler)
    /// is responsible for capturing the real bound framebuffer id via a raw
    /// GL call *before* calling this, and explicitly rebinding it
    /// afterward -- confirmed this session that wgpu-hal's own internal
    /// calls silently rebind to their own scratch target, so GTK would
    /// otherwise composite from the wrong framebuffer once this returns.
    /// `popup_layout` is the analogous live-fraction map for open popups
    /// (items.id=234), keyed by the *parent* pane's `PaneKey` -- drawn in a
    /// second pass after every pane's own texture, so a popup always paints
    /// on top of its parent (no depth buffer exists here; draw order is
    /// submission order).
    /// `target_fbo`: the GL framebuffer GTK's `GLArea` is actually bound to
    /// at the moment `render` signal fired (captured via
    /// `GL_DRAW_FRAMEBUFFER_BINDING`, pane_host.rs's `connect_render`
    /// handler). items.id=257 root cause (2026-08-28): `wgpu_hal::gles::
    /// Texture::default_framebuffer()` unconditionally targets GL
    /// framebuffer 0 (confirmed by reading wgpu-hal's own source --
    /// `ResetFramebuffer { is_default: true }` always does
    /// `bind_framebuffer(DRAW_FRAMEBUFFER, None)`, i.e. FBO 0) -- but this
    /// app's `GtkGLArea` (GTK3, this Wayland/GLES setup) renders into its
    /// OWN internal FBO (confirmed live: framebuffer 3, never 0). Every
    /// pane composite was silently drawn into FBO 0, which nothing ever
    /// presented -- Cloud Chat panes have never been visible as a result. Fixed
    /// by wrapping `target_fbo` directly via wgpu-hal's
    /// `TextureInner::ExternalNativeFramebuffer` (built for exactly this:
    /// "Useful when the framebuffer to draw to has a non-zero framebuffer
    /// ID") instead of assuming 0. Falls back to `default_framebuffer()`
    /// only if `target_fbo` is `None`/0 (e.g. a GTK/backend combination
    /// that genuinely does use FBO 0), so this isn't a Wayland-only fix.
    pub fn render(
        &mut self,
        layout: &HashMap<PaneKey, PaneRectFraction>,
        popup_layout: &HashMap<PaneKey, PaneRectFraction>,
        target_fbo: Option<u32>,
    ) {
        self.compositor.ingest_pending();

        let hal_texture = match target_fbo.and_then(std::num::NonZeroU32::new) {
            Some(fbo) => {
                let mut tex = wgpu_hal::gles::Texture::default_framebuffer(self.surface_format);
                tex.inner = wgpu_hal::gles::TextureInner::ExternalNativeFramebuffer {
                    inner: glow_for_wgpu_hal::NativeFramebuffer(fbo),
                };
                tex
            }
            None => wgpu_hal::gles::Texture::default_framebuffer(self.surface_format),
        };
        let target = unsafe {
            self.compositor
                .device()
                .create_texture_from_hal::<wgpu_hal::api::Gles>(
                    hal_texture,
                    &wgpu::TextureDescriptor {
                        label: Some("cloud_chat_gpu_pane GLArea default framebuffer"),
                        size: wgpu::Extent3d {
                            width: self.size.0,
                            height: self.size.1,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: self.surface_format,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[],
                    },
                    // GTK's default framebuffer already holds whatever was
                    // there from the last frame (or the compositor's own
                    // initial clear) -- COLOR_TARGET, not UNINITIALIZED,
                    // matches this render pass's own use of it (a color
                    // attachment we clear ourselves via LoadOp::Clear below,
                    // not a texture wgpu needs to treat as needing its content
                    // preserved/validated from an unknown prior state).
                    wgpu_types::TextureUses::COLOR_TARGET,
                )
        };
        let view = target.create_view(&wgpu::TextureViewDescriptor {
            label: Some("cloud_chat_gpu_pane GLArea framebuffer view"),
            format: Some(self.surface_format),
            ..Default::default()
        });

        // GL counts viewport y from the bottom.
        self.compositor
            .draw_into(&view, self.size, layout, popup_layout, true);
    }
}

/// `info`'s plane fds have already been `dup()`'d by the capturing
/// callback -- CEF's raw `AcceleratedPaintInfo::planes[i].fd` is not owned,
/// it references a buffer CEF's renderer process may recycle the instant
/// the callback returns -- so this wraps independent copies, valid until
/// `Drop` closes them. `DmaBufImporter`'s own Vulkan import path
/// (`osr_texture_import/dmabuf.rs`) `dup()`s its own copy right before
/// handing it to the driver rather than taking ownership of what we pass
/// in, so our copies stay ours to close after `import_texture()` returns,
/// success or failure alike.
///
/// A separate newtype, not a `Drop` impl directly on `PendingPaint`
/// itself: Rust forbids moving fields out of a value whose *own* type
/// implements `Drop` (E0509), which `resolve_bind_group`'s `match paint {
/// .. }` needs to do for both variants. Moving this newtype out whole (its
/// own fields are never individually destructured) has no such
/// restriction.
pub(crate) struct DupedAcceleratedPaintInfo {
    pub(crate) info: cef::AcceleratedPaintInfo,
}

impl Drop for DupedAcceleratedPaintInfo {
    fn drop(&mut self) {
        let plane_count = (self.info.plane_count as usize).min(self.info.planes.len());
        for plane in &self.info.planes[..plane_count] {
            if plane.fd >= 0 {
                unsafe {
                    libc::close(plane.fd);
                }
            }
        }
    }
}

/// Duplicates every populated plane's fd in `info` (`0..info.plane_count`,
/// not just plane 0 -- multi-plane DRM formats like NV12 populate more)
/// into a fresh, independently-owned `AcceleratedPaintInfo`, safe to stash
/// past the end of the CEF callback that received the original borrow. On
/// a `dup()` failure partway through, closes whatever was already dup'd
/// and returns `None` -- the frame is dropped, the same degradation CEF's
/// own paint cadence already tolerates (the next paint simply overwrites).
///
/// Checks `SharedTextureHandle::new(info)` for `Unsupported` up front and
/// bails before touching any fd -- pre-refactor behavior, restored: this
/// used to be the first thing `on_accelerated_paint` checked, before ever
/// calling `import_texture`. Without this check here, an unsupported
/// platform would still pay a full dup()+close() of every plane every
/// frame only to have `resolve_bind_group`'s `import_texture` reject it
/// later with a generic import-failure log line.
pub(crate) fn capture_accelerated_paint(
    info: &cef::AcceleratedPaintInfo,
) -> Option<DupedAcceleratedPaintInfo> {
    use cef::osr_texture_import::shared_texture_handle::SharedTextureHandle;
    if let SharedTextureHandle::Unsupported = SharedTextureHandle::new(info) {
        log::warn!(
            "cloud_chat_gpu_pane::render: platform does not support accelerated OSR painting"
        );
        return None;
    }

    let mut owned = info.clone();
    let plane_count = (owned.plane_count as usize).min(owned.planes.len());
    for i in 0..plane_count {
        let dup_fd = unsafe { libc::dup(owned.planes[i].fd) };
        if dup_fd < 0 {
            log::error!(
                "cloud_chat_gpu_pane::render: items.id=312: dup() failed capturing accelerated \
                 paint plane {i}/{plane_count}, errno={}",
                std::io::Error::last_os_error()
            );
            for plane in &owned.planes[..i] {
                unsafe {
                    libc::close(plane.fd);
                }
            }
            return None;
        }
        owned.planes[i].fd = dup_fd;
    }
    Some(DupedAcceleratedPaintInfo { info: owned })
}
