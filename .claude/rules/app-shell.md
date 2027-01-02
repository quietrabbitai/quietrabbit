---
paths:
  - "frontend/src/App.tsx"
  - "frontend/src/main.tsx"
  - "frontend/src/ErrorBoundary.tsx"
  - "frontend/src/lib/contextMenu.ts"
  - "src-tauri/src/cloud_chat_gpu_pane/linux/webview_fixes.rs"
  - "frontend/src/chat/heldSends.ts"
  - "frontend/src/library/**"
  - "src-tauri/src/commands/library.rs"
  - "frontend/src/navShell/YourFocuses.tsx"
  - "frontend/src/navShell/focusList.ts"
  - "frontend/src/navShell/FocusSettingsControls.tsx"
---

## Small screen rules (items.id=1088)
- MESSAGE BOX (chat/heldSends.ts). A refused message goes ABOVE what the box holds, and only while the
  Persona it was sent from is shown; unedited, it leaves the box again on a Persona change (typed text
  follows, decisions.id=1016). Every change of the box goes through this module.
- RIGHT-CLICK (release builds). The webview's edit menu only on an enabled, writable text input or
  textarea; blocked everywhere else (items.id=542). The page blocks (lib/contextMenu.ts) and Linux fills
  (webview_fixes.rs menu_entries), and BOTH are needed: after preventDefault WebKitGTK still sends
  `context-menu`, with an EMPTY menu and the hit test and place of the last menu it did allow. An empty
  proposed menu gets no entry. No Copy outside those boxes (copy review). Only real clicks on a release
  build show this (a debug build has the page block off).
- RENDER ERROR. ErrorBoundary wraps App. createRoot's error callbacks log one fixed line: never an error
  object or message, which can hold personal text. Its window.location.reload() is the one allowed use of
  `location` (noUntrustedMarkup.test.ts).
- LIBRARY NAMES (library/documentName.ts). File name, else the first words of the request, else of the text,
  else "Untitled"; never output_type. The request is OutputInfo.request_snippet, read on each call from
  messages.db (the user turn before the reply of the output's run, "Continue" skipped). Personal text:
  never stored or logged.
- LIBRARY IMPORT. An import that ends after its selection was left reports above the list (same Persona)
  and re-lists the view now shown (importOutcome.ts importReport).
- IMPORT NEW VERSION goes into OutputInfo.home_focus_id (commands/library.rs visibility_focus_id: the run's
  Focus for a document made here, focus_slug for an import), so a new version is hidden with its Focus.
- LIBRARY PANELS (items.id=1098). Library's screen scrolls, not its list, so nothing for a chosen row is
  drawn after the list. An open document takes the list's place (the list stays mounted, hidden) with a
  pinned Close bar that also holds the copy notice; export, import and the copy notice stand in the row's
  item, inside BroughtIntoView. A panel's place is checked in a browser: a source test cannot see it.
- YOUR FOCUSES (items.id=580 with 400, decisions.id=1052). A Library view, one Persona at a time: a flat list
  (focusList.ts) whose rows open FocusSettingsPane in place. ONE setting, max_permitted_tier, shown as "Where
  this Focus can send things"; its old name stands in no message. privacy_tier has no control until
  items.id=446, and a save sends null for it. A settings row whose id is no Focus is left out (cloud-chat: no
  code acts on its ceiling, the copy review's target tier is 1), and so are the two Focuses whose online steps
  stop a run at "Local only" (focusList.ts NOT_OFFERED_YET). A loosening always asks. Only what the Focus
  can use is offered, and the backend says what (get_focus_settings usable_values): up to its own limit
  (lifecycle.rs shipped_focus_limit, the stricter of manifest and shipped file); one value alone shows a
  sentence and no choice. Quiet Rabbit Chat's setting is the web search choice (is_web_search_choice,
  detect.rs OFFER_VALUES), a checkbox under the sentence. A stored value may be wider: it is shown as the last
  usable one, not rewritten and not refused (decisions.id=891 writes it).
