---
paths:
  - "src-tauri/src/cloud_chat_gpu_pane/**"
  - "src-tauri/src/commands/cloud_chat_pane.rs"
---

## What a Cloud Chat pane may leave behind (items.id=1025)
- A paint or selection CEF delivers after a pane or popup closes is dropped: the caches are gated by a
  per-handler generation (cache_gate.rs). Every close path calls render::forget_pane or forget_popup,
  a popup closing itself included.
- Log lines carry a page's host only (log_host), never its path or query. A source scan in
  nav_hosts.rs enforces it.
- Popup loads record their origins under the parent pane. An origin is forgotten only once the clear
  that covered it is confirmed. A pane lists at most 512 origins; the rest are counted and logged, not
  cleared.
- Pane and popup clients swallow page console messages; release builds write no Chromium log, and a
  debug build's log stays in the profile.
- Topics is off (feature and preference) and WebRTC uses the default public interface only.
  Third-party cookies are left on: some sign-ins need them.
