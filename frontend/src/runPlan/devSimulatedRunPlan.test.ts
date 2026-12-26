// Plain-assertion test for devSimulatedRunPlan.ts (items.id=904 step 8).
//
//   node --experimental-strip-types src/runPlan/devSimulatedRunPlan.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  DEV_SIMULATE_RUN_PLAN_KEY,
  SIMULATED_MODES,
  SimulatedRunPlan,
  devSimulatedRunPlan,
  simulatedPlan,
} from './devSimulatedRunPlan.ts'
import { approvalRequest, planCards } from './planCards.ts'
// runPlanFlow.test.ts runs from here, so frontend/package.json (a hot file) is not touched.
await import('./runPlanFlow.test.ts')

// Guard: under Node there is no Vite env, so the guarded entry point is inert, the
// same inertness a production build gets (even with the switch set).
;(globalThis as { localStorage?: unknown }).localStorage = {
  getItem: (key: string) => (key === DEV_SIMULATE_RUN_PLAN_KEY ? 'local' : null),
}
assert.equal(devSimulatedRunPlan(), null)
delete (globalThis as { localStorage?: unknown }).localStorage

assert.deepEqual([...SIMULATED_MODES], ['local', 'cloud', 'too_weak', 'one_time', 'refused'])

const must = <T>(r: { status: 'ok'; data: T } | { status: 'error'; error: string }): T => {
  assert.equal(r.status, 'ok', JSON.stringify(r))
  return (r as { status: 'ok'; data: T }).data
}

// Each mode shows the cards it says it shows.
{
  const local = planCards(simulatedPlan('local', 'f'))
  assert.equal(local.preselected, 'local')
  assert.deepEqual(local.cards.map((c) => [c.kind, c.choosable]), [['local', true], ['api', true]])
  assert.equal(local.cards[1].planIncluded, false)

  const cloud = planCards(simulatedPlan('cloud', 'f'))
  assert.equal(cloud.cards[1].planIncluded, true, 'cloud mode shows the plan note')

  const weak = planCards(simulatedPlan('too_weak', 'f'))
  assert.equal(weak.preselected, null)
  assert.equal(weak.weak, 'cannot')
  assert.deepEqual(weak.cards.map((c) => [c.kind, c.choosable, c.notChoosable]), [
    ['local', false, 'below_bar'],
    ['api', true, null],
  ])
}

// A send needs a plan until that chat approves one; another chat still does.
{
  const sim = new SimulatedRunPlan('local')
  assert.equal(sim.sendNeedsPlan('chat-a'), true)
  const plan = must(sim.getRunPlan('focus-1'))
  const card = planCards(plan).cards[0]
  const approval = must(sim.approve(approvalRequest(plan, card, 0n, { personaId: 'p', contextKey: 'chat-a' })))
  assert.equal(approval.approved, true)
  assert.equal(sim.sendNeedsPlan('chat-a'), false)
  assert.equal(sim.sendNeedsPlan('chat-b'), true)
}

// Only the one_time mode approves a one-time chat (task125 review F5).
{
  for (const mode of SIMULATED_MODES.filter((m) => m !== 'refused')) {
    const sim = new SimulatedRunPlan(mode)
    const plan = must(sim.getRunPlan('f'))
    const card = planCards(plan).cards.find((c) => c.choosable)
    assert.ok(card, mode)
    const approval = must(sim.approve(approvalRequest(plan, card, 2_000_000n, { personaId: 'p', contextKey: 'chat-a' })))
    assert.equal(approval.one_time_chat, mode === 'one_time', mode)
  }
  const oneTime = planCards(simulatedPlan('one_time', 'f'))
  assert.equal(oneTime.preselected, 'local', 'one_time shows the local plan')
}

// A stale digest answers the backend's code and approves nothing.
{
  const sim = new SimulatedRunPlan('cloud')
  const plan = { ...must(sim.getRunPlan('f')), digest: 'sim-local' }
  const card = planCards(plan).cards[1]
  assert.deepEqual(
    sim.approve(approvalRequest(plan, card, 2_000_000n, { personaId: 'p', contextKey: 'chat-a' })),
    { status: 'error', error: 'plan_changed' },
  )
  assert.equal(sim.sendNeedsPlan('chat-a'), true)
}

// refused approves nothing, whatever is chosen (items.id=952).
{
  const sim = new SimulatedRunPlan('refused')
  const plan = must(sim.getRunPlan('f'))
  const card = planCards(plan).cards[1]
  assert.deepEqual(
    sim.approve(approvalRequest(plan, card, 2_000_000n, { personaId: 'p', contextKey: 'chat-a' })),
    { status: 'error', error: 'invalid_ceiling' },
  )
  assert.equal(sim.sendNeedsPlan('chat-a'), true)
}

// Facts name only the simulated provider, never a guessed one.
{
  const sim = new SimulatedRunPlan('local')
  assert.deepEqual(must(sim.facts(['sim-host', 'other'])).map((f) => f.provider_id), ['sim-host'])
}

// The fake is reached only through runPlanApi.ts, each call inside an
// import.meta.env.DEV block, so a production bundle drops it.
{
  const srcDir = path.join(path.dirname(fileURLToPath(import.meta.url)), '..')
  const api = fs.readFileSync(path.join(srcDir, 'runPlan', 'runPlanApi.ts'), 'utf8')
  const calls = api.match(/devSimulatedRunPlan\(\)/g) ?? []
  const guards = api.match(/if \(import\.meta\.env\.DEV\) \{/g) ?? []
  assert.equal(calls.length, 4)
  assert.equal(guards.length, calls.length, 'each simulated call sits in an import.meta.env.DEV block')
  const importers: string[] = []
  const walk = (dir: string) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name)
      if (entry.isDirectory()) walk(full)
      else if (/\.(ts|tsx)$/.test(entry.name) && fs.readFileSync(full, 'utf8').includes('devSimulatedRunPlan')) {
        importers.push(path.relative(srcDir, full))
      }
    }
  }
  walk(srcDir)
  assert.deepEqual(importers.sort(), [
    'runPlan/devSimulatedRunPlan.test.ts',
    'runPlan/devSimulatedRunPlan.ts',
    'runPlan/parkedRun.test.ts', // a test: it borrows simulatedPlan as a fixture
    'runPlan/runPlanApi.ts',
    'runPlan/runPlanFlow.test.ts', // a test: it borrows simulatedPlan as a fixture
  ])
  const pane = fs.readFileSync(path.join(srcDir, 'chat', 'ChatPane.tsx'), 'utf8')
  const paneCalls = pane.match(/simulatedSendNeedsPlan\(/g) ?? []
  const paneGuarded = pane.match(/import\.meta\.env\.DEV && simulatedSendNeedsPlan\(/g) ?? []
  assert.equal(paneCalls.length, 1)
  assert.equal(paneGuarded.length, 1)
}

console.log('devSimulatedRunPlan.test.ts: ok')
