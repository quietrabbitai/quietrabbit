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
type Ev = { type: string; code?: string; buttons?: number }
function fakeTarget() {
  const listeners = new Map<string, Set<(e: Ev) => void>>()
  return {
    addEventListener(type: string, fn: (e: Ev) => void) {
      if (!listeners.has(type)) listeners.set(type, new Set())
      listeners.get(type)!.add(fn)
    },
    removeEventListener(type: string, fn: (e: Ev) => void) {
      listeners.get(type)?.delete(fn)
    },
    fire(type: string, extra: Omit<Ev, 'type'> = {}) {
      for (const fn of listeners.get(type) ?? []) fn({ type, ...extra })
    },
    count: () => [...listeners.values()].reduce((n, set) => n + set.size, 0),
  }
}
function fakeDocument() {
  let current: unknown = null
  return {
    ...fakeTarget(),
    getSelection: () => current,
    select(s: unknown) {
      current = s
    },
  }
}

function watch() {
  const doc = fakeDocument()
  const win = fakeTarget()
  const state = { reports: 0, list: list as FakeNode | null }
  const stop = watchTranscriptSelection(
    doc as never,
    () => state.list as never,
    () => state.reports++,
    win as never,
  )
  return { doc, win, state, stop }
}

{
  const { doc, win, state, stop } = watch()

  doc.select(selection('typed text', ['composer']))
  for (const type of ['selectionchange', 'mouseup', 'keyup']) doc.fire(type)
  assert.equal(state.reports, 0, 'a selection in a text box is left alone')

  doc.select(selection('a reply', ['list']))
  doc.fire('selectionchange')
  assert.equal(state.reports, 1, 'a selection made with nothing held is reported at once')
  // The webview may take PRIMARY after the last selectionchange of a
  // gesture, so the end of the gesture reports it again.
  doc.fire('mouseup')
  assert.equal(state.reports, 2)
  doc.fire('keyup', { code: 'KeyC' })
  assert.equal(state.reports, 3)

  state.list = null
  doc.fire('selectionchange')
  assert.equal(state.reports, 3, 'the list is read at the time of the event')

  stop()
  assert.equal(doc.count() + win.count(), 0, 'every listener is removed')
}

// Handoff 9 task 1: releasing PRIMARY mid-drag reset a transcript drag on
// Linux (Wayland, WebKitGTK). Nothing is reported while the button is held;
// the selection is reported when it is let go.
{
  const { doc, state } = watch()
  doc.fire('mousedown', { buttons: 1 })
  for (const text of ['a', 'a re', 'a reply']) {
    doc.select(selection(text, ['list']))
    doc.fire('selectionchange')
  }
  assert.equal(state.reports, 0, 'no report while the mouse button is held')
  doc.fire('mouseup', { buttons: 0 })
  assert.equal(state.reports, 1, 'the drag selection is reported when the button is let go')
  // A double-click's word can arrive after its mouseup: reported at once.
  doc.fire('selectionchange')
  assert.equal(state.reports, 2)
}

// A second button still down after one is let go keeps the gesture open.
{
  const { doc, state } = watch()
  doc.fire('mousedown', { buttons: 1 })
  doc.fire('mousedown', { buttons: 3 })
  doc.select(selection('a reply', ['list']))
  doc.fire('mouseup', { buttons: 1 })
  assert.equal(state.reports, 1, 'each mouseup still repeats the report')
  doc.fire('selectionchange')
  assert.equal(state.reports, 1, 'no report while another button is held')
  doc.fire('mouseup', { buttons: 0 })
  assert.equal(state.reports, 2)
}

// Keyboard selection (Shift+arrows) and select-all (Ctrl+A) still release,
// once the keys are let go, whatever order they come up in.
{
  const { doc, state } = watch()
  doc.select(selection('a reply', ['list']))
  doc.fire('keydown', { code: 'ShiftLeft' })
  doc.fire('keydown', { code: 'ArrowRight' })
  doc.fire('selectionchange')
  doc.fire('keydown', { code: 'ArrowRight' }) // auto-repeat
  doc.fire('selectionchange')
  assert.equal(state.reports, 0, 'no report while keys are held')
  doc.fire('keyup', { code: 'ShiftLeft' })
  assert.equal(state.reports, 1, 'each keyup repeats the report')
  doc.fire('selectionchange')
  assert.equal(state.reports, 1, 'an arrow key is still held')
  doc.fire('keyup', { code: 'ArrowRight' })
  assert.equal(state.reports, 2)
  doc.fire('selectionchange')
  assert.equal(state.reports, 3, 'with every key up, a change is reported at once')

  doc.fire('keydown', { code: 'ControlLeft' })
  doc.fire('keydown', { code: 'KeyA' })
  doc.select(selection('the whole page', ['header', 'list', 'composer']))
  doc.fire('selectionchange')
  assert.equal(state.reports, 3)
  doc.fire('keyup', { code: 'KeyA' })
  assert.equal(state.reports, 4, 'select-all is reported when its key is let go')
}

// A button or key let go while the window was not focused sends no up event;
// losing focus clears what is held, so the selection is not kept on PRIMARY.
{
  const { doc, win, state } = watch()
  doc.fire('mousedown', { buttons: 1 })
  doc.fire('keydown', { code: 'ShiftLeft' })
  doc.select(selection('a reply', ['list']))
  doc.fire('selectionchange')
  assert.equal(state.reports, 0)
  win.fire('blur')
  assert.equal(state.reports, 1, 'losing focus reports a transcript selection')
  doc.fire('selectionchange')
  assert.equal(state.reports, 2, 'and nothing is held afterwards')
}

console.log('transcriptSelection.test.ts: all assertions passed')
