// Plain-assertion test for runPlanFlow.ts (items.id=904, task125 review F6): a call that
// rejects (an invoke that throws instead of answering) must end the read or the approval,
// never leave the chooser loading or busy.
//
//   node --experimental-strip-types src/runPlan/runPlanFlow.test.ts
//
// Run by devSimulatedRunPlan.test.ts (wired there so frontend/package.json is not touched).
import assert from 'node:assert/strict'
import fs from 'node:fs'
import type { RunPlanApprovalView } from '../bindings.ts'
import { simulatedPlan } from './devSimulatedRunPlan.ts'
import { approvalRequest, ceilingCheck, choiceFor, planCards } from './planCards.ts'
import { parseUsd } from './planMoney.ts'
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

// -- items.id=952: the chosen card and the typed limit stay ----------------------------
{
  const first = choiceFor(null, plan, false)
  const api = planCards(plan).cards.find((c) => c.kind === 'api')!
  const typed = { ...first, chosen: 'api' as const, ceilingText: '12.50' }
  // Sending, a refused approval and a re-read with nothing new keep both.
  const request = approvalRequest(plan, api, 12_500_000n, { personaId: 'p', contextKey: 'chat-a' })
  const sending: ReadyState = { phase: 'ready', plan, facts: [], changed: false, busy: true, error: null }
  const refused = await sendApproval(
    () => Promise.resolve({ status: 'error', error: 'invalid_ceiling' }),
    fresh,
    sending,
    request,
  )
  for (const state of [sending, refused.state as ReadyState]) assert.equal(choiceFor(typed, state.plan, false), typed)
  const same = await readPlan(
    { getRunPlan: () => Promise.resolve({ status: 'ok', data: structuredClone(plan) }), getPlanProviderFacts: rejects },
    fresh,
    true,
  )
  assert.equal(choiceFor(typed, (same as ReadyState).plan, false), typed)

  // A plan that differs starts from its own preselection and limit.
  const dearer = structuredClone(plan)
  for (const step of dearer.steps) for (const o of step.offers) if (o.strategy === 'paid_api') o.est_cost_micros = '20000000'
  const after = choiceFor(typed, dearer, false)
  assert.notEqual(after, typed)
  assert.equal(after.chosen, planCards(dearer).preselected)
  assert.notEqual(after.ceilingText, '12.50', 'no figure typed for another plan is kept')
  // The old typed figure is below the new estimate, and the new default is allowed.
  const dearApi = planCards(dearer).cards.find((c) => c.kind === 'api')!
  assert.equal(ceilingCheck(dearApi, parseUsd('12.50')), 'too_low')
  assert.equal(ceilingCheck(dearApi, parseUsd(after.ceilingText)), 'ok')
  // A plan that no longer allows the cloud card: the card cannot stay chosen.
  const gone = structuredClone(plan)
  for (const step of gone.steps) for (const o of step.offers) if (o.strategy === 'paid_api') o.selectable = false
  assert.notEqual(choiceFor(typed, gone, false).chosen, 'api')
  // "Write it on this computer" still preselects the local card.
  assert.equal(choiceFor(null, plan, true).chosen, planCards(plan).cards[0].choosable ? 'local' : null)

  // The screen holds its choice through choiceFor and resets it nowhere else.
  const screen = fs.readFileSync(new URL('./StrategyChooser.tsx', import.meta.url), 'utf8')
  assert.ok(screen.includes('choiceFor(choice, plan, autoLocal)'))
  assert.ok(screen.includes('useMemo(() => (plan ? planCards(plan) : null), [plan])'))
  assert.equal(screen.match(/setChoice\(/g)?.length, 2, 'the plan rule and the user, nothing else')
}

console.log('runPlanFlow.test.ts: ok')
