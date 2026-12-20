// Plain-assertion test for runPlanFlow.ts (items.id=904, task125 review F6): a call that
// rejects (an invoke that throws instead of answering) must end the read or the approval,
// never leave the chooser loading or busy.
//
//   node --experimental-strip-types src/runPlan/runPlanFlow.test.ts
//
// Run by devSimulatedRunPlan.test.ts (wired there so frontend/package.json is not touched).
import assert from 'node:assert/strict'
import type { RunPlanApprovalView } from '../bindings.ts'
import { simulatedPlan } from './devSimulatedRunPlan.ts'
import { approvalRequest, planCards } from './planCards.ts'
import { readPlan, sendApproval, type PlanResult, type ReadyState } from './runPlanFlow.ts'

const fresh = { stale: false }
const gone = { stale: true }
const rejects = (): Promise<never> => Promise.reject(new Error('the invoke failed'))
const plan = simulatedPlan('cloud', 'focus-1')
const planOk = () => Promise.resolve({ status: 'ok' as const, data: plan })

// A plan read that rejects ends in 'failed' with the plan_unavailable text.
assert.deepEqual(await readPlan({ getRunPlan: rejects, getPlanProviderFacts: rejects }, fresh, false), {
  phase: 'failed',
  error: 'plan_unavailable',
})
// A facts read that rejects is treated like one that answered an error: the cards are
// shown with no provider names (the facts only name and colour them).
{
  const next = await readPlan({ getRunPlan: planOk, getPlanProviderFacts: rejects }, fresh, true)
  assert.equal(next?.phase, 'ready')
  const ready = next as ReadyState
  assert.deepEqual(ready.facts, [])
  assert.equal(ready.changed, true)
  assert.equal(ready.busy, false)
}
// A read that went stale meanwhile is dropped, rejected or not.
assert.equal(await readPlan({ getRunPlan: rejects, getPlanProviderFacts: rejects }, gone, false), null)

// An approval that rejects clears busy and says why, and asks for no re-read.
{
  const card = planCards(plan).cards[0]
  const sending: ReadyState = { phase: 'ready', plan, facts: [], changed: false, busy: true, error: null }
  const request = approvalRequest(plan, card, 0n, { personaId: 'p', contextKey: 'chat-a' })
  const approve = (): Promise<PlanResult<RunPlanApprovalView>> => rejects()
  assert.deepEqual(await sendApproval(approve, fresh, sending, request), {
    state: { ...sending, busy: false, error: 'plan_unavailable' },
    reload: false,
    approval: null,
  })
  assert.deepEqual(await sendApproval(approve, gone, sending, request), { state: null, reload: false, approval: null })
}

console.log('runPlanFlow.test.ts: ok')
