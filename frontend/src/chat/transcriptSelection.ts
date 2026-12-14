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

interface DocumentLike {
  addEventListener(type: string, listener: () => void): void
  removeEventListener(type: string, listener: () => void): void
  getSelection(): SelectionLike | null
}

/** The one test for "this selection includes transcript content", shared with
 *  the copy review (items.id=416): the range intersects the message list, so a
 *  selection spanning the transcript and anything else counts. */
export function selectionTouches(list: object | null, selection: SelectionLike | null): boolean {
  if (!list || !selection || selection.rangeCount === 0 || !selection.toString()) return false
  return selection.getRangeAt(0).intersectsNode(list as never)
}

// mouseup and keyup repeat the report at the end of a gesture: the webview may
// take PRIMARY after the last selectionchange.
const EVENTS = ['selectionchange', 'mouseup', 'keyup'] as const

/** Calls `report` whenever the document's selection includes transcript
 *  content. Returns the function that stops watching. */
export function watchTranscriptSelection(
  doc: DocumentLike,
  getList: () => object | null,
  report: () => void,
): () => void {
  const check = () => {
    if (selectionTouches(getList(), doc.getSelection())) report()
  }
  for (const type of EVENTS) doc.addEventListener(type, check)
  return () => {
    for (const type of EVENTS) doc.removeEventListener(type, check)
  }
}
