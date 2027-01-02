// Plain-assertion test for heldSends.ts (items.id=1088):
//   node --experimental-strip-types src/chat/heldSends.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { awayNotice, composer, refused, savedAnyway, splitRefusal, takeForSend, shownAs, typed, type Composer } from './heldSends.ts'

/** Typed and sent from A's box, which the send then clears. */
const sent = (text: string): Composer => takeForSend(typed(composer('A'), text), text)

// A refusal in the same chat: back into the box, with no notice (the error line says it).
let c = refused(sent('hello'), 'A', 'hello', false)
assert.equal(c.draft, 'hello')
assert.equal(awayNotice(c), false)

// Typed while the message was on its way: the refused one goes above it.
c = refused(typed(sent('hello'), 'next one'), 'A', 'hello', false)
assert.equal(c.draft, 'hello\nnext one')

// The box still holds the message (never cleared): not added a second time.
assert.equal(refused(typed(composer('A'), 'hello'), 'A', 'hello', false).draft, 'hello')
assert.equal(refused(typed(composer('A'), 'hello\nmore'), 'A', 'hello', false).draft, 'hello\nmore')
// A longer message that merely starts with the same letters is something else.
assert.equal(refused(typed(composer('A'), 'hello there'), 'A', 'hello', false).draft, 'hello\nhello there')

// Never cleared (typed on before the send took it): it still stays with its Persona.
for (const box of ['hello', 'hello ', 'hello\nmore']) {
  const kept = shownAs(refused(typed(composer('A'), box), 'A', 'hello', false), 'B')
  assert.equal(kept.draft, box === 'hello\nmore' ? 'more' : '', JSON.stringify(box))
  assert.equal(shownAs(kept, 'A').draft, box === 'hello\nmore' ? 'hello\nmore' : 'hello')
}

// Left for another chat of the same Persona: back at once, and said.
c = refused(sent('hello'), 'A', 'hello', true)
assert.equal(c.draft, 'hello')
assert.equal(awayNotice(c), true)
assert.equal(awayNotice(typed(c, 'hello!')), false, 'the notice goes once the text is edited')

// Left for another Persona: never into its box, only once back.
c = refused(typed(shownAs(sent('for A'), 'B'), 'for B'), 'A', 'for A', true)
assert.equal(c.draft, 'for B')
assert.equal(awayNotice(c), false)
c = shownAs(c, 'A')
assert.equal(c.draft, 'for A\nfor B', 'above what the box holds')
assert.equal(awayNotice(c), true)
assert.equal(shownAs(c, 'A'), c, 'showing the same Persona again changes nothing')

// Put back, then a Persona change before it is touched: it goes with its Persona,
// while what the person typed follows as a draft does (decisions.id=1016).
c = shownAs(c, 'B')
assert.equal(c.draft, 'for B')
assert.equal(shownAs(c, 'A').draft, 'for A\nfor B')
assert.equal(shownAs(refused(sent('x'), 'A', 'x', false), 'B').draft, '')
// Edited, it is the person's own draft and follows.
assert.equal(shownAs(typed(refused(sent('x'), 'A', 'x', false), 'x y'), 'B').draft, 'x y')

// Two refused while away are both kept.
c = refused(refused(shownAs(composer('A'), 'B'), 'A', 'one', true), 'A', 'two', true)
assert.equal(shownAs(c, 'A').draft, 'two\none')

// The turn re-sent after an approval leaves the box, so it cannot be sent twice.
c = refused(typed(sent('plan me'), 'typed since'), 'A', 'plan me', false)
assert.equal(takeForSend(c, 'plan me').draft, 'typed since')
assert.equal(takeForSend(refused(sent('plan me'), 'A', 'plan me', false), 'plan me').draft, '')
// A send of other text leaves the box alone.
assert.equal(takeForSend(typed(composer('A'), 'draft'), 'Continue').draft, 'draft')

// A send of other text leaves a refused message marked: it does not follow into
// another Persona's box, and it keeps its notice (Jason's ruling 2).
c = takeForSend(refused(sent('private to A'), 'A', 'private to A', true), 'Continue')
assert.equal(c.draft, 'private to A')
assert.equal(awayNotice(c), true)
assert.equal(shownAs(c, 'B').draft, '')
assert.equal(shownAs(shownAs(c, 'B'), 'A').draft, 'private to A')

// Two waiting, one re-sent (after an approval): the other stays marked.
c = refused(refused(shownAs(composer('A'), 'B'), 'A', 'one', true), 'A', 'two', true)
c = takeForSend(shownAs(c, 'A'), 'two')
assert.equal(c.draft, 'one')
assert.equal(awayNotice(c), true)
assert.equal(shownAs(c, 'B').draft, '')
assert.equal(shownAs(shownAs(c, 'B'), 'A').draft, 'one')

// Typed text below a refused one that is re-sent is the person's own, and follows.
c = takeForSend(refused(typed(sent('x'), 'mine'), 'A', 'x', false), 'x')
assert.equal(shownAs(c, 'B').draft, 'mine')

// The pane routes every draft change through this, and never drops a refused text.
const pane = readFileSync(new URL('./ChatPane.tsx', import.meta.url), 'utf8')
assert.ok(!pane.includes("current === '' ? text : current"))
assert.ok(pane.includes('if (box.persona !== personaId) setBox(shownAs(box, personaId))'))
assert.match(pane, /if \(chat\.stale\) \{\s*if \(result\.status !== 'ok' && !savedAnyway\(result\.error\)\) keep\(true\)/)

// items.id=908's typed answer to a draft check is a send like any other.
assert.ok(!/setDraft\(/.test(pane))
assert.match(pane, /if \(answered\.status === 'error' \|\| !answered\.data\) keep\(true\)/)

// items.id=823 IPC-7 (task 200 F3): a send refused after its turn was saved does not
// go back to the box (a second Send would store the turn twice), and the pane
// shows the chat as stored instead.
assert.equal(savedAnyway('turn_saved_no_reply'), true)
for (const other of ['plan_required', 'internal error', 'persona_not_found', '']) {
  assert.equal(savedAnyway(other), false, other)
}
const errorBranch = pane.slice(pane.indexOf("if (result.error === 'plan_required')"))
const saved = errorBranch.indexOf('if (savedAnyway(result.error))')
assert.ok(saved > 0, 'the error branch asks savedAnyway')
assert.ok(saved < errorBranch.indexOf('keep(false)'), 'before the text goes back to the box')
assert.match(errorBranch.slice(saved, errorBranch.indexOf('keep(false)')), /listMessages\(personaId, contextKey\)[\s\S]*return/)

console.log('heldSends.test.ts: all assertions passed')

// items.id=1105: the crisis resources that come with a refused send.
{
  const mark = '\u001ecrisis\u001e'
  const block = 'First line.\n\nUnited States: call 988.'
  // Every code, a code this build does not know, and an error with newlines of its own.
  for (const error of [
    'plan_required',
    'writing_model_needed',
    'turn_saved_no_reply',
    'persona_not_found',
    'api_chat_review_blocked',
    'not logged in',
    'internal error',
    'two lines:\nof an error\n',
    '',
  ]) {
    assert.deepEqual(splitRefusal(`${error}${mark}${block}`), { code: error, crisis: block }, error)
    assert.deepEqual(splitRefusal(error), { code: error, crisis: null }, error)
  }

  // The screen side. Source checks: the repo has no DOM test runner.
  const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8')
  const chat = read('./ChatPane.tsx')
  // Split once, before anything compares the error with a code, so plan_required
  // still opens the chooser when the block came with it.
  const split = chat.indexOf('const { code, crisis } = splitRefusal(result.error)')
  assert.ok(split > 0)
  assert.ok(chat.indexOf('result.error = code', split) > split)
  assert.ok(chat.indexOf("if (result.error === 'plan_required')") > split)
  // Set before a left chat returns early, so it is not lost with the chat.
  assert.ok(chat.indexOf('setRefusedCrisis(crisis)') < chat.indexOf("if (result.status !== 'ok' && !savedAnyway(result.error)) keep(true)"))
  // Cleared as a send starts, before a plan's re-send can bring it again.
  const send = chat.slice(chat.indexOf('const handleSend = useCallback('))
  assert.ok(send.indexOf('setRefusedCrisis(null)') < send.indexOf('.sendMessage('))
  // Its own alert, outside the transcript (which the open chooser can shrink), and
  // not tied to the chooser being closed.
  assert.match(
    chat,
    /<\/div>\s*\)\}\s*(\{\/\*[\s\S]*?\*\/\}\s*)?\{!collapsed && refusedCrisis && \(\s*<p role="alert" className="chat-pane__send-error chat-pane__crisis-block"/,
  )
  assert.match(read('./ChatPane.css'), /\.chat-pane__crisis-block \{[^}]*flex: 0 0 auto;[^}]*white-space: pre-wrap;/)
}
