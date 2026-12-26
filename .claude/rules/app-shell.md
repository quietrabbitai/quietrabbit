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
