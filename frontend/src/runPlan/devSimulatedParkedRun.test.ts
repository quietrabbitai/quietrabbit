// Plain-assertion test for the dev-only simulated parked run (items.id=1068 D4):
//
//   node --experimental-strip-types src/runPlan/devSimulatedParkedRun.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import type { MessageInfo } from '../bindings.ts'
import {
  DEV_SIMULATE_PARKED_RUN_KEY,
  devSimulatedParkedRun,
  installAnswerReview,
  RESUME_MS,
  SimulatedParkedRun,
} from './devSimulatedParkedRun.ts'

// Without a dev build it does nothing, even with the switch set: Node has no
// import.meta.env, which is what a release has once Vite replaces DEV with false.
{
  ;(globalThis as { localStorage?: unknown }).localStorage = {
    getItem: (key: string) => (key === DEV_SIMULATE_PARKED_RUN_KEY ? 'step_review.blocked' : null),
  }
  assert.equal(devSimulatedParkedRun(), null)
}

// Every use of the fake sits inside `if (import.meta.env.DEV)`, so Vite drops it. The
// build check (npm run build, then no 'qr.devSimulate' string in dist/) is the proof.
{
  const src = fs.readFileSync(new URL('./parkedRunApi.ts', import.meta.url), 'utf8')
  const all = src.split('devSimulatedParkedRun()').length - 1
  const guarded = [...src.matchAll(/if \(import\.meta\.env\.DEV\) \{\n[\s\S]*?\n {2,6}\}\n/g)]
    .map((m) => m[0].split('devSimulatedParkedRun()').length - 1)
    .reduce((a, b) => a + b, 0)
  assert.equal(all, 4)
  assert.equal(guarded, all, 'every call is in a DEV block')
}

// The fake is reached only through parkedRunApi.ts.
{
  const srcDir = path.join(path.dirname(fileURLToPath(import.meta.url)), '..')
  const importers = fs
    .readdirSync(srcDir, { recursive: true, encoding: 'utf8' })
    .filter((f) => /\.(ts|tsx)$/.test(f))
    .filter((f) => /from '[^']*devSimulatedParkedRun(\.ts)?'/.test(fs.readFileSync(path.join(srcDir, f), 'utf8')))
  assert.deepEqual(importers.map((f) => f.replaceAll('\\', '/')).sort(), [
    'runPlan/devSimulatedParkedRun.test.ts',
    'runPlan/parkedRunApi.ts',
  ])
}

// The fake: the newest reply parks, resumes, and comes back.
{
  let now = 0
  const sim = new SimulatedParkedRun('step_review.blocked', () => now)
  const row = (runId: string, content: string) =>
    ({ id: runId, sender: 'assistant', focus_run_id: runId, content, is_error: false }) as MessageInfo
  assert.equal(sim.status('a'), null, 'nothing is faked before a list')
  assert.deepEqual(sim.messages([row('new', '')]), [row('new', '')], 'a reply being written is left alone')

  const shown = sim.messages([row('old', 'first'), row('a', 'second')])
  assert.deepEqual([shown[0].content, shown[1].content, shown[1].is_error], ['first', 'step_review.blocked', true])
  assert.equal(sim.status('a'), 'awaiting_user')
  assert.equal(sim.park('a')?.action_id, 'draft')
  assert.equal(sim.status('old'), null)
  assert.equal(sim.resume('old'), false, 'another run goes to the backend')

  assert.equal(sim.resume('a'), true)
  now = RESUME_MS - 1
  assert.equal(sim.status('a'), 'running')
  assert.equal(sim.park('a'), null)
  assert.equal(sim.messages([row('a', 'second')])[0].content, 'step_review.blocked')
  now = RESUME_MS
  assert.equal(sim.status('a'), null)
  assert.equal(sim.messages([row('a', 'second')])[0].content, 'second')
}

// "Answering the review" from the console resumes the waiting run and announces it.
{
  const sim = new SimulatedParkedRun('step_review.required', () => 0)
  const announced: string[] = []
  const target: { qrDevAnswerReview?: () => string } = {}
  installAnswerReview(sim, (id) => announced.push(id), target)
  assert.equal(target.qrDevAnswerReview?.(), 'no parked run')
  sim.messages([{ id: 'a', sender: 'assistant', focus_run_id: 'a', content: 'x', is_error: false } as MessageInfo])
  assert.equal(target.qrDevAnswerReview?.(), 'resumed')
  assert.equal(sim.status('a'), 'running')
  assert.equal(target.qrDevAnswerReview?.(), 'no parked run')
  assert.deepEqual(announced, ['a'])
}

console.log('devSimulatedParkedRun.test.ts: ok')
