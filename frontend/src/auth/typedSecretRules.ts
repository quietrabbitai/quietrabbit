// Pure rules for the boxes that take a secret (items.id=1076): what a paste
// puts into the recovery box, and what shows under a box. No React; covered by
// secretFields.test.ts.

// Every white space JavaScript knows (line breaks, tabs, the no-break and wide
// spaces), plus the next-line and zero-width ones it leaves out.
const GAPS = /[\s\u0085\u200b]+/gu

/** Pasted text with every run of line breaks, tabs and spaces made one plain
 *  space. A password box drops or keeps line breaks as the webview likes, so
 *  two words on two lines must not reach it as they are. */
export function joinPasted(text: string): string {
  return text.replace(GAPS, ' ')
}

/** The box after pasting over the selection `start`..`end`, and the caret.
 *  Pasted at the end or the start of a word with no space between, a space is
 *  added. A paste inside a word, or over part of one, is left as it is. */
export function pasteInto(value: string, start: number, end: number, pasted: string): { value: string; caret: number } {
  let text = joinPasted(pasted)
  // True past either end of the box too.
  const gap = (at: number) => at < 0 || at >= value.length || joinPasted(value[at]) === ' '
  if (text !== '') {
    if (!gap(start - 1) && gap(start) && !text.startsWith(' ')) text = ` ${text}`
    if (!gap(end) && gap(end - 1) && !text.endsWith(' ')) text = `${text} `
  }
  return { value: value.slice(0, start) + text + value.slice(end), caret: start + text.length }
}

/** The keydown fields `enterAction` reads. */
export interface KeyPress {
  key: string
  keyCode: number
  isComposing: boolean
  ctrlKey: boolean
  altKey: boolean
  metaKey: boolean
}

/** What a key press in the recovery box does. Enter must never submit there:
 *  people press it between the words they copy. `endWord`: it did a line break
 *  in the old text area. `block`: Alt+Enter did nothing there but submits a
 *  password box. Ctrl+Enter does not submit (seen in WebKitGTK). A key of an
 *  input method's composition, and the one-word box, are left alone. */
export function enterAction(press: KeyPress, single: boolean): 'endWord' | 'block' | 'leave' {
  if (single || press.key !== 'Enter' || press.isComposing || press.keyCode === 229 || press.ctrlKey) return 'leave'
  return press.altKey ? 'block' : 'endWord'
}

/** The box after Enter over the selection, and the caret: the word before is
 *  ended by one space. No second space beside one already there, and nothing in
 *  an empty box. */
export function endWord(value: string, start: number, end: number): { value: string; caret: number } {
  const before = value.slice(0, start)
  const after = value.slice(end)
  if (before === '' && after === '') return { value: '', caret: 0 }
  const spaceBefore = before !== '' && joinPasted(before.slice(-1)) === ' '
  const spaceAfter = after !== '' && joinPasted(after[0]) === ' '
  if (spaceBefore) return { value: before + (spaceAfter ? after.slice(1) : after), caret: start }
  return { value: before + (spaceAfter ? after : ` ${after}`), caret: start + 1 }
}

/** `words`: the recovery phrase, numbered. `word`: one word of the word check,
 *  plain, so no number contradicts its "Word 7" label. `password`: as typed. */
export type TypedKind = 'words' | 'word' | 'password'

export type TypedView = null | { kind: 'words'; words: string[] } | { kind: 'text'; text: string }

/** What shows under a box. Nothing for an empty box or a disabled one: a submit
 *  in flight shows no secret. */
export function typedView(value: string, kind: TypedKind, disabled: boolean): TypedView {
  if (disabled || value === '') return null
  if (kind === 'password') return { kind: 'text', text: value }
  const words = value.split(GAPS).filter((word) => word.length > 0)
  if (words.length === 0) return null
  return kind === 'word' ? { kind: 'text', text: words.join(' ') } : { kind: 'words', words }
}
