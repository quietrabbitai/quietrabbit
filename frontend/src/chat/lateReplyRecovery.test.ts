// Plain-assertion test for lateReplyRecovery.ts (items.id=587), matching
// navShell/unsentChat.test.ts's convention: run directly on Node's
// built-in TypeScript support, no framework.
//
//   node --experimental-strip-types src/chat/lateReplyRecovery.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import {
  classifyRunStatus,
  emptyReplyNotice,
  findInFlightAssistantMessage,
  isIncompleteReply,
} from './lateReplyRecovery.ts'
import type { MessageInfo } from '../bindings.ts'

function msg(overrides: Partial<MessageInfo>): MessageInfo {
  return {
    id: crypto.randomUUID(),
    context_key: 'chat-1',
    sender: 'user',
    content: '',
    focus_run_id: null,
    created_at: '2026-08-09T00:00:00Z',
    is_error: false,
    personal_flagged: false,
    reply_status: 'complete',
    provider_id: null,
    model_id: null,
    kind: 'text',
    check_json: null,
    is_draft: false,
    ...overrides,
  }
}

// -- findInFlightAssistantMessage --------------------------------------

assert.equal(
  findInFlightAssistantMessage([]),
  null,
  'empty history has nothing in flight',
)

assert.equal(
  findInFlightAssistantMessage([
    msg({ sender: 'user', content: 'hi' }),
    msg({ sender: 'assistant', content: 'hello there', focus_run_id: 'run-1' }),
  ]),
  null,
  'a backfilled (non-empty) assistant row is not in flight',
)

assert.equal(
  findInFlightAssistantMessage([
    msg({ sender: 'user', content: 'hi' }),
    msg({ sender: 'assistant', content: '', focus_run_id: null }),
  ]),
  null,
  'an empty row with no focus_run_id is not a run placeholder at all',
)

{
  const inFlight = msg({ sender: 'assistant', content: '', focus_run_id: 'run-2' })
  const found = findInFlightAssistantMessage([
    msg({ sender: 'user', content: 'hi' }),
    inFlight,
  ])
  assert.equal(found?.id, inFlight.id, 'finds the empty placeholder with a focus_run_id')
}

{
  // Only the MOST RECENT in-flight row matters -- an older empty row from
  // a prior, now-resolved send (reached via a genuinely dead/paused
  // classification, not backfilled text) must not shadow a real later one.
  const older = msg({ sender: 'assistant', content: '', focus_run_id: 'run-old' })
  const newer = msg({ sender: 'assistant', content: '', focus_run_id: 'run-new' })
  const found = findInFlightAssistantMessage([
    msg({ sender: 'user', content: 'hi' }),
    older,
    msg({ sender: 'user', content: 'follow-up' }),
    newer,
  ])
  assert.equal(found?.id, newer.id, 'picks the most recent in-flight row, not an older one')
}

// -- classifyRunStatus ---------------------------------------------------

assert.equal(classifyRunStatus('running'), 'active')
assert.equal(classifyRunStatus('initializing'), 'active')
assert.equal(classifyRunStatus('failed'), 'dead')
assert.equal(classifyRunStatus('cancelled'), 'dead')
assert.equal(classifyRunStatus('paused'), 'inactive', 'a consent/Gate3 pause is not this component\'s concern')
assert.equal(classifyRunStatus('awaiting_user'), 'inactive')
assert.equal(classifyRunStatus('awaiting_feedback'), 'inactive')
assert.equal(classifyRunStatus('awaiting_extract_confirm'), 'inactive')
assert.equal(classifyRunStatus('awaiting_schedule'), 'inactive')
assert.equal(classifyRunStatus('complete'), 'inactive', 'should not normally coexist with empty content, but is not "dead" copy')
assert.equal(classifyRunStatus(null), 'inactive', 'an unknown run_id (Ok(None) from get_run_status) is treated conservatively, not as dead')

// -- emptyReplyNotice (items.id=817) ------------------------------------------
// What the transcript shows for the empty reply row a user's cancel of a run
// waiting to retry leaves behind (finalize_chat_reply marks it cancelled, with
// no text, and files the chat), so the bubble does not linger blank.

{
  const none = new Set<string>()
  const stopped = msg({
    sender: 'assistant',
    content: '',
    focus_run_id: 'run-c',
    reply_status: 'cancelled',
  })
  assert.equal(emptyReplyNotice(stopped, none), 'stopped', 'a cancelled empty reply says it was stopped')
  assert.equal(
    emptyReplyNotice(stopped, new Set(['run-c'])),
    'stopped',
    'stopped wins over didNotFinish: the user cancelled it, it did not fail',
  )
  assert.equal(
    emptyReplyNotice(msg({ sender: 'assistant', content: '', focus_run_id: 'run-d' }), new Set(['run-d'])),
    'didNotFinish',
    'a run confirmed dead with an empty reply keeps the existing notice',
  )
  assert.equal(
    emptyReplyNotice(msg({ sender: 'assistant', content: '', focus_run_id: 'run-live' }), none),
    null,
    'an in-flight placeholder (complete, empty) shows nothing special',
  )
  assert.equal(
    emptyReplyNotice(
      msg({ sender: 'assistant', content: 'partial text', reply_status: 'cancelled', focus_run_id: 'run-p' }),
      none,
    ),
    null,
    'a cancelled reply that kept its text shows that text',
  )
  assert.equal(
    emptyReplyNotice(msg({ sender: 'user', content: '', reply_status: 'cancelled' }), none),
    null,
    'only assistant replies',
  )
}

// -- isIncompleteReply (handoff 5 task 21, items.id=576) -----------------------
// A reply that kept its text but did not finish (a sign-out stopped the run
// after earlier paid steps, or a stream was stopped or cut) is shown with a
// note under it, so it is not read as a finished answer.
{
  const kept = msg({ sender: 'assistant', content: 'The paid draft.', reply_status: 'cancelled', focus_run_id: 'run-k' })
  assert.equal(isIncompleteReply(kept), true, 'a cancelled reply with text is marked incomplete')
  assert.equal(
    isIncompleteReply(msg({ sender: 'assistant', content: 'Cut text', reply_status: 'cut' })),
    true,
    'a cut reply with text is marked incomplete',
  )
  assert.equal(
    isIncompleteReply(msg({ sender: 'assistant', content: '', reply_status: 'cancelled' })),
    false,
    'an empty stopped reply has its own notice',
  )
  assert.equal(
  isIncompleteReply(msg({ sender: 'assistant', content: 'Long', reply_status: 'truncated' })),
  true,
  'a reply at its length limit says so',
)
assert.equal(
    isIncompleteReply(msg({ sender: 'assistant', content: 'Done.', reply_status: 'complete' })),
    false,
    'a finished reply has no note',
  )
  assert.equal(
    isIncompleteReply(msg({ sender: 'assistant', content: 'Failed.', reply_status: 'cancelled', is_error: true })),
    false,
    'an error message is not a kept reply',
  )
  assert.equal(
    isIncompleteReply(msg({ sender: 'user', content: 'hi', reply_status: 'cancelled' })),
    false,
    'only assistant replies',
  )
}

console.log('lateReplyRecovery.test.ts: all assertions passed')
