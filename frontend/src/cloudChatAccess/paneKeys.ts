// items.id=1026: what a Cloud Chat hit layer sends CEF for one DOM key event.
// PaneHitLayer and PopupHitLayer both use it, so a pane and its popup type alike.
//
// CEF inserts text from a Char event, not from the key-down: a key with no Char
// (which Enter used to be) reaches the page's keydown handlers and then does
// nothing, so no line break and no form submit.
//
// Dead keys and input methods are items.id=1076: their events are composing
// ones, which send nothing here; paneText.ts sends what they compose.

import type { ZoomDirection } from '../bindings.ts'

export interface PaneKeyboardEvent {
  key: string
  keyCode: number
  /** The physical key, for the page's `event.code` (items.id=1076). */
  code: string
  isComposing: boolean
}

export interface PaneKeyStroke {
  type: 'RawKeyDown' | 'Char' | 'KeyUp'
  keyCode: number
  code: string
  /** One UTF-16 code unit, 0 for none. */
  character: number
}

const ENTER = 13
/** `keyCode` of a key-down an input method has taken. */
const IME_KEY_CODE = 229

/** The text a key types: Enter's carriage return, or a key that is one
 *  character. A named key ('Shift', 'F1', 'Dead') types nothing. */
function typedText(e: PaneKeyboardEvent): string {
  if (e.key === 'Enter') return '\r'
  return Array.from(e.key).length === 1 ? e.key : ''
}

function isComposing(e: PaneKeyboardEvent): boolean {
  return e.isComposing || e.keyCode === IME_KEY_CODE
}

export function keyDownStrokes(e: PaneKeyboardEvent): PaneKeyStroke[] {
  if (isComposing(e)) return []
  const text = typedText(e)
  // A character outside the BMP is two code units: no key-down carries it, and
  // it takes one Char each.
  const pair = text.length === 2
  const strokes: PaneKeyStroke[] = [
    { type: 'RawKeyDown', keyCode: e.keyCode, code: e.code, character: e.key.length === 1 ? e.key.charCodeAt(0) : 0 },
  ]
  for (let i = 0; i < text.length; i += 1) {
    const keyCode = e.key === 'Enter' ? ENTER : pair ? 0 : e.keyCode
    strokes.push({ type: 'Char', keyCode, code: e.code, character: text.charCodeAt(i) })
  }
  return strokes
}

export function keyUpStrokes(e: PaneKeyboardEvent): PaneKeyStroke[] {
  if (isComposing(e)) return []
  return [{ type: 'KeyUp', keyCode: e.keyCode, code: e.code, character: e.key.length === 1 ? e.key.charCodeAt(0) : 0 }]
}

/** items.id=364: Ctrl+=/Ctrl+-/Ctrl+0 are intercepted here rather than
 *  forwarded to CEF as ordinary keys -- a Chrome-runtime CEF browser has no
 *  window chrome of its own to bind these as a zoom accelerator (that's
 *  normally a browser-UI concern), so this app applies the zoom itself via
 *  `adjustPaneZoom` (see `ZoomDirection`'s own doc, commands/cloud_chat_pane.rs).
 *  `'='`/`'+'` both map to zoom-in since the physical key that types '+' on
 *  a US layout requires Shift, and browsers report that combo's `e.key` as
 *  `'+'`, not `'='`. */
export function zoomDirectionForKey(e: { ctrlKey: boolean; key: string }): ZoomDirection | null {
  if (!e.ctrlKey) return null
  switch (e.key) {
    case '=':
    case '+':
      return 'In'
    case '-':
      return 'Out'
    case '0':
      return 'Reset'
    default:
      return null
  }
}
