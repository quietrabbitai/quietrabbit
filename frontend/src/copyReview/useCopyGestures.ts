// The guards on an element that shows saved text (items.id=416, 498), so that
// selected text leaves only through the copy review:
//  - the native copy event (Ctrl+C / right-click copy) is intercepted;
//  - dragging the text into another window is refused (no copy event fires);
//  - the Linux PRIMARY selection (middle-click paste) is given up
//    (chat/transcriptSelection.ts).
// Returns the onDragStart handler the element must carry.
import { useEffect, useRef, type DragEvent } from 'react'
import { commands } from '../bindings'
import { selectionTouches, watchTranscriptSelection } from '../chat/transcriptSelection'

const blockDrag = (e: DragEvent) => {
  e.preventDefault()
}

export function useCopyGestures(
  getElement: () => Element | null,
  onCopy: (text: string, range: Range, element: Element) => void,
) {
  const getElementRef = useRef(getElement)
  const onCopyRef = useRef(onCopy)
  useEffect(() => {
    getElementRef.current = getElement
    onCopyRef.current = onCopy
  })

  useEffect(
    () =>
      watchTranscriptSelection(
        document,
        () => getElementRef.current(),
        () => void commands.releasePrimarySelection(),
        window,
      ),
    [],
  )

  // items.id=547: the listener is on `document`, never on the element. A
  // native `copy` event targets the FOCUSED element, not the selection's own
  // container, so an element-bound onCopy silently never fires. Relevance is
  // whether the selection Range intersects the element; a copy anywhere else
  // (including out of an input, whose selection window.getSelection() cannot
  // see) is left completely alone. Strictly reactive to a copy gesture: never
  // a poll, never navigator.clipboard.readText().
  useEffect(() => {
    const handleCopy = (e: ClipboardEvent) => {
      // One review per copy: a selection over two guarded elements on one
      // screen (items.id=1087) is taken by the first, whole.
      if (e.defaultPrevented) return
      const element = getElementRef.current()
      if (!element) return
      const selection = window.getSelection()
      if (!selection || !selectionTouches(element, selection)) return
      const text = selection.toString()
      const range = selection.getRangeAt(0)
      e.preventDefault() // synchronous, before any async work
      onCopyRef.current(text, range, element)
    }
    document.addEventListener('copy', handleCopy)
    return () => document.removeEventListener('copy', handleCopy)
  }, [])

  return blockDrag
}
