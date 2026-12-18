// node --experimental-strip-types src/focusScreen/trail.test.ts
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { EMPTY_TRAIL, foldTrail, type Trail, type TrailEvent } from './trail.ts'

const ev = (status: string, step_display_name: string | null, focus_run_id = 'r1'): TrailEvent => ({
  focus_run_id,
  status,
  step_display_name,
})
const fold = (events: TrailEvent[]): Trail => events.reduce((t, e) => foldTrail(t, e, 'r1'), EMPTY_TRAIL)

let t = fold([ev('running', null), ev('running', 'Plan'), ev('running', 'Plan'), ev('running', 'Draft')])
assert.deepEqual(t, { finished: ['Plan'], now: 'Draft', next: null })

// A phase-transition emit (no name) keeps what is being done.
t = fold([ev('running', 'Plan'), ev('running', null)])
assert.deepEqual(t, { finished: [], now: 'Plan', next: null })

// A phase that comes back is listed once.
t = fold([ev('running', 'Check'), ev('running', 'Draft'), ev('running', 'Check'), ev('running', 'Draft')])
assert.deepEqual(t.finished, ['Check', 'Draft'])

// Waiting keeps "now"; complete finishes it; a failure does not.
t = fold([ev('running', 'Draft'), ev('awaiting_user', null)])
assert.deepEqual(t, { finished: [], now: 'Draft', next: null })
t = fold([ev('running', 'Draft'), ev('complete', null)])
assert.deepEqual(t, { finished: ['Draft'], now: null, next: null })
t = fold([ev('running', 'Draft'), ev('failed', null)])
assert.deepEqual(t, { finished: [], now: null, next: null })

// Another run's events never move this trail.
t = fold([ev('running', 'Draft'), ev('running', 'Other', 'r0'), ev('complete', null, 'r0')])
assert.deepEqual(t, { finished: [], now: 'Draft', next: null })

// "next" is never guessed with today's payload.
for (const e of [ev('running', 'A'), ev('running', 'B'), ev('awaiting_user', null), ev('complete', null)]) {
  assert.equal(foldTrail(EMPTY_TRAIL, e, 'r1').next, null)
}

// Never "Step N of M": the module reads no step count.
const here = path.dirname(fileURLToPath(import.meta.url))
const src = fs
  .readFileSync(path.join(here, 'trail.ts'), 'utf8')
  .split('\n')
  .filter((l) => !/^\s*\/\//.test(l))
  .join('\n')
for (const banned of ['total_steps', 'current_step', 'skipped_steps']) {
  assert.ok(!src.includes(banned), `trail.ts reads ${banned}`)
}

console.log('trail.test.ts: all assertions passed')
