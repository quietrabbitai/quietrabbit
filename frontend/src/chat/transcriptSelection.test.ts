// M-15 (items.id=1035): selecting transcript text offers it to other apps
// through the Linux PRIMARY selection (middle-click paste) with no `copy`
// event, so the frontend reports each transcript selection and the backend
// gives PRIMARY up. Behaviour tests against a fake document: the repo has no
// DOM test runner.
//
//   node --experimental-strip-types src/chat/transcriptSelection.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import { selectionTouches, watchTranscriptSelection } from './transcriptSelection.ts'

// A node is an id; a range "intersects" the ids it was built with.
type FakeNode = { id: string }
const list: FakeNode = { id: 'list' }

function selection(text: string, touches: string[]) {
  return {
    rangeCount: touches.length === 0 && text === '' ? 0 : 1,
    toString: () => text,
    getRangeAt: () => ({ intersectsNode: (n: FakeNode) => touches.includes(n.id) }),
  }
}

// --- the test shared with the copy review ---
const touches = (s: unknown, el: unknown) => selectionTouches(el as never, s as never)

assert.equal(touches(selection('a reply', ['list']), list), true)
assert.equal(
  touches(selection('reply and the title above', ['list', 'header']), list),
  true,
  'a selection spanning the transcript and anything else counts',
)
assert.equal(touches(selection('typed text', ['composer']), list), false)
assert.equal(touches(selection('', ['list']), list), false, 'a caret is not a selection')
assert.equal(touches(null, list), false)
assert.equal(touches(selection('a reply', ['list']), null), false, 'no transcript on screen')
assert.equal(touches({ rangeCount: 0, toString: () => 'x' }, list), false)

// --- the watcher ---
function fakeDocument() {
  const listeners = new Map<string, Set<() => void>>()
  let current: unknown = null
  return {
    addEventListener(type: string, fn: () => void) {
      if (!listeners.has(type)) listeners.set(type, new Set())
      listeners.get(type)!.add(fn)
    },
    removeEventListener(type: string, fn: () => void) {
      listeners.get(type)?.delete(fn)
    },
    getSelection: () => current,
    select(s: unknown) {
      current = s
    },
    fire(type: string) {
      for (const fn of listeners.get(type) ?? []) fn()
    },
    count: () => [...listeners.values()].reduce((n, set) => n + set.size, 0),
  }
}

{
  const doc = fakeDocument()
  let reports = 0
  let listEl: FakeNode | null = list
  const stop = watchTranscriptSelection(
    doc as never,
    () => listEl as never,
    () => reports++,
  )

  doc.select(selection('typed text', ['composer']))
  for (const type of ['selectionchange', 'mouseup', 'keyup']) doc.fire(type)
  assert.equal(reports, 0, 'a selection in a text box is left alone')

  doc.select(selection('a reply', ['list']))
  doc.fire('selectionchange')
  assert.equal(reports, 1, 'a transcript selection is reported as it is made')
  // The webview may take PRIMARY after the last selectionchange of a drag,
  // so the end of the gesture reports it again.
  doc.fire('mouseup')
  assert.equal(reports, 2)
  doc.fire('keyup')
  assert.equal(reports, 3)

  listEl = null
  doc.fire('selectionchange')
  assert.equal(reports, 3, 'the list is read at the time of the event')

  stop()
  assert.equal(doc.count(), 0, 'every listener is removed')
}

console.log('transcriptSelection.test.ts: all assertions passed')
