// The copy review's outcomes (items.id=416, 501, 498), with its effects faked.
//
//   node --experimental-strip-types src/copyReview/copyReviewFlow.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import {
  COPY_REVIEW_DISPLAY_HOLD_MS,
  COPY_REVIEW_MIN_HOLD_MS,
  COPY_REVIEW_NOTICE_HOLD_MS,
  COPY_REVIEW_TRANSIENT_ACTIVATION_CAP_MS,
  createCopyReviewFlow,
  recordedWrite,
  type CopyReviewState,
  type FlowPayload,
  type ReviewData,
  type SlowReview,
} from './copyReviewFlow.ts'
import type { ElementDecision } from '../cloudChatAccess/consentDecisions.ts'
import { COPY_REVIEW_RUN_ID_PREFIX } from '../chat/copyDecisions.ts'

type Answer = { status: 'ok'; data: ReviewData } | { status: 'error' }

const approved = (over: Partial<ReviewData> = {}): Answer => ({
  status: 'ok',
  data: {
    approved: true,
    pending_consent: false,
    plain_language: null,
    auto_resolved: [],
    ...over,
  },
})
const kept = (start: number, end: number) => ({
  start_byte: start,
  end_byte: end,
  decision: 'keep_private',
  suggestion_text: null,
  user_modified_text: null,
})

// Reads the phase through a call, so an earlier assert does not narrow it.
const phaseOf = (h: { state: CopyReviewState<FlowPayload> }): string => h.state.phase

const flush = async () => {
  for (let i = 0; i < 20; i++) await Promise.resolve()
}

interface Harness {
  written: string[]
  submitted: string[]
  requests: ((a: Answer) => void)[]
  state: CopyReviewState<FlowPayload>
  writeRefused: boolean
  submitStatus: string
  flow: ReturnType<typeof createCopyReviewFlow<FlowPayload>>
  advance(ms: number): Promise<void>
  answer(a: Answer, which?: number): Promise<void>
}

function harness(slow: SlowReview): Harness {
  let now = 0
  let next = 1
  const timers = new Map<number, { at: number; fn: () => void }>()
  const written: string[] = []
  const submitted: string[] = []
  const requests: ((a: Answer) => void)[] = []
  const h: Harness = {
    written,
    submitted,
    requests,
    state: { phase: 'idle' } as CopyReviewState<FlowPayload>,
    writeRefused: false,
    submitStatus: 'ok',
    flow: createCopyReviewFlow<FlowPayload>({
      slow,
      request: () => new Promise<Answer>((done) => requests.push(done)),
      submit: (runId) => {
        submitted.push(runId)
        return Promise.resolve({ status: h.submitStatus })
      },
      write: (text) => {
        if (h.writeRefused) return Promise.reject(new Error('NotAllowedError'))
        written.push(text)
        return Promise.resolve()
      },
      onState: (s) => {
        h.state = s
      },
      setTimeout: (fn, ms) => {
        const id = next++
        timers.set(id, { at: now + ms, fn })
        return id
      },
      clearTimeout: (id) => void timers.delete(id),
    }),
    async advance(ms: number) {
      const end = now + ms
      for (;;) {
        await flush()
        const due = [...timers].filter(([, t]) => t.at <= end).sort((a, b) => a[1].at - b[1].at)[0]
        if (!due) break
        timers.delete(due[0])
        now = due[1].at
        due[1].fn()
      }
      now = end
      await flush()
    },
    async answer(a: Answer, which = requests.length - 1) {
      requests[which](a)
      await flush()
    },
  }
  return h
}

// Approved, fast, native: written, and nothing is said.
{
  const h = harness('fail')
  h.flow.run('a plain reply', 'native')
  await h.answer(approved())
  assert.deepEqual(h.written, ['a plain reply'])
  assert.equal(phaseOf(h), 'idle')
}

// Approved from a button: written and confirmed, then cleared.
{
  const h = harness('fail')
  h.flow.run('a plain reply', 'button')
  await h.answer(approved())
  assert.equal(phaseOf(h), 'passed')
  await h.advance(COPY_REVIEW_DISPLAY_HOLD_MS)
  assert.equal(phaseOf(h), 'idle')
}

// A remembered keep-private: copied with [removed], and said so even on a
// silent native copy, long enough to read.
{
  const h = harness('fail')
  h.flow.run('Ring Ann today', 'native')
  await h.answer(approved({ auto_resolved: [kept(5, 8)] }))
  assert.deepEqual(h.written, ['Ring [removed] today'])
  assert.deepEqual(h.state, { phase: 'passed', source: 'native', removed: true })
  await h.advance(COPY_REVIEW_NOTICE_HOLD_MS - 1)
  assert.equal(phaseOf(h), 'passed')
}

// Nothing left but removed places: the clipboard is not touched.
{
  const h = harness('fail')
  h.flow.run('Ann, 12.', 'button')
  await h.answer(approved({ auto_resolved: [kept(0, 3), kept(5, 7)] }))
  assert.deepEqual(h.written, [])
  assert.equal(phaseOf(h), 'nothing-left')
}

// Blocked: the reason is shown, nothing is written.
{
  const h = harness('offer')
  h.flow.run('text', 'button')
  await h.answer(approved({ approved: false, plain_language: 'not this one' }))
  assert.deepEqual(h.written, [])
  assert.deepEqual(h.state, { phase: 'blocked', source: 'button', message: 'not this one' })
}

// Flagged: the window, the recorded answers, then the decided text. The
// consent_request arrives before the command's own answer.
const keep: ElementDecision = {
  span_id: 's1',
  decision: 'keep_private',
  suggestion_text: null,
  user_modified_text: null,
  category: 'private_person',
  fact_key: null,
  remember: 'no',
}
const payload = {
  focus_run_id: `${COPY_REVIEW_RUN_ID_PREFIX}p-1`,
  spans: [{ span_id: 's1', start_byte: 5, end_byte: 8 }],
}
const flagged = approved({ approved: false, pending_consent: true })
{
  const h = harness('fail')
  h.flow.run('Ring Ann today', 'native')
  h.flow.receivePayload({ ...payload, focus_run_id: 'step-review-1' })
  h.flow.receivePayload(payload)
  await h.answer(flagged)
  assert.equal(phaseOf(h), 'awaiting-consent')
  assert.deepEqual(h.written, [])
  h.flow.resolve([keep])
  await flush()
  assert.deepEqual(h.submitted, [payload.focus_run_id])
  assert.deepEqual(h.written, ['Ring [removed] today'])
  assert.deepEqual(h.state, { phase: 'passed', source: 'native', removed: true })
}

// Flagged and every part kept private: the answers are recorded, nothing copied.
{
  const h = harness('fail')
  h.flow.run('Ann', 'button')
  h.flow.receivePayload({ ...payload, spans: [{ span_id: 's1', start_byte: 0, end_byte: 3 }] })
  await h.answer(flagged)
  h.flow.resolve([keep])
  await flush()
  assert.deepEqual(h.submitted, [payload.focus_run_id])
  assert.deepEqual(h.written, [])
  assert.equal(phaseOf(h), 'nothing-left')
}

// Offsets that cannot be applied, or answers that cannot be recorded: the
// original is never written.
{
  const h = harness('fail')
  h.flow.run('Ann', 'button')
  h.flow.receivePayload({ ...payload, spans: [{ span_id: 's1', start_byte: 0, end_byte: 99 }] })
  await h.answer(flagged)
  h.flow.resolve([keep])
  await flush()
  assert.deepEqual(h.written, [])
  assert.equal(phaseOf(h), 'failed')

  h.submitStatus = 'error'
  h.flow.run('Ring Ann today', 'button')
  h.flow.receivePayload(payload)
  await h.answer(flagged)
  h.flow.resolve([keep])
  await flush()
  assert.deepEqual(h.written, [])
  assert.equal(phaseOf(h), 'failed')
}
{
  const h = harness('fail')
  h.flow.run('Ann', 'button')
  await h.answer(approved({ auto_resolved: [kept(0, 99)] }))
  assert.deepEqual(h.written, [])
  assert.equal(phaseOf(h), 'failed')
}

// "Don't copy" writes and records nothing.
{
  const h = harness('fail')
  h.flow.run('Ring Ann today', 'button')
  h.flow.receivePayload(payload)
  await h.answer(flagged)
  h.flow.decline()
  assert.equal(phaseOf(h), 'idle')
  assert.deepEqual([h.written, h.submitted], [[], []])
}

// Slow, chat: fails at the cap, and a late answer writes nothing.
{
  const h = harness('fail')
  h.flow.run('long', 'button')
  await h.advance(COPY_REVIEW_TRANSIENT_ACTIVATION_CAP_MS + COPY_REVIEW_MIN_HOLD_MS)
  assert.equal(phaseOf(h), 'failed')
  await h.answer(approved())
  assert.deepEqual(h.written, [])
  assert.equal(phaseOf(h), 'failed')
}

// Slow, Library: it finishes, writes nothing by itself, and copies on the click.
{
  const h = harness('offer')
  h.flow.run('long', 'button')
  await h.advance(15_000)
  assert.equal(phaseOf(h), 'scanning')
  await h.answer(approved())
  await h.advance(COPY_REVIEW_MIN_HOLD_MS)
  assert.equal(phaseOf(h), 'ready')
  await h.advance(60_000)
  assert.equal(phaseOf(h), 'ready', 'it waits for the click')
  assert.deepEqual(h.written, [])
  h.flow.copyNow()
  await flush()
  assert.deepEqual(h.written, ['long'])
  assert.equal(phaseOf(h), 'passed')
}

// A write the clipboard refuses: Library offers the click, chat says it failed.
for (const [slow, phase] of [
  ['offer', 'ready'],
  ['fail', 'failed'],
] as const) {
  const h = harness(slow)
  h.writeRefused = true
  h.flow.run('text', 'button')
  await h.answer(approved())
  assert.equal(phaseOf(h), phase)
}

// A dropped review (another document chosen) does nothing when it answers.
{
  const h = harness('offer')
  h.flow.run('first document', 'button')
  h.flow.reset()
  await h.answer(approved())
  await h.advance(10_000)
  assert.deepEqual(h.written, [])
  assert.equal(phaseOf(h), 'idle')
}

// Library: only the newest request counts.
{
  const h = harness('offer')
  h.flow.run('first', 'button')
  h.flow.run('second', 'button')
  await h.answer(approved(), 0)
  assert.deepEqual(h.written, [])
  await h.answer(approved(), 1)
  assert.deepEqual(h.written, ['second'])
}

// A silent pass after a confirmed one leaves no old outcome on screen.
{
  const h = harness('fail')
  h.flow.run('one', 'button')
  await h.answer(approved())
  h.flow.run('two', 'native')
  await h.answer(approved())
  await h.advance(10_000)
  assert.equal(phaseOf(h), 'idle')
}

// items.id=1089: the clipboard is written only after the copy is recorded.
{
  const calls: string[] = []
  const to = (status: string) =>
    recordedWrite(
      async () => {
        calls.push('record')
        return { status }
      },
      async (text) => {
        calls.push(`write ${text}`)
      },
    )
  await to('ok')('a')
  await assert.rejects(to('error')('b'))
  assert.deepEqual(calls, ['record', 'write a', 'record'])
}

console.log('copyReviewFlow.test.ts: all assertions passed')
