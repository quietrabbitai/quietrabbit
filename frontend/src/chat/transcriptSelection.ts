// Which selections belong to the transcript, and the watch that reports them.
//
// M-15 (items.id=1035): on Linux, selecting text offers it to other apps
// through the PRIMARY selection (middle-click paste). No `copy` event fires,
// so the copy review never sees it. Each transcript selection is reported to
// the backend, which gives PRIMARY up (src-tauri/src/primary_selection.rs).
// Only the transcript: releasing PRIMARY also makes the webview drop the
// selection in a text box, while a selection in page text stays.

// Only what is used of the DOM types: the test files are type-checked without
// the DOM library.
interface SelectionLike {
  rangeCount: number
  toString(): string
  getRangeAt(index: number): { intersectsNode(node: never): boolean }
}

interface EventLike {
  type: string
  code?: string
  buttons?: number
}

interface TargetLike {
  addEventListener(type: string, listener: (event: EventLike) => void): void
  removeEventListener(type: string, listener: (event: EventLike) => void): void
}

interface DocumentLike extends TargetLike {
  getSelection(): SelectionLike | null
}

/** The one test for "this selection includes transcript content", shared with
 *  the copy review (items.id=416): the range intersects the message list, so a
 *  selection spanning the transcript and anything else counts. */
export function selectionTouches(list: object | null, selection: SelectionLike | null): boolean {
  if (!list || !selection || selection.rangeCount === 0 || !selection.toString()) return false
  return selection.getRangeAt(0).intersectsNode(list as never)
}

// A selection made by dragging or by holding keys is reported when the mouse
// button or key is let go, not on each selectionchange while it is held:
// releasing PRIMARY mid-drag reset the drag on Linux (Wayland, WebKitGTK),
// so a transcript drag-selection kept starting over. A selectionchange with
// no button or key held (a double-click's word after its mouseup, Select All
// from a menu) is still reported at once. mouseup and keyup also repeat the
// report at the end of every gesture: the webview may take PRIMARY after the
// last selectionchange.
const EVENTS = ['selectionchange', 'mousedown', 'mouseup', 'keydown', 'keyup'] as const

/** Calls `report` whenever the document's selection includes transcript
 *  content, once no mouse button or key is held. `win` (the window) clears
 *  what is held when it loses focus. Returns the function that stops
 *  watching. */
export function watchTranscriptSelection(
  doc: DocumentLike,
  getList: () => object | null,
  report: () => void,
  win?: TargetLike,
): () => void {
  let mouseHeld = false
  const keysHeld = new Set<string>()
  const check = () => {
    if (selectionTouches(getList(), doc.getSelection())) report()
  }
  const onEvent = (event: EventLike) => {
    switch (event.type) {
      case 'mousedown':
        mouseHeld = true
        return
      case 'keydown':
        keysHeld.add(event.code ?? '')
        return
      case 'mouseup':
        // Another button may still be held; `buttons` lists those left down.
        mouseHeld = (event.buttons ?? 0) !== 0
        break
      case 'keyup':
        keysHeld.delete(event.code ?? '')
        break
      case 'blur':
        // A button or key let go while the window is not focused sends no
        // up event here.
        mouseHeld = false
        keysHeld.clear()
        break
      case 'selectionchange':
        if (mouseHeld || keysHeld.size > 0) return
        break
    }
    check()
  }
  for (const type of EVENTS) doc.addEventListener(type, onEvent)
  win?.addEventListener('blur', onEvent)
  return () => {
    for (const type of EVENTS) doc.removeEventListener(type, onEvent)
    win?.removeEventListener('blur', onEvent)
  }
}
