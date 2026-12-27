// Plain-assertion test for paneText.ts and its use by PaneTextTarget and the
// hit layers (items.id=1076).
//
//   node --experimental-strip-types src/cloudChatAccess/paneText.test.ts
//
// (also wired as part of `npm test`.)
//
// RECORDED holds real events: WebKitGTK 2.54's textarea with Fcitx 5.1.25
// (Pinyin, Hangul, the US international keyboard) in a hidden X11 session,
// 2026-12-23, synthetic keys. The Wayland text-input path was not reached.
// ['kd'|'ku', key, keyCode, code, composing], ['cs'], ['cu'|'ce', data],
// ['in', inputType, data, composing], ['pd'] a pointer-down.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { keyDownStrokes, zoomDirectionForKey } from './paneKeys.ts'
import { caretSpot, createPaneTyping } from './paneText.ts'

type Recorded = readonly (string | number | null)[]

const RECORDED: Record<string, readonly Recorded[]> = {
  composeKey: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', '·'], ['in', 'insertCompositionText', '·', 1],
    ['ku', 'Compose', 0, 'Unidentified', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', '\''],
    ['in', 'insertCompositionText', '\'', 1], ['ku', '\'', 222, 'Quote', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['in', 'deleteCompositionText', null, 1],
    ['in', 'insertFromComposition', 'é', 1], ['ce', 'é'], ['ku', 'e', 69, 'KeyE'],
  ],
  deadAcuteE: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', '´'], ['in', 'insertCompositionText', '´', 1],
    ['ku', 'Dead', 0, 'Quote', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1],
    ['in', 'deleteCompositionText', null, 1], ['in', 'insertFromComposition', 'é', 1], ['ce', 'é'],
    ['ku', 'e', 69, 'KeyE'],
  ],
  deadAcuteEscape: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', '´'], ['in', 'insertCompositionText', '´', 1],
    ['ku', 'Dead', 0, 'Quote', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1],
    ['in', 'deleteCompositionText', null, 1], ['in', 'insertFromComposition', '´', 1], ['ce', '´'],
    ['kd', 'Escape', 27, 'Escape'], ['ku', 'Escape', 27, 'Escape'],
  ],
  pinyinSpace: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', 'n'], ['in', 'insertCompositionText', 'n', 1],
    ['ku', 'n', 78, 'KeyN', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni'],
    ['in', 'insertCompositionText', 'ni', 1], ['ku', 'i', 73, 'KeyI', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni h'],
    ['in', 'insertCompositionText', 'ni h', 1], ['ku', 'h', 72, 'KeyH', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni ha'],
    ['in', 'insertCompositionText', 'ni ha', 1], ['ku', 'a', 65, 'KeyA', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni hao'],
    ['in', 'insertCompositionText', 'ni hao', 1], ['ku', 'o', 79, 'KeyO', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['in', 'deleteCompositionText', null, 1],
    ['in', 'insertFromComposition', '你好', 1], ['ce', '你好'], ['ku', ' ', 32, 'Space'],
  ],
  hangulSpace: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', 'ㅎ'], ['in', 'insertCompositionText', 'ㅎ', 1],
    ['ku', 'g', 71, 'KeyG', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', '하'],
    ['in', 'insertCompositionText', '하', 1], ['ku', 'k', 75, 'KeyK', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', '한'], ['in', 'insertCompositionText', '한', 1],
    ['ku', 's', 83, 'KeyS', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1],
    ['in', 'deleteCompositionText', null, 1], ['in', 'insertFromComposition', '한', 1], ['ce', '한'],
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', 'ㄱ'], ['in', 'insertCompositionText', 'ㄱ', 1],
    ['ku', 'r', 82, 'KeyR', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', '그'],
    ['in', 'insertCompositionText', '그', 1], ['ku', 'm', 77, 'KeyM', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', '글'], ['in', 'insertCompositionText', '글', 1],
    ['ku', 'f', 70, 'KeyF', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1],
    ['in', 'deleteCompositionText', null, 1], ['in', 'insertFromComposition', '글', 1], ['ce', '글'],
    ['kd', ' ', 32, 'Space'], ['ku', ' ', 32, 'Space'],
  ],
  pinyinEscape: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'],
    ['cu', 'n'], ['in', 'insertCompositionText', 'n', 1], ['ku', 'n', 78, 'KeyN', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni'], ['in', 'insertCompositionText', 'ni', 1],
    ['ku', 'i', 73, 'KeyI', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1],
    ['in', 'deleteCompositionText', null, 1], ['ce', ''], ['ku', 'Escape', 27, 'Escape'],
  ],
  hangulReturn: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', 'ㅎ'], ['in', 'insertCompositionText', 'ㅎ', 1],
    ['ku', 'g', 71, 'KeyG', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', '하'],
    ['in', 'insertCompositionText', '하', 1], ['ku', 'k', 75, 'KeyK', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', '한'], ['in', 'insertCompositionText', '한', 1],
    ['ku', 's', 83, 'KeyS', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1],
    ['in', 'deleteCompositionText', null, 1], ['in', 'insertFromComposition', '한', 1], ['ce', '한'],
    ['kd', 'Enter', 13, 'Enter'], ['ku', 'Enter', 13, 'Enter'],
  ],
  pinyinReturn: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', 'n'], ['in', 'insertCompositionText', 'n', 1],
    ['ku', 'n', 78, 'KeyN', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni'],
    ['in', 'insertCompositionText', 'ni', 1], ['ku', 'i', 73, 'KeyI', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['in', 'deleteCompositionText', null, 1],
    ['in', 'insertFromComposition', 'ni', 1], ['ce', 'ni'], ['ku', 'Enter', 13, 'Enter'],
  ],
  pinyinClick: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', 'n'], ['in', 'insertCompositionText', 'n', 1],
    ['ku', 'n', 78, 'KeyN', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni'],
    ['in', 'insertCompositionText', 'ni', 1], ['ku', 'i', 73, 'KeyI', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['in', 'deleteCompositionText', null, 1],
    ['in', 'insertFromComposition', 'ni', 1], ['ce', 'ni'], ['pd'],
  ],
  punctuation: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['in', 'insertText', '，'], ['ku', ',', 188, 'Comma'],
    ['kd', 'Unidentified', 229, 'Unidentified'], ['in', 'insertText', '。'], ['ku', '.', 190, 'Period'],
    ['kd', 'Shift', 16, 'ShiftLeft'], ['kd', '1', 49, 'Digit1'], ['ku', 'Shift', 16, 'ShiftLeft'],
    ['ku', '1', 49, 'Digit1'],
  ],
  punctuationAfterComposition: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', 'n'], ['in', 'insertCompositionText', 'n', 1],
    ['ku', 'n', 78, 'KeyN', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni'],
    ['in', 'insertCompositionText', 'ni', 1], ['ku', 'i', 73, 'KeyI', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['in', 'deleteCompositionText', null, 1],
    ['in', 'insertFromComposition', '你', 1], ['ce', '你'], ['kd', 'Unidentified', 229, 'Unidentified'],
    ['in', 'insertText', '，'], ['ku', ',', 188, 'Comma'],
  ],
  pinyinErased: [
    ['kd', 'Unidentified', 229, 'Unidentified'], ['cs'], ['cu', 'n'], ['in', 'insertCompositionText', 'n', 1],
    ['ku', 'n', 78, 'KeyN', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'ni'],
    ['in', 'insertCompositionText', 'ni', 1], ['ku', 'i', 73, 'KeyI', 1],
    ['kd', 'Unidentified', 229, 'Unidentified', 1], ['cu', 'n'], ['in', 'insertCompositionText', 'n', 1],
    ['ku', 'Backspace', 8, 'Backspace', 1], ['kd', 'Unidentified', 229, 'Unidentified', 1],
    ['in', 'deleteCompositionText', null, 1], ['ce', ''], ['ku', 'Backspace', 8, 'Backspace'],
  ],
}

/** What CEF is sent: keys as D (down), C (char) and U (up) with their `code`,
 *  composed text as its step. */
function typing() {
  const sent: string[] = []
  /** Where the keyboard was moved, and what waits for the event to end. */
  const moves: string[] = []
  const later: (() => void)[] = []
  const t = createPaneTyping<null>({
    key: (s) => sent.push(`${{ RawKeyDown: 'D', Char: 'C', KeyUp: 'U' }[s.type]}:${s.code}`),
    text: (s) => sent.push('text' in s ? `${s.step}:${s.text}` : s.step),
    field: (f) => moves.push(f),
    later: (f) => later.push(f),
  })
  const key = (k: string, keyCode: number, code: string, composing = false) => ({
    key: k,
    keyCode,
    code,
    isComposing: composing,
  })
  return {
    ...t,
    sent,
    moves,
    take: () => sent.splice(0),
    run: () => later.splice(0).forEach((f) => f()),
    down: (k: string, keyCode: number, code: string, composing = false) =>
      t.keyDown(key(k, keyCode, code, composing), null),
    up: (k: string, keyCode: number, code: string, composing = false) =>
      t.keyUp(key(k, keyCode, code, composing), null),
  }
}

/** Typing into a box the page process has called ordinary. */
function ordinary() {
  const t = typing()
  t.heard({ kind: 'ordinary', seq: 1 })
  t.moves.splice(0)
  return t
}

function play(name: string): string[] {
  const t = ordinary()
  for (const [e, a, b, c, d] of RECORDED[name]) {
    if (e === 'kd') t.down(a as string, b as number, c as string, d === 1)
    else if (e === 'ku') t.up(a as string, b as number, c as string, d === 1)
    else if (e === 'cs') t.compositionStart()
    else if (e === 'cu') t.compositionUpdate(a as string)
    else if (e === 'ce') t.compositionEnd(a as string)
    else if (e === 'in') t.input(a as string, b as string | null, c === 1)
    else if (e === 'pd') t.pointerDown()
    else assert.fail(`${name}: ${e}`)
  }
  return t.sent
}

const composing = (...texts: string[]) => texts.map((x) => `Compose:${x}`)
const stroke = (code: string, typed = true) => [`D:${code}`, ...(typed ? [`C:${code}`] : []), `U:${code}`]

// Each composed text is entered once, and the key that ended it never arrives.
const EXPECTED: Record<string, string[]> = {
  composeKey: [...composing('\u00b7', "'"), 'Commit:\u00e9'],
  deadAcuteE: [...composing('\u00b4'), 'Commit:\u00e9'],
  // Escape after a dead key: the accent is entered, then Escape goes through.
  deadAcuteEscape: [...composing('\u00b4'), 'Commit:\u00b4', ...stroke('Escape', false)],
  pinyinSpace: [...composing('n', 'ni', 'ni h', 'ni ha', 'ni hao'), 'Commit:\u4f60\u597d'],
  // The space after the second syllable is an ordinary key.
  hangulSpace: [
    ...composing('\u314e', '\ud558', '\ud55c'),
    'Commit:\ud55c',
    ...composing('\u3131', '\uadf8', '\uae00'),
    'Commit:\uae00',
    ...stroke('Space'),
  ],
  pinyinEscape: [...composing('n', 'ni'), 'Cancel'],
  // One Enter enters the syllable and then itself.
  hangulReturn: [...composing('\u314e', '\ud558', '\ud55c'), 'Commit:\ud55c', ...stroke('Enter')],
  pinyinReturn: [...composing('n', 'ni'), 'Commit:ni'],
  // The input method committed before the pointer-down: no Finish.
  pinyinClick: [...composing('n', 'ni'), 'Commit:ni'],
  // Shift is let go after Digit1 goes down, so its up comes first.
  punctuation: ['Commit:\uff0c', 'Commit:\u3002', 'D:ShiftLeft', 'D:Digit1', 'C:Digit1', 'U:ShiftLeft', 'U:Digit1'],
  punctuationAfterComposition: [...composing('n', 'ni'), 'Commit:\u4f60', 'Commit:\uff0c'],
  pinyinErased: [...composing('n', 'ni', 'n'), 'Cancel'],
}
assert.deepEqual(Object.keys(EXPECTED), Object.keys(RECORDED))
for (const [name, expected] of Object.entries(EXPECTED)) assert.deepEqual(play(name), expected, name)

// GTK's own dead keys and Compose (recorded without an input method): the
// compositionend is empty and the text comes by insertText.
{
  const t = ordinary()
  t.compositionStart()
  t.compositionUpdate('\u00b4')
  t.compositionEnd('')
  t.input('insertText', '\u00e9', false)
  assert.deepEqual(t.sent, ['Compose:\u00b4', 'Cancel', 'Commit:\u00e9'])
}

// An input method still composing at a pointer-down: Finish goes first, and
// what it reports afterwards enters nothing again, in either order.
for (const endText of ['ni', '']) {
  const t = ordinary()
  t.compositionStart()
  t.compositionUpdate('ni')
  t.pointerDown()
  assert.deepEqual(t.take(), ['Compose:ni', 'Finish'])
  t.pointerDown()
  t.compositionUpdate('ni h')
  t.compositionEnd(endText)
  t.input('insertText', 'ni', false)
  assert.deepEqual(t.take(), [], endText)
  // The next composition, and a commit without one, are heard.
  t.down('Unidentified', 229, '')
  t.input('insertText', '\u3002', false)
  t.compositionStart()
  t.compositionUpdate('a')
  assert.deepEqual(t.take(), ['Commit:\u3002', 'Compose:a'])
}

// Losing the keyboard ends a composition the same way, and forgets held keys.
{
  const t = ordinary()
  t.down('Shift', 16, 'ShiftLeft')
  t.compositionStart()
  t.compositionUpdate('ni')
  t.take()
  t.leave()
  t.up('Shift', 16, 'ShiftLeft')
  assert.deepEqual(t.sent, ['Finish'])
}

// Nothing composing: a pointer-down and a blur send nothing.
{
  const t = ordinary()
  t.pointerDown()
  t.leave()
  assert.deepEqual(t.sent, [])
}

// Only input type insertText enters text.
{
  const t = ordinary()
  for (const type of ['insertFromPaste', 'insertFromDrop', 'insertLineBreak', 'insertCompositionText', 'insertFromComposition', 'deleteContentBackward']) {
    t.input(type, 'x', false)
  }
  t.input('insertText', 'x', true)
  t.input('insertText', null, false)
  assert.deepEqual(t.sent, [])
}

// Ordinary keys are sent as before, once, and kept from the textarea, so no
// copy, paste or line break happens in QR's own page (decisions.id=766).
{
  const t = typing()
  for (const [k, keyCode, code] of [['a', 65, 'KeyA'], ['c', 67, 'KeyC'], ['v', 86, 'KeyV'], ['@', 50, 'KeyQ']] as const) {
    assert.equal(t.down(k, keyCode, code), true, code)
    t.up(k, keyCode, code)
    assert.deepEqual(t.take(), stroke(code), code)
  }
  assert.equal(t.down('Enter', 13, 'Enter'), true)
  assert.deepEqual(t.take(), ['D:Enter', 'C:Enter'])
  // Key repeat: every key-down, one key-up.
  t.down('b', 66, 'KeyB')
  t.down('b', 66, 'KeyB')
  t.up('b', 66, 'KeyB')
  t.up('b', 66, 'KeyB')
  assert.deepEqual(t.take(), ['D:KeyB', 'C:KeyB', 'D:KeyB', 'C:KeyB', 'U:KeyB'])
  // An input method's key is left to the textarea.
  assert.equal(t.down('Unidentified', 229, ''), false)
  // Shift held into a composition still comes up.
  t.down('Shift', 16, 'ShiftLeft')
  t.up('Shift', 16, 'ShiftLeft', true)
  assert.deepEqual(t.take(), ['D:ShiftLeft', 'U:ShiftLeft'])
}

// -- the kind of the focused box (items.id=1076) ------------------------------
// At mount nothing is known: no field an input method can use has the keyboard.
{
  const t = typing()
  assert.equal(t.field(), 'none')
  t.route('field')
  assert.equal(t.field(), 'password', 'unknown is sensitive')
  t.heard({ kind: 'sensitive', seq: 0 })
  assert.equal(t.field(), 'password')
  t.heard({ kind: 'ordinary', seq: 3 })
  assert.equal(t.field(), 'text')
  t.heard({ kind: 'sensitive', seq: 4 })
  assert.equal(t.field(), 'password')
  assert.deepEqual(t.moves, ['password', 'text', 'password'])
}
// Until the input path is known it is taken to carry no password mark.
{
  const t = typing()
  t.heard({ kind: 'ordinary', seq: 1 })
  t.heard({ kind: 'sensitive', seq: 2 })
  assert.equal(t.field(), 'none')
}
// An answer that arrives after a newer event, or twice, changes nothing.
{
  const t = typing()
  t.route('field')
  t.heard({ kind: 'sensitive', seq: 9 })
  t.heard({ kind: 'ordinary', seq: 8 })
  t.heard({ kind: 'ordinary', seq: 9 })
  assert.equal(t.field(), 'password')
  t.heard({ kind: 'ordinary', seq: 10 })
  t.heard({ kind: 'sensitive', seq: 2 })
  assert.equal(t.field(), 'text')
}
// Over XIM a sensitive box gets no field, and an ordinary one the textarea.
{
  const t = typing()
  t.route('off')
  assert.equal(t.field(), 'none')
  t.heard({ kind: 'ordinary', seq: 1 })
  assert.equal(t.field(), 'text')
  t.heard({ kind: 'sensitive', seq: 2 })
  assert.equal(t.field(), 'none')
  assert.deepEqual(t.moves, ['text', 'none'])
}
// The route may answer after the kind.
{
  const t = typing()
  t.heard({ kind: 'ordinary', seq: 5 })
  assert.equal(t.field(), 'text')
  t.route('field')
  assert.equal(t.field(), 'text')
}
// Sensitive: no composing step reaches the page, only the finished character.
// Fcitx in a password box reports the half-typed accent as a dot.
for (const route of ['field', 'off'] as const) {
  const t = typing()
  t.route(route)
  t.compositionStart()
  t.compositionUpdate('\u2022')
  t.input('insertCompositionText', '\u2022', true)
  t.compositionEnd('\u00e9')
  t.input('insertFromComposition', '\u00e9', false)
  assert.deepEqual(t.take(), ['Commit:\u00e9'])
  // GTK's own dead keys: an empty end, then the character.
  t.compositionStart()
  t.compositionUpdate('\u00b4')
  t.compositionEnd('')
  t.input('insertText', '\u00f3', false)
  assert.deepEqual(t.take(), ['Commit:\u00f3'])
  // Escape after a dead key leaves nothing, and there is nothing to cancel.
  t.compositionStart()
  t.compositionUpdate('\u2022')
  t.compositionEnd('')
  assert.deepEqual(t.take(), [])
  // A click or a blur with a half-typed accent sends nothing, then or later.
  t.compositionStart()
  t.compositionUpdate('\u2022')
  t.pointerDown()
  t.compositionEnd('\u00b4')
  t.input('insertText', '\u00b4', false)
  assert.deepEqual(t.take(), [])
}
// A move to the password box ends the composition first, keeping its text, and
// what the input method then says of it enters nothing again.
{
  const t = ordinary()
  t.route('field')
  t.compositionStart()
  t.compositionUpdate('ni')
  t.heard({ kind: 'sensitive', seq: 2 })
  assert.equal(t.field(), 'password')
  assert.deepEqual(t.take(), ['Compose:ni', 'Finish'])
  t.compositionEnd('ni')
  t.input('insertText', 'ni', false)
  assert.deepEqual(t.take(), [])
  // The first character in the new field is heard, with or without a composition.
  t.compositionStart()
  t.compositionUpdate('\u2022')
  t.compositionEnd('\u00e9')
  assert.deepEqual(t.take(), ['Commit:\u00e9'])
}
// ... also when nothing is said of the old one at all.
{
  const t = ordinary()
  t.route('field')
  t.compositionStart()
  t.compositionUpdate('ni')
  t.heard({ kind: 'sensitive', seq: 2 })
  t.take()
  t.input('insertText', '\u3002', false)
  assert.deepEqual(t.take(), ['Commit:\u3002'])
}
// A half-typed accent holds the move to the textarea until it is finished, so
// the character is not lost.
{
  const t = typing()
  t.route('field')
  t.compositionStart()
  t.compositionUpdate('\u2022')
  t.heard({ kind: 'ordinary', seq: 2 })
  assert.equal(t.field(), 'password')
  t.compositionEnd('\u00e9')
  assert.deepEqual(t.sent, ['Commit:\u00e9'])
  assert.equal(t.field(), 'password', 'not inside the event')
  t.run()
  assert.equal(t.field(), 'text')
  assert.deepEqual(t.sent, ['Commit:\u00e9'])
}
{
  // GTK's own dead keys: the character follows the empty end.
  const t = typing()
  t.route('field')
  t.compositionStart()
  t.compositionUpdate('\u00b4')
  t.heard({ kind: 'ordinary', seq: 2 })
  t.compositionEnd('')
  assert.equal(t.field(), 'password')
  t.input('insertText', '\u00e9', false)
  t.run()
  assert.equal(t.field(), 'text')
  assert.deepEqual(t.sent, ['Commit:\u00e9'])
}
// A key down before the report and up after it goes up once, and so does one
// held in the password box when the report brings the textarea back.
{
  const t = ordinary()
  t.route('field')
  t.down('Tab', 9, 'Tab')
  t.heard({ kind: 'sensitive', seq: 2 })
  t.up('Tab', 9, 'Tab')
  assert.deepEqual(t.take(), ['D:Tab', 'U:Tab'])
  t.down('a', 65, 'KeyA')
  t.heard({ kind: 'ordinary', seq: 3 })
  t.up('a', 65, 'KeyA')
  assert.deepEqual(t.take(), ['D:KeyA', 'C:KeyA', 'U:KeyA'])
}
// Over XIM, keys are forwarded from the unmarked element as they come.
{
  const t = typing()
  t.route('off')
  assert.equal(t.down('a', 65, 'KeyA'), true)
  t.up('a', 65, 'KeyA')
  assert.deepEqual(t.take(), stroke('KeyA'))
}
// A click says nothing of the box: it leaves the kind as it was.
{
  const t = ordinary()
  t.route('field')
  t.pointerDown()
  t.leave()
  assert.equal(t.field(), 'text')
  assert.deepEqual(t.moves, [])
}

// The app's own keys are not sent (PaneHitLayer intercepts them).
for (const [k, direction] of [['=', 'In'], ['+', 'In'], ['-', 'Out'], ['0', 'Reset']] as const) {
  assert.equal(zoomDirectionForKey({ ctrlKey: true, key: k }), direction)
  assert.equal(zoomDirectionForKey({ ctrlKey: false, key: k }), null)
}
assert.notEqual(keyDownStrokes({ key: '0', keyCode: 48, code: 'Digit0', isComposing: false }).length, 0)

// The caret: CEF's view pixels, `scale` to a CSS pixel, after the last character.
const box = { x: 100, y: 40, width: 20, height: 30 }
assert.deepEqual(caretSpot(box, 1), { x: 120, y: 40, height: 30 })
assert.deepEqual(caretSpot(box, 2), { x: 60, y: 20, height: 15 })
assert.deepEqual(caretSpot(box, 1.25), { x: 96, y: 32, height: 24 })

// What only the DOM wiring can do.
const here = path.dirname(fileURLToPath(import.meta.url))
const read = (file: string) => fs.readFileSync(path.join(here, file), 'utf8')
const field = read('PaneTextTarget.tsx')
for (const attribute of ['spellCheck: false', "autoCorrect: 'off'", 'autoComplete="off"', "'aria-label': label"]) {
  assert.ok(field.includes(attribute), attribute)
}
// No edit menu of the webview's own on the unseen field.
assert.match(field, /onContextMenu: \(e: [^)]*\) => e\.preventDefault\(\)/)
// Three places for the keyboard, one password box among them; all the same.
assert.match(field, /<textarea ref=\{textRef\} data-field="text" [^>]*\{\.\.\.shared\}/)
assert.match(field, /<input ref=\{passwordRef\} data-field="password" type="password" [^>]*\{\.\.\.shared\}/)
assert.match(field, /<div ref=\{noneRef\} data-field="none" [^>]*\{\.\.\.shared\}/)
// Only the field that has the keyboard is heard: the one a move leaves may
// still commit, and its blur is not a leave.
for (const handler of ['onKeyDown', 'onKeyUp', 'onCompositionStart', 'onCompositionUpdate', 'onCompositionEnd', 'onInput', 'onBlur']) {
  assert.match(field, new RegExp(`${handler}: heardFrom\\(`), handler)
}
assert.match(field, /if \(\(e\.target as HTMLElement\)\.dataset\.field === typing\.field\(\)\) handle\(e\)/)
// A move never takes the keyboard from anywhere else in the app.
assert.match(field, /if \(had\) element\(to\)\?\.focus\(\{ preventScroll: true \}\)/)
// Listening starts before the kind is asked for, and pane and popup are apart.
assert.match(field, /listen<PaneFieldKindPayload>\('cloud-chat-field-kind'[\s\S]*commands\.paneFieldKind\(providerId, popup\)/)
assert.match(field, /said\.provider_id === providerId && said\.popup === popup/)
assert.match(field, /commands\.panePasswordRoute\(\)/)
// Zoom: an intercepted key returns before it is forwarded.
assert.match(field, /if \(intercept\?\.\(e\.nativeEvent\)\) \{\s*e\.preventDefault\(\)\s*return\s*\}\s*if \(typing\.keyDown/)
assert.match(read('PaneHitLayer.tsx'), /intercept=\{\(e\) => \{\s*const zoomDirection = zoomDirectionForKey\(e\)/)
// Ctrl+W on an open popup is taken on the window, before the text field.
assert.match(read('PopupHitLayer.tsx'), /window\.addEventListener\('keydown', onKeyDown, true\)/)
assert.match(read('PopupHitLayer.tsx'), /e\.stopPropagation\(\)/)
// The composition is ended and the keyboard taken before the click is queued.
for (const file of ['PaneHitLayer.tsx', 'PopupHitLayer.tsx']) {
  const src = read(file)
  const handler = src.slice(src.indexOf('onPointerDown={'), src.indexOf('onPointerUp={'))
  const taken = handler.indexOf('?.pointerDown(')
  assert.ok(taken > 0 && taken < handler.indexOf('sendInput('), file)
  // Or the webview would move the focus off the text field again.
  assert.match(src, /onMouseDown=\{\(e\) => e\.preventDefault\(\)\}/, file)
}
assert.match(field, /pointerDown\(x, y\) \{\s*typing\.pointerDown\(\)/)
// No typed or composed text is logged or stored.
for (const file of ['paneText.ts', 'PaneTextTarget.tsx', 'PaneHitLayer.tsx', 'PopupHitLayer.tsx']) {
  assert.doesNotMatch(read(file), /console\.|localStorage|sessionStorage|indexedDB/, file)
}

console.log('paneText: all assertions passed')
