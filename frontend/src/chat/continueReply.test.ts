// Plain-assertion test for continueReply.ts (items.id=1079):
//   node --experimental-strip-types src/chat/continueReply.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { CONTINUE_MESSAGE, continuableReplyId } from './continueReply.ts'
import type { MessageInfo } from '../bindings.ts'

function msg(overrides: Partial<MessageInfo>): MessageInfo {
  return {
    id: 'r1',
    context_key: 'chat-1',
    sender: 'assistant',
    content: 'Half a story',
    focus_run_id: 'run-1',
    created_at: '2026-12-24T00:00:00Z',
    is_error: false,
    personal_flagged: false,
    reply_status: 'truncated',
    provider_id: null,
    model_id: null,
    kind: 'text',
    check_json: null,
    is_draft: false,
    ...overrides,
  }
}

assert.equal(continuableReplyId([msg({})], false), 'r1')
assert.equal(continuableReplyId([], false), null)
assert.equal(continuableReplyId([msg({})], true), null, 'busy')
for (const [why, other] of Object.entries({
  'a finished reply': msg({ reply_status: 'complete' }),
  'a broken reply': msg({ reply_status: 'cut' }),
  'a stopped reply (measured, under the mark)': msg({ reply_status: 'cancelled' }),
  'a cut reply with no text': msg({ content: '' }),
  'a failure message': msg({ is_error: true }),
  'a provider reply': msg({ provider_id: 'p1' }),
  "the user's own message": msg({ sender: 'user' }),
})) {
  assert.equal(continuableReplyId([other], false), null, why)
}
assert.equal(
  continuableReplyId([msg({}), msg({ id: 'u2', sender: 'user', reply_status: 'complete' })], false),
  null,
  'only under the newest message',
)

assert.equal(CONTINUE_MESSAGE, 'Continue')
// The pane sends it through handleSend, as typing does.
const pane = readFileSync(new URL('./ChatPane.tsx', import.meta.url), 'utf8')
assert.match(pane, /handleSend\(CONTINUE_MESSAGE\)/)
assert.match(pane, /continuableReplyId\(messages, isGenerating \|\| sending\)/)
