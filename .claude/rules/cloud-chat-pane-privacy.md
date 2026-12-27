---
paths:
  - "src-tauri/src/cloud_chat_gpu_pane/**"
  - "src-tauri/src/commands/cloud_chat_pane.rs"
---

## What a Cloud Chat pane may leave behind (items.id=1025)
- A paint or selection CEF delivers after a pane or popup closes is dropped: the caches are gated by a
  per-handler generation (cache_gate.rs). Every close path calls render::forget_pane or forget_popup,
  a popup closing itself included.
- A browser travels from CEF to the pane host only through mailbox.rs: closing the pane or popup
  drops the receiver, which closes a browser already queued and one that arrives later (items.id=1026;
  a pane closed during creation left a hidden signed-in browser). Never a plain channel: a test scans
  for it. A popup asked for by a pane closed since is dropped.
- Log lines carry a page's host only (log_host), never its path or query. A source scan in
  nav_hosts.rs enforces it.
- Every frame of a pane or popup lists its origin before it loads (on_before_browse -> site_data::
  may_load, popups under the parent pane). One cap of 4096 origins across all panes: a frame whose new
  origin cannot be listed does not load. An origin is forgotten only once the clear that covered it is
  confirmed. Nothing else lists an origin before its load: listing at open time made every first open
  look like it had left-over data.
- Left-over data: origins still listed with no pane free to load are cleared before a new pane's first
  page (pane_host settle_first_loads). One clear at a time, through one waiting pane's browser; its
  answer releases or stops every waiting pane, and an unanswered clear (3 s) loads nothing. A pane
  that is holding or was refused does not count as using the data. Cookies are never part of a clear.
- A refused pane is reported (event `cloud-chat-pane-not-loaded`, and `list_unloaded_panes` for a view
  mounted later, items.id=1093). The view sends no layout for it, so its blank browser is not drawn over
  the message. "Try again" closes it and opens a new pane, which is held for its own clear: never load
  the page into the refused browser.
- Pane and popup clients swallow page console messages; release builds write no Chromium log, and a
  debug build's log stays in the profile.
- Topics is off (feature and preference) and WebRTC uses the default public interface only.
  Third-party cookies are left on: some sign-ins need them. A debug build blocks them with
  QR_CEF_BLOCK_THIRD_PARTY_COOKIES=1, for the sign-in test that must pass on ChatGPT, Claude and
  Gemini before any release change.
- Fixed 2026-12-14 (items.id=1025, CEF 158): both profile preferences were refused at startup with an
  empty error because the error out-parameter was `CefString::default()`, which the cef crate passes
  as NULL, and CEF's C API refuses a NULL required string before setting anything. Pass
  `bootstrap::out_string()` to every CEF out-parameter. Each preference is read back, and anything
  short of the value asked for is logged as an error. tests/cef_profile_preferences.rs checks both
  on real CEF. The BrowsingTopics feature switch is separate.

## What the page process may read (items.id=1076, Jason 2026-12-26)
page_field.rs is the only app code inside a provider page's process (qr-cef-helper; bootstrap.rs
registers it where the app is its own page process). RULE:
- It reads of the FOCUSED NODE only: whether it is an element, its form control type, its editable
  flag, and the attributes `autocomplete`, `id`, `name`. Never a value, text, markup, address, title,
  selection, bounds, another node or the document. It runs no script, changes nothing in the page and
  adds no listener.
- What leaves the page process is a message NAME (ordinary, sensitive, or left: this frame has no
  focused node, needed to drop a late answer), with no arguments. `id`, `name` and `autocomplete`
  never leave it and are never logged. The password boxes it remembers are held in memory and go with
  the page's script context.
- The app (field_kind.rs) trusts the word only to choose which hidden box is typed into. A page that
  has taken its process over can get wrong typing help in its own pane, and nothing else: no argument
  is read, a surface is fixed to its browser, only changes reach the frontend, at most 20 a second.
- Unknown is sensitive. A new main-frame page and an ended page process reset to it.
- ADDING A CALL to page_field.rs is a privacy decision: tests/pane_field_scan.rs lists every one.
  Never use the accessibility tree, DevTools or injected script to learn about a box: each hands over
  or exposes the page.

