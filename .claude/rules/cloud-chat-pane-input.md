---
paths:
  - "src-tauri/src/cloud_chat_gpu_pane/key_input.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/page_field.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/field_kind.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/pane_host.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/render.rs"
  - "src-tauri/tests/cef_popup_frames.rs"
  - "src-tauri/src/webview_preedit.rs"
  - "frontend/src/cloudChatAccess/PaneTextTarget.tsx"
  - "frontend/src/cloudChatAccess/paneText.ts"
  - "src-tauri/src/cloud_chat_gpu_pane/gl_loader.rs"
  - "src-tauri/src/cloud_chat_gpu_pane/linux/**"
  - "frontend/src/cloudChatAccess/paneKeys.ts"
  - "frontend/src/cloudChatAccess/inputQueue.ts"
  - "frontend/src/cloudChatAccess/popupSync.ts"
  - "frontend/src/cloudChatAccess/*HitLayer.tsx"
---

## Cloud Chat pane input and failures (items.id=1026, Linux host)

### Paste
- CEF runs its own Paste for a forwarded Ctrl+V RawKeyDown. It used to run as
  well as the items.id=547 `ime_commit_text` bridge, so text went in twice.
- key_input.rs names the chord. A paste chord is NOT forwarded at once: QR reads
  the system clipboard and inserts the text as plain text. With no text (an
  image) the held key or `paste()` goes to CEF, which is how image paste works.
  With no answer in 2 s the paste and the keys behind it are dropped.
- Right-click Paste takes the same path (the menu command is cancelled).
- A pending paste belongs to one target and that browser's generation. It is
  dropped if the target closes or is replaced, and never goes elsewhere. Keys
  typed while it waits are held and replayed after it.
- Clipboard text is never logged; a source scan in key_input.rs checks it.

### Keys
- paneKeys.ts turns a DOM key into strokes. Enter needs a `Char` with code 13,
  or there is no line break and no form submit. A character outside the BMP is
  one `Char` per UTF-16 unit. A composing key sends nothing: dead keys, IME and
  CJK are items.id=1076.
- Every forwarded input goes through inputQueue.ts's `sendInput`, one at a time,
  or two invokes can arrive out of order.
- A script (`execute_java_script`) is not ordered with keys and IME calls: a
  busy page runs input sent later first. tests/cef_key_input.rs therefore never
  reads after a fixed wait (items.id=1101): `js` waits for the script's answer,
  `value` for the answer to a last F24 key-up. A new step there does the same.

### Composed text (items.id=1076)
- Each pane and popup is typed into through hidden fields in QR's own webview (`PaneTextTarget`), so
  an input method has a real field. A pointer-down on the hit layer focuses one; `onMouseDown` there
  is prevented, or the webview takes the focus back. What their events send, and which has the
  keyboard, is `paneText.ts` ("Which field" below).
- wry switches preedit off on every webview. On X11 the composed text then
  stands only in the input method's window: no box or pane gets it and a click
  elsewhere loses it. `webview_preedit::restore_on_x11` switches it back on for
  QR's webview, X11 only; Fcitx's window still follows the cursor. A test page
  in bare WebKitGTK has preedit ON: it does not show this.
- Recorded order, WebKitGTK with Fcitx 5 (paneText.test.ts): the text is on
  `compositionend`; GTK's own dead keys end empty and then `insertText`; some
  punctuation is `insertText` with no composition. A click commits before
  `pointerdown`. `blur()` does not end a composition. Never empty the textarea
  mid-composition: the input method stops composing.
- A key-up goes to CEF only for a key-down that did, so the Enter or Escape
  that ends a composition never reaches the page.
- A pointer-down, a blur or a popup opening over a pane sends Finish for a
  composition still open, then ignores what the input method reports for it.
- `forward_pane_text`/`forward_popup_text` carry `text_input::TextInput` to
  CEF's IME calls (`key_input::send_text`), held behind a pending paste like
  keys.
- text_input.rs compiles on every platform (the commands and `PaneCommand`
  name it); key_input.rs is Linux-only and re-exports the two types.
- The textarea refuses the webview's edit menu (the Menu key would open it,
  items.id=1088 allowing it on any textarea).
- Every send goes through `Compositions::admit`: Chromium takes an empty
  composition, or a cancel, with none live to mean "delete the selection".
  tests/cef_key_input.rs shows it.
- Menu Paste cancels a live composition; a new popup finishes the pane's.
- Composed text is `Composed`, whose `Debug` prints none of it.
- `cloud-chat-caret` carries the last composed character's box in view pixels
  (provider id, popup flag, numbers); the textarea goes to its right edge
  divided by `devicePixelRatio`, and the input method's candidate window
  follows the textarea.
- xdotool in a nested Xwayland loses held modifiers (a focused div too): it
  cannot test chords.

### Kind of the focused box (items.id=1076)
- `cloud-chat-field-kind` (provider id, popup flag, `ordinary` or `sensitive`, `seq`) says what the
  focused box in the page is; `pane_field_kind` answers the same for a view mounted later. Of the two,
  the higher `seq` wins. A browser just made says `sensitive` at once: a view may still hold the last
  browser's `ordinary`, and a first password box would be no change.
- Sensitive: a password box, `autocomplete` current-password, new-password or one-time-code, a box
  that was a password box earlier in the page (the eye button), anything not editable, and unknown.
  A plain text or tel box that takes a code cannot be told apart.
- What the page process may read is a rule: cloud-chat-pane-privacy.md.
- CEF behaviour (158, tests/cef_field_kind.rs): the focus callback runs for cross-site frames, closed
  shadow roots and popups. It is silent when a focused box changes type, when the page is left, and
  when a focused cross-site frame is removed. The main frame's "nothing focused" can arrive after a
  child frame's box. A click in the box that already has the focus says nothing.
- The virtual-keyboard request cannot replace it: a password box and a text box both report DEFAULT.
- ACCEPTED LIMIT (Jason, 2026-12-26): a text box a script turns into a password box while it has the
  focus stays `ordinary` until the focus moves.

### Which field has the keyboard (items.id=1076)
- Ordinary: the textarea. Sensitive or unknown: a hidden `input type=password`. Where
  `pane_password_route` answers `off`: a bare element no input method works on; keys still reach the
  page, dead keys and Compose do not. Until both answers arrive it is the bare element.
- `off` means the GTK input method is `xim` or cannot be told (webview_preedit.rs). XIM carries no
  password mark: over it Fcitx composed Pinyin into a password box. The answer comes from a new
  GtkIMMulticontext, which chooses as the webview's does (seen for xim, fcitx, fcitx5, simple).
- Sensitive: no composing step goes to CEF, only the finished character. Fcitx reports a half-typed
  accent in a password box as a dot.
- A move is not a leave: held keys stay, a live composition is finished first, and only the field that
  has the keyboard is heard (Fcitx commits into the old one as it loses focus). A move to the textarea
  waits for a half-typed accent. A move takes the keyboard only if one of the three had it.
- A click never changes the kind: one in the box that already has the focus reports nothing.

### Frame pacing and popups inside popups (items.id=1076)
- A popup is paced by CEF (`render::configure_popup`), a pane by QR
  (`pump_begin_frames`). Never pace a popup from QR: one that navigated back
  into a renderer another page was using got no more frames, so a Google
  sign-in stayed white after its passkey step. tests/cef_popup_frames.rs
  reproduces it.
- A pane did not freeze on CEF 158 alone, beside another pane of its site, or
  moving between sites; it did beside its own same-site popup, which the app
  closes when the pane navigates.
- A popup opens no popup: CEF's default was a native window sharing the first
  popup's client. A new tab from a click still goes to the system browser.

### Redraw timer (items.id=1093)
- The pane host redraws every 16 ms only while a pane is open (`RedrawTimer`, pane_host.rs); with
  none, the main thread does not wake for Cloud Chat. Each redraw runs `tick` and the panes' begin
  frames, so a pane with no timer freezes.
- `RedrawTimer::pane_opened` is the only place the open-pane count goes up. Do not count a pane open
  any other way (a test scans for it).

### Right-click link (items.id=1093)
- A right-click on a link adds "Open {host} in your browser", first in the menu. Only what
  `nav_hosts::openable` accepts gets it (`ExternalLink::of`, the one gate). The page stays.
- The host is shown in ASCII (punycode). Past 71 characters the START is cut: one label, its dot and
  a suffix such as `.co.uk` always fit.
- The URL stays in Rust (never to the frontend) and is never logged: host only.
- `menu_choice` (pane_host.rs) is what an answered menu does; only the entry's own command opens.
  It is `MenuId::USER_FIRST`, never passed to CEF.
- A `NativeMenu` label is literal text: no platform may read `_` or `&` in it as a shortcut.
- A link that loads in the same page is unchanged; there is no "Copy link" (not in Release 1).

### Failures
- A missing libGLESv2 or libEGL, or a wgpu setup error or panic, in the GLArea's
  realize handler turns Cloud Chat off (`mark_pane_host_skipped`) and hides the
  GLArea. A panic there aborted the app.
- A pane is opened by `pane_host::open`, which reports back; a failed open is an
  error to the frontend.
- The panes outlive the pane view, so a new view asks `list_pane_popups`
  (popupSync.ts).

### Closing a browser nobody holds
- The close is posted to CEF's UI thread (`Dispose for cef::Browser`, render.rs). Closing inside
  `on_after_created` segfaults CEF 158: the browser is freed while it is still being created.
