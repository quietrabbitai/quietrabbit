// Plain-assertion test for the parked-run read (items.id=1068):
//
//   node --experimental-strip-types src/runPlan/parkedRun.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import type { MessageInfo, RunParkView } from '../bindings.ts'
import { latestReads } from '../lib/reads.ts'
import { simulatedPlan } from './devSimulatedRunPlan.ts'
import {
  codeRowRunIds,
  codeRowText,
  findParkedRun,
  followPlan,
  isNewReply,
  localCanHelp,
  MAX_PARK_CANDIDATES,
  parkCandidates,
  replyRow,
  RunMoves,
  startedAgain,
  type ParkReads,
} from './parkedRun.ts'
import { onReviewDeclined, reviewDeclined } from '../stepReview/declined.ts'
import type { PlanResult } from './runPlanFlow.ts'

function reply(runId: string, over: Partial<MessageInfo> = {}): MessageInfo {
  return {
    id: `m-${runId}`,
    context_key: 'chat-1',
    sender: 'assistant',
    content: 'done',
    focus_run_id: runId,
    created_at: '2026-12-23T00:00:00Z',
    is_error: false,
    personal_flagged: false,
    reply_status: 'complete',
    provider_id: null,
    model_id: null,
    kind: 'text',
    check_json: null,
    is_draft: false,
    ...over,
  }
}

const ok = <T>(data: T): Promise<PlanResult<T>> => Promise.resolve({ status: 'ok', data })

function park(runId: string): RunParkView {
  return { run_id: runId, action_id: 'draft', code: 'step_review.blocked', params_json: '{}' }
}

/** A backend holding these statuses; every parked run has a park unless listed. */
function backend(statuses: Record<string, string>, unparked: string[] = []) {
  const calls = { status: [] as string[], park: [] as string[] }
  const api: ParkReads = {
    getRunStatus: (id) => {
      calls.status.push(id)
      return ok(statuses[id] ?? null)
    },
    getRunPark: (id) => {
      calls.park.push(id)
      return ok(unparked.includes(id) ? null : park(id))
    },
  }
  return { api, calls }
}

const fresh = () => latestReads().begin()
const find = (api: ParkReads, ids: string[], moves = new RunMoves(), settled = new Set<string>()) =>
  findParkedRun(api, ids, settled, moves, fresh())

// T1 a run parked while the pane was closed: the chat's rows alone find its notice.
{
  const rows = [reply('run-1', { content: 'step_review.blocked', is_error: true })]
  const { api, calls } = backend({ 'run-1': 'awaiting_user' })
  assert.deepEqual(await find(api, parkCandidates(rows, 'chat-1')), { runId: 'run-1', code: 'step_review.blocked' })
  assert.deepEqual(calls.park, ['run-1'], 'the park is read once')
}

// T2 candidates: this chat's replies only, newest first, distinct, bounded.
{
  const rows = [
    reply('old'),
    reply('other-chat', { context_key: 'chat-2' }),
    reply('user-row', { sender: 'user' }),
    reply('none', { focus_run_id: null }),
    reply('new'),
    reply('new', { id: 'again' }),
  ]
  assert.deepEqual(parkCandidates(rows, 'chat-1'), ['new', 'old'])
  const many = Array.from({ length: 14 }, (_, i) => reply(`run-${i}`))
  const ids = parkCandidates(many, 'chat-1')
  assert.equal(ids.length, MAX_PARK_CANDIDATES)
  assert.equal(MAX_PARK_CANDIDATES, 10)
  assert.equal(ids[0], 'run-13')

  // The newest awaiting_user run, not the newest reply.
  const { api, calls } = backend({ new: 'complete', old: 'awaiting_user', older: 'awaiting_user' })
  assert.equal((await find(api, ['new', 'old', 'older']))?.runId, 'old')
  assert.deepEqual(calls.park, ['old'])
}

// T3 no park is read for a run that is not awaiting_user, and finished runs are asked once.
{
  const settled = new Set<string>()
  const { api, calls } = backend({ a: 'running', b: 'complete', c: 'cancelled', d: 'failed', e: 'paused' })
  assert.equal(await find(api, ['a', 'b', 'c', 'd', 'e', 'f'], new RunMoves(), settled), null)
  assert.deepEqual(calls.park, [])
  assert.deepEqual([...settled], ['b', 'c', 'd'])
  calls.status.length = 0
  await find(api, ['a', 'b', 'c', 'd'], new RunMoves(), settled)
  assert.deepEqual(calls.status, ['a'])

  // A parked run with no park row (a hand-off pause) shows nothing, and ends the search.
  const none = backend({ a: 'awaiting_user', b: 'awaiting_user' }, ['a'])
  assert.equal(await find(none.api, ['a', 'b']), null)
  assert.deepEqual(none.calls.park, ['a'])

  // A call that fails or throws shows nothing and does not throw.
  const broken: ParkReads = {
    getRunStatus: () => Promise.reject(new Error('gone')),
    getRunPark: () => ok(null),
  }
  assert.equal(await find(broken, ['a']), null)
}

// T4 a read overtaken by the chat or by an event is dropped.
{
  const reads = latestReads()
  const read = reads.begin()
  const { api } = backend({ a: 'awaiting_user' })
  const stale = findParkedRun(api, ['a'], new Set(), new RunMoves(), read)
  reads.cancel()
  assert.equal(await stale, null)

  // The chat changes while the park itself is being read.
  const late = latestReads()
  const lateRead = late.begin()
  const switching: ParkReads = {
    getRunStatus: () => ok('awaiting_user'),
    getRunPark: (id) => {
      late.cancel()
      return ok(park(id))
    },
  }
  assert.equal(await findParkedRun(switching, ['a'], new Set(), new RunMoves(), lateRead), null)

  for (const happens of [(m: RunMoves) => m.noteMoved('a'), (m: RunMoves) => m.notePark()]) {
    const moves = new RunMoves()
    const during: ParkReads = {
      getRunStatus: () => ok('awaiting_user'),
      getRunPark: (id) => {
        happens(moves)
        return ok(park(id))
      },
    }
    assert.equal(await find(during, ['a'], moves), null)
  }
  // Another run moving on changes nothing.
  const moves = new RunMoves()
  const other: ParkReads = {
    getRunStatus: () => ok('awaiting_user'),
    getRunPark: (id) => {
      moves.noteMoved('b')
      return ok(park(id))
    },
  }
  assert.equal((await find(other, ['a'], moves))?.runId, 'a')
}

// Try again on a parked run: the code the park left is not the new reply, even when the
// pane's copy of the row was still empty (the park event came before any reload).
{
  const code = { sender: 'assistant', is_error: true, content: 'step_review.blocked' }
  const real = { sender: 'assistant', is_error: false, content: 'Here is the draft.' }
  for (const staleContent of ['', 'step_review.blocked']) {
    const baseline = { runId: 'a', staleContent }
    assert.equal(isNewReply(code, 'a', baseline), false, `stale ${staleContent}`)
    assert.equal(isNewReply(real, 'a', baseline), true)
  }
  // Without a resume of this run the row is final: the poll must end on it.
  assert.equal(isNewReply(code, 'a', null), true)
  assert.equal(isNewReply(code, 'a', { runId: 'b', staleContent: '' }), true)
}

// T5 local is offered only for a plan step whose local card can be chosen.
{
  const reads = (actionId: string | null, plan: () => ReturnType<typeof getPlan>) => ({
    getRunPark: (id: string) => ok(actionId === null ? null : { ...park(id), action_id: actionId }),
    getRunPlan: plan,
  })
  function getPlan(mode: 'local' | 'too_weak') {
    return ok(simulatedPlan(mode, 'writing-assistant'))
  }
  assert.equal(await localCanHelp(reads('draft', () => getPlan('local')), 'a'), true)
  assert.equal(await localCanHelp(reads('other-step', () => getPlan('local')), 'a'), false, 'not a model-block step')
  assert.equal(await localCanHelp(reads('draft', () => getPlan('too_weak')), 'a'), false, 'local is below the bar')
  const noPlan = () => Promise.resolve({ status: 'error' as const, error: 'no_plan' })
  assert.equal(await localCanHelp(reads('draft', noPlan), 'a'), false)
  assert.equal(await localCanHelp(reads('draft', () => Promise.reject(new Error('gone'))), 'a'), false)
  let asked = false
  assert.equal(
    await localCanHelp(reads(null, () => ((asked = true), getPlan('local'))), 'a'),
    false,
  )
  assert.equal(asked, false, 'no park, no plan read')
}

// The pane's wiring. No component harness exists, so these are source checks.
{
  const src = fs.readFileSync(new URL('../chat/ChatPane.tsx', import.meta.url), 'utf8')
  assert.equal(src.split('findParkedRun(').length - 1, 1, 'one place reads the parked run')
  const resume = src.slice(src.indexOf('const resumeParkedRun = useCallback('), src.indexOf('const handleStopAction'))
  assert.match(resume, /followRun\(runId, row\?\.content \?\? ''\)/)
  // One copy of the baseline code, shared by the pane's own resume and a followed one.
  const follow = src.slice(src.indexOf('const followRun = useCallback'), src.indexOf('// items.id=1068: a run resumed outside'))
  assert.match(follow, /resumingRef\.current = baseline\s+setResuming\(baseline\)\s+setActiveRunId\(runId\)/)
  assert.equal(src.split('isNewReply(liveRow, activeRunId, resumingRef.current)').length - 1, 3, 'every content poll')
  assert.doesNotMatch(src, /isFreshReply\(/)
  assert.match(src, /if \(status !== 'awaiting_user'\) runMoves\.noteMoved\(runId\)\s+if \(!chatRunIdsRef/)
  assert.match(src, /runMoves\.notePark\(\)\s+setRunStop\(\{ runId, code \}\)/)
}


// Every place ChatPane prints a reply's text goes past the code check.
{
  const src = fs.readFileSync(new URL('../chat/ChatPane.tsx', import.meta.url), 'utf8')
  assert.match(src, /codeRowOf\(m, runStop\?\.runId \?\? null\)/, 'the transcript row')
  assert.match(src, /: codeRow !== null\s+\? codeText/, 'the reply text')
  assert.match(src, /sentence=\{codeRow === null \? m\.content : codeText\}/, 'the final failure notice')
  assert.match(src, /codeRowOf\(lastAssistantMessage, null\)[\s\S]*?: snippetCodeRow === null\s+\? lastAssistantMessage\.content/, 'the collapsed strip')
  assert.match(src, /codeRowOf\(announced, null\)/, 'the screen reader announcement')
}

// The offer and the alignment rider.
{
  const src = fs.readFileSync(new URL('../chat/ChatPane.tsx', import.meta.url), 'utf8')
  assert.match(src, /actions=\{stopActions\(runStop\.code, localHelpsFor === runStop\)\}/)
  assert.match(src, /if \(!read\.stale && helps\) setLocalHelpsFor\(runStop\)/)
  const css = fs.readFileSync(new URL('./runPlan.css', import.meta.url), 'utf8')
  assert.match(css, /\.run-plan,\n\.run-stop \{\n {2}text-align: left;/)
}

// U3: a run resumed from the review dialog.
const REVIEW = 'step_review.required'
const parkedRow = reply('a', { content: REVIEW, is_error: true })
const rowContext = parkedRow.context_key

// The status event starts a follow only for a parked run of THIS chat that runs again.
{
  const rows = [parkedRow]
  assert.equal(startedAgain('running', 'a', rows, rowContext, false), true)
  // The "running" event beats the pane's own reload: its copy of the row is still empty.
  assert.equal(startedAgain('running', 'a', [reply('a', { content: '' })], rowContext, true), true)
  assert.equal(startedAgain('running', 'a', [reply('a', { content: '' })], rowContext, false), false, 'never parked')
  assert.equal(startedAgain('awaiting_user', 'a', rows, rowContext, true), false)
  assert.equal(startedAgain('running', 'b', rows, rowContext, true), false, 'a run of another chat or Persona')
  assert.equal(startedAgain('running', 'a', rows, 'another-chat', true), false, "the previous chat's rows")
}

// What following does, from the row and status read once the pane is idle.
{
  assert.deepEqual(followPlan(parkedRow, 'running'), { staleContent: REVIEW })
  assert.deepEqual(followPlan(parkedRow, 'complete'), { staleContent: REVIEW }, 'the reply is still being saved')
  assert.equal(followPlan(reply('a', { content: 'the reply' }), 'complete'), null, 'already there: nothing to track')
  assert.equal(followPlan(reply('a', { content: 'it failed', is_error: true }), 'failed'), null)
  assert.equal(followPlan(parkedRow, 'awaiting_user'), null, 'parked again')
  assert.equal(followPlan(parkedRow, 'cancelled'), null)
  assert.equal(followPlan(undefined, 'running'), null)
  // While followed, the code is not the reply; the reply that replaces it is.
  const baseline = { runId: 'a', staleContent: REVIEW }
  assert.equal(isNewReply(parkedRow, 'a', baseline), false)
  assert.equal(isNewReply(reply('a', { content: 'the reply' }), 'a', baseline), true)
  assert.equal(replyRow([parkedRow], 'a', 'another-chat'), undefined)
}

// The row never says "didn't finish" for a run that is working or waiting for its review.
{
  const other = reply('a', { content: 'step_review.blocked', is_error: true })
  for (const m of [parkedRow, other]) {
    assert.equal(codeRowText(m, null, undefined, false), 'blank', 'status not read yet')
    assert.equal(codeRowText(m, null, 'running', false), 'blank')
    assert.equal(codeRowText(m, null, 'initializing', false), 'blank')
    assert.equal(codeRowText(m, null, 'complete', true), 'blank', 'still being followed')
    assert.equal(codeRowText(m, null, 'cancelled', false), 'didNotFinish')
    assert.equal(codeRowText(m, 'a', 'awaiting_user', false), 'blank', 'the notice says why')
  }
  assert.equal(codeRowText(parkedRow, null, 'awaiting_user', false), 'blank', 'waiting for its review')
  assert.equal(codeRowText(other, null, 'awaiting_user', false), 'didNotFinish', 'D2 for other parks')
  assert.equal(codeRowText(reply('a', { content: 'hello' }), null, undefined, false), null)
  assert.deepEqual(codeRowRunIds([parkedRow, reply('b', { content: 'hello' })], rowContext), ['a'])
  assert.deepEqual(codeRowRunIds([parkedRow], 'another-chat'), [])
}

// A declined review is told to whoever is listening.
{
  const heard: string[] = []
  const off = onReviewDeclined((id) => heard.push(id))
  reviewDeclined('a')
  off()
  reviewDeclined('b')
  assert.deepEqual(heard, ['a'])
}

// Wiring of U3 (source checks).
{
  const src = fs.readFileSync(new URL('../chat/ChatPane.tsx', import.meta.url), 'utf8')
  assert.match(src, /startedAgain\(status, runId, messagesRef\.current, contextKey, seenParkedRuns\.has\(runId\)\)\) \{\s+setFollowRunId\(runId\)/)
  // Followed only when idle, so the pane's own resume is never tracked twice.
  assert.match(src, /if \(followRunId === null \|\| !idle\) return/)
  assert.match(src, /if \(plan\) followRun\(followRunId, plan\.staleContent\)/)
  // The row is read once on reattaching.
  assert.match(src, /if \(resumingRef\.current\?\.runId === activeRunId\) \{\s+chatApi\.listMessages/)
  assert.match(src, /onReviewDeclined\(\(runId\) => \{\s+if \(!chatRunIdsRef\.current\.has\(runId\)\) return/)
  assert.match(src, /if \(isActiveStatus\(status\)\) \{\s+seenParkedRuns\.add\(runId\)\s+setFollowRunId\(runId\)/)
  const api = fs.readFileSync(new URL('../stepReview/stepReviewApi.ts', import.meta.url), 'utf8')
  assert.match(api, /if \(r\.status === 'ok' && r\.data\) reviewDeclined\(runId\)/)
}

console.log('parkedRun.test.ts: ok')
