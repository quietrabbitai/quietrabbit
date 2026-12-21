// node --experimental-strip-types src/focusScreen/focusScreenState.test.ts
import assert from 'node:assert/strict'
import { focusScreenView, type FocusScreenInput } from './focusScreenState.ts'

const q = (id: string, asked: boolean) => ({ id, asked })
const st = (question_id: string, stale = false) => ({
  question_id,
  answer: null,
  effective: 'x',
  from_default: true,
  stale,
})
const input = (over: Partial<FocusScreenInput> = {}): FocusScreenInput => ({
  questions: [q('mode', true), q('kind', true)],
  launch: { one_time_chat: false, defaults_apply: false, questions: [st('mode'), st('kind')] },
  planRequired: false,
  planApproved: false,
  runStatus: null,
  trayCount: 0,
  ...over,
})

// Set up: questions shown and saved.
let v = focusScreenView(input())
assert.equal(v.kind, 'set_up')
assert.ok(v.showQuestions && v.canSubmitAnswers && !v.defaultsApply && !v.staleAnswer)

// A Focus with no question (or only presets) goes straight to the chat.
v = focusScreenView(input({ questions: [q('preset', false)], launch: { one_time_chat: false, defaults_apply: false, questions: [] } }))
assert.equal(v.kind, 'set_up')
assert.ok(!v.showQuestions && !v.canSubmitAnswers)
assert.equal(focusScreenView(input({ questions: [] })).showQuestions, false)

// A one-time chat shows the defaults and offers no submit.
v = focusScreenView(input({ launch: { one_time_chat: true, defaults_apply: true, questions: [st('mode')] } }))
assert.ok(v.showQuestions && !v.canSubmitAnswers && v.defaultsApply)

// While the launch state loads nothing claims one-time.
v = focusScreenView(input({ launch: null }))
assert.ok(v.canSubmitAnswers && !v.defaultsApply)

// A stale stored answer is flagged.
assert.ok(focusScreenView(input({ launch: { one_time_chat: false, defaults_apply: false, questions: [st('kind', true)] } })).staleAnswer)

// plan_required goes to Plan; an approved plan shows the chip and no plan state.
assert.equal(focusScreenView(input({ planRequired: true })).kind, 'plan')
v = focusScreenView(input({ planRequired: true, planApproved: true }))
assert.equal(v.kind, 'set_up')
assert.ok(v.showApprovedChip)

// Working, Needs you, Done.
assert.equal(focusScreenView(input({ runStatus: 'running', planApproved: true })).kind, 'working')
assert.ok(focusScreenView(input({ runStatus: 'running', planApproved: true })).showApprovedChip)
for (const s of ['awaiting_user', 'awaiting_feedback', 'awaiting_schedule']) {
  assert.equal(focusScreenView(input({ runStatus: s })).kind, 'needs_you', s)
}
assert.equal(focusScreenView(input({ runStatus: 'running', trayCount: 1 })).kind, 'needs_you')
assert.equal(focusScreenView(input({ runStatus: 'complete' })).kind, 'done')
// A tray item never hides Done.
assert.equal(focusScreenView(input({ runStatus: 'complete', trayCount: 2 })).kind, 'done')
// A run that failed or was cancelled goes back to set up (or the plan it needs).
assert.equal(focusScreenView(input({ runStatus: 'failed' })).kind, 'set_up')
assert.equal(focusScreenView(input({ runStatus: 'cancelled', planRequired: true })).kind, 'plan')
// An unknown status is working, never done.
assert.equal(focusScreenView(input({ runStatus: 'something_new' })).kind, 'working')

console.log('focusScreenState.test.ts: all assertions passed')
