// Plain-assertion test for focusChat.ts and launchErrorText.ts (items.id=902).
//
//   node --experimental-strip-types src/focusScreen/focusChat.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import type { TFunction } from 'i18next'
import type { LaunchQuestionState, LaunchQuestionView, LaunchState } from '../bindings.ts'
import { createUnsentChat } from '../navShell/unsentChat.ts'
import {
  chosenLabel,
  focusChatView,
  focusOfChat,
  mustAsk,
  setUpQuestion,
  startable,
  storedAnswer,
} from './focusChat.ts'
import { launchErrorText } from './launchErrorText.ts'

const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8')

// --- the chat's Focus: no chat, a plain chat, a chat of a Focus ---
assert.equal(focusOfChat(null), 'quiet-rabbit-chat')
assert.equal(focusOfChat(createUnsentChat('p')), 'quiet-rabbit-chat')
assert.equal(createUnsentChat('p').focus_id, null)
assert.equal(focusOfChat(createUnsentChat('p', 'writing-assistant')), 'writing-assistant')

// --- New chat offers a Focus that has a screen AND that the Persona has ---
const has = (...ids: string[]) => ids.map((focus_id) => ({ focus_id }))
assert.deepEqual(startable(has('quiet-rabbit-chat', 'cloud-chat', 'writing-assistant', 'research-and-buy')), [
  'writing-assistant',
])
assert.deepEqual(startable(has('quiet-rabbit-chat', 'research-and-buy')), [])

// --- set-up asks the choice question only, never how much care (D3) ---
const option = (id: string, label: string) => ({ id, label, hint: '' })
const mode: LaunchQuestionView = {
  id: 'mode',
  kind: 'mode',
  asked: true,
  prompt: 'How much care should go into it?',
  default_option: 'medium',
  options: [option('medium', 'Careful'), option('high', 'Section by section')],
}
const kind: LaunchQuestionView = {
  id: 'kind',
  kind: 'choice',
  asked: true,
  prompt: 'What are you writing?',
  default_option: 'personal_note',
  options: [option('personal_note', 'Personal note'), option('cover_letter', 'Cover letter')],
}
assert.equal(setUpQuestion({ questions: [mode, kind] }), kind)
assert.equal(setUpQuestion({ questions: [mode] }), null)
assert.equal(setUpQuestion({ questions: [{ ...kind, asked: false }] }), null)

// --- what the chat answered ---
const state = (answer: string | null, more: Partial<LaunchQuestionState> = {}, oneTime = false): LaunchState => ({
  focus_id: 'writing-assistant',
  questions: [
    { question_id: 'mode', answer: null, effective: 'medium', from_default: true, stale: false },
    {
      question_id: 'kind',
      answer,
      effective: answer ?? 'personal_note',
      from_default: answer === null,
      stale: false,
      ...more,
    },
  ],
  run_change: null,
  one_time_chat: oneTime,
  defaults_apply: oneTime,
})
// The shipped default is no answer: nobody chose it, so it is asked and not named.
assert.equal(storedAnswer(kind, state(null)), null)
assert.equal(chosenLabel(kind, state(null)), null)
assert.equal(mustAsk(kind, state(null)), true)
assert.equal(chosenLabel(kind, state('cover_letter')), 'Cover letter')
assert.equal(mustAsk(kind, state('cover_letter')), false)
// A stale answer would stop the run: asked again.
assert.equal(mustAsk(kind, state('gone', { stale: true })), true)
// Nothing can be saved in a one-time chat: it goes on.
assert.equal(mustAsk(kind, state(null, {}, true)), false)
assert.equal(mustAsk(null, state(null)), false)
// A type of the person's own is an answer this list cannot name.
assert.equal(mustAsk(kind, state('custom:1')), false)
assert.equal(chosenLabel(kind, state('custom:1')), null)

// --- what stands on the screen: [card, no message may go out, Change] ---
const view = (phase: Parameters<typeof focusChatView>[0], fresh = true, changing = false, oneTime = false) => {
  const v = focusChatView(phase, { fresh, changing, oneTime })
  return [v.card, v.blocked, v.change]
}
assert.deepEqual(view('plain'), ['none', false, false])
// No message goes out before the question is answered, also while it loads or when it
// could not be read, in a new chat and in one that has messages.
for (const fresh of [true, false]) {
  assert.deepEqual(view('loading', fresh), ['none', true, false])
  assert.deepEqual(view('failed', fresh), ['error', true, false])
  assert.deepEqual(view('ask', fresh), ['question', true, false])
}
assert.deepEqual(view('ready'), ['none', false, true])
assert.deepEqual(view('ready', true, true), ['question', true, false])
// Once a message was sent the answer is not changed any more.
assert.deepEqual(view('ready', false), ['none', false, false])
assert.deepEqual(view('ready', false, true), ['none', false, false])
assert.deepEqual(view('ready', true, false, true), ['none', false, false])

// --- every error code of the launch commands has its text on screen ---
const en = JSON.parse(read('../i18n/en.json')) as { launch: { error: Record<string, string> } }
const t = ((key: string) => en.launch.error[key.replace('launch.error.', '')] ?? key) as unknown as TFunction
const rust = read('../../../src-tauri/src/commands/launch.rs')
const listed = /pub const ERROR_CODES: \[&str; \d+\] = \[([^\]]*)\]/.exec(rust)
assert.ok(listed)
const codes = [...listed[1].matchAll(/"([a-z_]+)"/g)].map((m) => m[1])
assert.ok(codes.length >= 10)
for (const code of codes) assert.equal(launchErrorText(t, code), en.launch.error[code], code)

// --- the host: the chat's own Focus reaches the chat, which is never hidden or
// remounted: it holds crisis resources, a review window or a refused text ---
const pane = read('../navShell/CloudChatAccessPane.tsx')
assert.ok(pane.includes('focusId = focusOfChat(shownChat)'))
const mounted = /<ChatPane\n[\s\S]*?setUp=/.exec(pane)
assert.ok(mounted && !/\b(key|hidden)=/.test(mounted[0]))
assert.equal(pane.match(/<ChatPane\n/g)?.length, 1)
// Every way to send goes through handleSend, which asks first.
const chat = read('../chat/ChatPane.tsx')
assert.ok(/const handleSend = useCallback\(\(resend\?: string\) => \{\n\s+if \(sendBlocked\) return\n/.test(chat))

console.log('focusChat.test.ts: all assertions passed')
