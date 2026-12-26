// Plain-assertion test for paneKeys.ts, inputQueue.ts and their use by the two
// hit layers (items.id=1026).
//
//   node --experimental-strip-types src/cloudChatAccess/paneKeys.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { createInputQueue } from './inputQueue.ts'
import { keyDownStrokes, keyUpStrokes } from './paneKeys.ts'

const ev = (key: string, keyCode: number, isComposing = false, code = 'KeyA') => ({ key, keyCode, code, isComposing })
const chars = (key: string, keyCode: number) =>
  keyDownStrokes(ev(key, keyCode))
    .filter((s) => s.type === 'Char')
    .map((s) => [s.keyCode, s.character])

// Enter (and Shift+Enter, numpad Enter: the same key) sends Char 13.
// Every stroke names the physical key (items.id=1076).
const enter = ev('Enter', 13, false, 'NumpadEnter')
assert.deepEqual(keyDownStrokes(enter), [
  { type: 'RawKeyDown', keyCode: 13, code: 'NumpadEnter', character: 0 },
  { type: 'Char', keyCode: 13, code: 'NumpadEnter', character: 13 },
])
assert.deepEqual(keyUpStrokes(enter), [{ type: 'KeyUp', keyCode: 13, code: 'NumpadEnter', character: 0 }])

// A printable key is its own character, after the key-down.
assert.deepEqual(keyDownStrokes(ev('a', 65)), [
  { type: 'RawKeyDown', keyCode: 65, code: 'KeyA', character: 97 },
  { type: 'Char', keyCode: 65, code: 'KeyA', character: 97 },
])

// Keys with no character send no Char.
for (const [key, code] of [['Backspace', 8], ['Tab', 9], ['ArrowLeft', 37], ['Delete', 46], ['Shift', 16], ['F1', 112], ['Dead', 0]] as const) {
  assert.deepEqual(chars(key, code), [], key)
}

// Outside the BMP: one Char per UTF-16 code unit.
assert.deepEqual(chars('\u{1F600}', 231), [
  [0, 0xd83d],
  [0, 0xde00],
])

// An input method's events send nothing (items.id=1076).
assert.deepEqual(keyDownStrokes(ev('a', 65, true)), [])
assert.deepEqual(keyDownStrokes(ev('Enter', 229)), [])
assert.deepEqual(keyUpStrokes(ev('a', 65, true)), [])

// The queue keeps the order whatever each call takes, and outlives a failure.
const order: number[] = []
const send = createInputQueue()
const after = (ms: number, n: number) => () =>
  new Promise<void>((done) => setTimeout(() => (order.push(n), done()), ms))
send(after(20, 1))
send(() => Promise.reject(new Error('refused')))
send(after(0, 2))
await new Promise<void>((done) => send(async () => done()))
assert.deepEqual(order, [1, 2])

// Keys, composed text, clicks, moves and the wheel all go through the one
// queue, from both hit layers and their text field.
const here = path.dirname(fileURLToPath(import.meta.url))
for (const file of ['PaneHitLayer.tsx', 'PopupHitLayer.tsx']) {
  const src = fs.readFileSync(path.join(here, file), 'utf8')
  const forwards = src.match(/commands\.forward\w+\(/g) ?? []
  const queued = src.match(/sendInput\(\(\) =>\s*commands\.forward\w+\(/g) ?? []
  assert.ok(forwards.length >= 4, file)
  assert.equal(queued.length, forwards.length, `${file}: an input call skips the queue`)
}
// The text field picks between the pane's and the popup's command inside one
// queued call, for keys and for composed text.
const field = fs.readFileSync(path.join(here, 'PaneTextTarget.tsx'), 'utf8')
assert.equal((field.match(/commands\.forward\w+\(/g) ?? []).length, 4)
assert.equal((field.match(/sendInput\(\(\) =>\s*popup\s*\?\s*commands\.forward/g) ?? []).length, 2)

console.log('paneKeys: all assertions passed')
