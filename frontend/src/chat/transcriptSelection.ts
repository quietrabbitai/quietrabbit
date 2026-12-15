// Which selections belong to the transcript, and the watch that reports them.
//
// M-15 (items.id=1035): on Linux, selecting text offers it to other apps
// through the PRIMARY selection (middle-click paste). No `copy` event fires,
// so the copy review never sees it. Each transcript selection is reported to
// the backend, which gives PRIMARY up (src-tauri/src/primary_selection.rs).
// Only the transcript, so a selection in a text box is left alone.
// Releasing PRIMARY can also make the webview drop the highlight; see
// watchTranscriptSelection, which puts it back.

// Only what is used of the DOM types: the test files are type-checked without
// the DOM library.
interface SelectionLike {
  rangeCount: number
  isCollapsed: boolean
  anchorNode: unknown
  anchorOffset: number
  focusNode: unknown
  focusOffset: number
  toString(): string
  getRangeAt(index: number): { intersectsNode(node: never): boolean }
  setBaseAndExtent(anchor: never, anchorOffset: number, focus: never, focusOffset: number): void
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
//
// Releasing PRIMARY can collapse the webview's selection (seen on WebKitGTK
// 2.54, Wayland: the highlight vanished as the button was let go). The
// selection is remembered at each report and put back if it collapses before
// the next button or key press. Putting it back offers it on PRIMARY again,
// which its own selectionchange reports. It is put back once per gesture, so
// a release that collapses it again cannot loop. Only a selection this press
// made or changed is put back: a click inside a selection dismisses it after
// its mouseup, and that must stay dismissed.
const EVENTS = ['selectionchange', 'mousedown', 'mouseup', 'keydown', 'keyup'] as const

type Kept = Pick<SelectionLike, 'anchorNode' | 'anchorOffset' | 'focusNode' | 'focusOffset'>

function ends(selection: SelectionLike): Kept {
  const { anchorNode, anchorOffset, focusNode, focusOffset } = selection
  return { anchorNode, anchorOffset, focusNode, focusOffset }
}

function sameEnds(a: Kept | null, b: Kept): boolean {
  return (
    a !== null &&
    a.anchorNode === b.anchorNode &&
    a.anchorOffset === b.anchorOffset &&
    a.focusNode === b.focusNode &&
    a.focusOffset === b.focusOffset
  )
}

// False once the message list has re-rendered the node away.
function inDocument(node: unknown): boolean {
  return (node as { isConnected?: boolean } | null)?.isConnected === true
}

/** Calls `report` whenever the document's selection includes transcript
 *  content, once no mouse button or key is held, and puts the selection back
 *  if the release collapsed it. `win` (the window) clears what is held when it
 *  loses focus. Returns the function that stops watching. */
export function watchTranscriptSelection(
  doc: DocumentLike,
  getList: () => object | null,
  report: () => void,
  win?: TargetLike,
): () => void {
  let mouseHeld = false
  const keysHeld = new Set<string>()
  let kept: Kept | null = null
  let putBack = false
  // The selection as it was when the last button or key went down.
  let atPress: Kept | null = null
  const newGesture = () => {
    kept = null
    putBack = false
    const selection = doc.getSelection()
    atPress = selection ? ends(selection) : null
  }
  const check = () => {
    const selection = doc.getSelection()
    if (!selection || !selectionTouches(getList(), selection)) return
    if (!putBack && !sameEnds(atPress, ends(selection))) kept = ends(selection)
    report()
  }
  // Whether the collapse of a released selection was just undone.
  const restore = (): boolean => {
    const selection = doc.getSelection()
    if (!kept || !selection?.isCollapsed) return false
    const { anchorNode, anchorOffset, focusNode, focusOffset } = kept
    kept = null
    if (!inDocument(anchorNode) || !inDocument(focusNode)) return false
    putBack = true
    selection.setBaseAndExtent(anchorNode as never, anchorOffset, focusNode as never, focusOffset)
    return true
  }
  const onEvent = (event: EventLike) => {
    switch (event.type) {
      case 'mousedown':
        mouseHeld = true
        newGesture()
        return
      case 'keydown':
        keysHeld.add(event.code ?? '')
        newGesture()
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
        check()
        // Nothing is put back once the window has lost focus.
        kept = null
        return
      case 'selectionchange':
        if (restore() || mouseHeld || keysHeld.size > 0) return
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
