// items.id=1098: node --experimental-strip-types src/navShell/meaningView.test.ts
import assert from 'node:assert/strict'
import { meaningView } from './meaningView.ts'

const hit = (message_id: string) => ({ message_id })
const ok = (ids: string[], ready = 1, total = 1) => ({
  state: 'ok' as const,
  hits: ids.map(hit),
  ready,
  total,
})

// Never merged and never repeated: what the words found is left out below.
assert.deepEqual(meaningView([hit('a')], ok(['a', 'b'])).hits, [hit('b')])
assert.equal(meaningView([hit('a')], ok(['a'])).noWords, false)
assert.equal(meaningView([], ok(['b'])).noWords, true)
assert.equal(meaningView([], ok(['b'])).nothing, false)
assert.equal(meaningView([], ok([])).nothing, true)
assert.equal(meaningView([], ok([])).noWords, false)
// Without search by meaning only the words are spoken of.
assert.equal(meaningView([], null).noWords, true)
const none = { state: 'no_model' as const, hits: [], ready: 0, total: 0 }
assert.deepEqual(meaningView([], none), {
  noWords: true,
  nothing: false,
  hits: [],
  unavailable: false,
  preparing: null,
})
assert.equal(meaningView([], { ...none, state: 'unavailable' }).unavailable, true)
assert.deepEqual(meaningView([], ok([], 3, 9)).preparing, { done: 3, total: 9 })
assert.equal(meaningView([], ok([], 9, 9)).preparing, null)
console.log('meaningView.test.ts: ok')
