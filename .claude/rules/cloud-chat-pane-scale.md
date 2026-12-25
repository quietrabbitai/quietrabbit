---
paths:
  - "src-tauri/src/cloud_chat_gpu_pane/pane_scale.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/pane_host.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/render.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/platform.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/linux/**"
  - "src-tauri/src/commands/cloud_chat_pane.rs"
  - "frontend/src/cloudChatAccess/PaneHitLayer.tsx"
  - "frontend/src/cloudChatAccess/PopupHitLayer.tsx"
  - "frontend/src/cloudChatAccess/paneScaleWatch.ts"
  - "frontend/src/navShell/CloudChatAccessPane.tsx"
---

## Cloud Chat pane scale (items.id=1006, Linux host)

### The two sizes
- CEF's `view_rect` is the pane's rect in GLArea **physical pixels** (GTK
  logical size x `scale_factor()`), and the paint buffer comes back at exactly
  that size (items.id=328). These are "view coordinates": mouse events, popup
  rects and context-menu positions use them.
- `k`, the pane scale, is view pixels per CSS pixel of QR's own webview. Page
  zoom, input and popup size follow it. Never use `scale_factor()` for those.
- A new popup is placed and sized inside the view size too (items.id=1026). It
  was given the GLArea's logical size, so at `scale_factor()` 2 the rect was a
  fraction of half the area and the popup came out twice too large.

### What does not work (measured on CEF 156.0.15, Chromium 156.0.8078.80)
- **GetScreenInfo's device scale factor has no effect** on this off-screen
  path. CEF asked, was given 2.0, and the paint buffer stayed at the view size
  with the page's `devicePixelRatio` at 1; `--force-device-scale-factor=2`
  changed nothing. Why is not established (CEF's source reads as if the buffer
  should be scaled). Neither handler implements it, so CEF uses 1.0, and a
  paint at a size `view_rect` never reported is warned once per handler.
- **A zoom level set at browser creation is dropped.** Chromium keeps page
  zoom per host; `ZoomController` stores nothing while the committed URL is
  empty (components/zoom/zoom_controller.cc). This lost the old default zoom,
  and with the point above made pages render at 1/`k` size.

### Where `k` comes from
QR's webview `devicePixelRatio`, sent with every `set_pane_layout`. Before
the first report `current_scale` falls back to `scale_factor()`.
`watchDevicePixelRatio` re-reports on a change with no size change; it is armed
only while the pane layout effect has a content body (a pane is showing).
Measured on KDE, webview value and `scale_factor x gtk-xft-dpi / 96` equal:

| Display setting | Native Wayland | XWayland |
|---|---|---|
| 100% | 1 | 1 |
| 110% | 2 | 1.1 (GTK's factor is 1) |
| 200% | 2 | 2 |

GTK3 cannot report a fraction on Wayland (125% and 150% also give 2). Sizing
does not need it: the pane only has to match QR's own UI, and the compositor
scales both. The fraction affects sharpness only (items.id=354, 357).
A desktop text-size setting changes `k` only if it changes the webview value.

### Page zoom
CEF is given `user level + ln(k)/ln(1.2)`, clamped to factors 0.25 to 5.0
(`kMinimum/kMaximumBrowserZoomFactor`, page_zoom.cc; the renderer clamps, the
browser-side `SetZoomLevel` does not). `PaneState.zoom_level` is the user level
only. `PaneManager::apply_zoom` is the one place that sets zoom: after a main
frame of a pane or its popup starts or finishes loading, and for every pane
when `k` changes. A popup takes its pane's user level (they can share a host).
`DEFAULT_ZOOM_LEVEL` is 0 (100%, same CSS pixel as QR's UI); Ctrl+0 returns
to it. A step stops at what can be shown, so the user range is 33% to 299% at
`k`=1 and 33% to 250% at `k`=2 (it narrows once `5/k` is under 299%).
The popup's load handler gets only the page-loaded sender. Never give it the
popup-close one.

### Platform scope
Verified on KDE, native Wayland and XWayland. No decision says R1 supports X11
sessions; native Xorg is untested and unclaimed. XWayland is checked because
the AppImage's GTK hook sets `GDK_BACKEND=x11` (cef-packaging rule file).
`render.rs` and `pane_host.rs` are the shared half; `linux/` is the only
`PaneSurface` implementer (platform.rs, items.id=941), so all are still compiled
only on Linux (items.id=706). The shared half takes `k` from
`PaneSurface::pane_scale`. A Windows or macOS host (decisions.id=877, 933) has to
establish its own scale behaviour. tests/pane_boundary_gate.rs keeps GTK and GL
names out of the shared files.

### Re-checking
No test can see a page's size. On a change here or a CEF bump, on a real
display: open a pane, read the page over `--remote-debugging-port` (debug builds only) on a
throwaway data root, and check `devicePixelRatio` = `k` x 1.2^level and
`innerWidth x devicePixelRatio` = pane width; then a live scale or monitor
change, a click's `clientX/Y`, and a cross-host navigation. The QR session
signs out when idle, which closes the panes.

On CEF 158.0.7 (items.id=1049, native Wayland, `k`=2): the device scale factor
still has no effect (given 2.0 by a temporary `screen_info`, `devicePixelRatio`
stayed 2); the size checks held, across a cross-host navigation and through
Ctrl+=/-/0; page zoom limits unchanged in source. The live monitor change was
judged by eye only (no value change was recorded), XWayland was not run, and
the dropped creation-time zoom was not re-tested.
