// Plain-assertion test for savedProviderKeyRules.ts (K-1, handoff 4 task 10):
//
//   node --experimental-strip-types src/auth/savedProviderKeyRules.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import { afterRemove } from './savedProviderKeyRules.ts'

const keys = [
  { provider_id: 'a', display_name: 'Alpha' },
  { provider_id: 'b', display_name: 'Beta' },
]

// A removed key leaves the list and says so.
assert.deepEqual(afterRemove(keys, 'a', { status: 'ok', data: true }), {
  keys: [keys[1]],
  message: 'removed',
})
// A key that was already gone also leaves the list, with its own message.
assert.deepEqual(afterRemove(keys, 'b', { status: 'ok', data: false }), {
  keys: [keys[0]],
  message: 'alreadyGone',
})
// A failed removal keeps the list as it was.
assert.deepEqual(afterRemove(keys, 'a', { status: 'error', error: 'x' }), {
  keys,
  message: 'failed',
})

console.log('savedProviderKeyRules.test.ts: all assertions passed')
