---
paths:
  - "frontend/src/chat/transcriptSelection.ts"
  - "frontend/src/chat/transcriptDragOut.test.ts"
  - "frontend/src/copyReview/useCopyGestures.ts"
  - "frontend/src/library/LibraryPane.tsx"
  - "frontend/src/chat/ChatPane.tsx"
  - "src-tauri/src/primary_selection.rs"
---

## Saved text and the Linux PRIMARY selection (items.id=1035, 498, M-15)
- Selecting text offers it to other apps through PRIMARY (middle-click paste) with no copy event, so the
  copy review never sees it. useCopyGestures reports every selection that intersects a guarded element
  (the copy review's own test) to release_primary_selection, which clears PRIMARY only when a window of
  this app owns it. Guarded: the chat transcript list and the Library's document text (items.id=498).
- Guarded elements only, never the whole app (Jason): releasing PRIMARY makes WebKitGTK drop the selection in
  a text box. Text typed in a box stays on PRIMARY.
- The release collapses a selection in page text too (seen on WebKitGTK 2.54.4, KDE Wayland; not every
  time: the first release after a page load and a release of a restored selection did not). Without a
  fix the drag or double-click highlight vanishes on release. The watcher puts it back (items.id=1035,
  second commit): on selectionchange, if the selection it kept is now collapsed and its nodes are still in
  the document, setBaseAndExtent restores it, ONCE per gesture (setting it makes WebKit write PRIMARY
  again, so the next release is reported again). Only a selection the press CHANGED is kept: a press
  records the selection ends, and a click inside a highlight (which WebKit dismisses after mouseup)
  keeps nothing, so the user's dismissal stands. A blur drops what is kept. Mutations are in
  transcriptSelection.test.ts.
- Not verified: a context-menu Select All in a release build (a menu that swallows the mouseup would hold
  reports until the next mouseup, keyup or blur), Ctrl+C on a restored selection through the copy review,
  X11/XWayland, Windows, macOS.
- Ownership: gdk selection_owner_get returns a foreign window for another app's selection on X11 and
  none for it on Wayland. The GDK owner-change event carries no owner on Wayland, so do not guard on it.
- Report only once no mouse button or key is held (handoff 9): releasing PRIMARY on each selectionchange
  of a drag reset the drag on Wayland/WebKitGTK. Every mouseup and keyup reports; a selectionchange
  with nothing held (double-click's word, menu Select All) reports at once; window blur clears what
  is held. Keyed by `code`, not `key`, so Shift+A let go in either order clears.
- The release comes after the selection is made. Seen on KDE Wayland: Klipper did not record the
  transcript selection. Under XWayland the emptied PRIMARY was filled again with the clipboard's own
  content (not the selection).
- release_primary_selection is a sync command (GTK main thread) with no session check.
