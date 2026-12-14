// Handoff 4 task 16 (FE-5): a late pane-open result does not override a later
// choice.
//
//   node --experimental-strip-types src/navShell/afterPaneOpen.test.ts
import assert from 'node:assert/strict'
import { afterOpen } from './afterPaneOpen.ts'
import { latestReads } from '../lib/reads.ts'

const chat = { dominant: 'chat' as const, openProviderIds: ['claude'], activeProviderId: null }

// No later choice: the opened provider comes to the front, as before.
assert.deepEqual(afterOpen(chat, 'gemini', false), {
  dominant: 'cloudChat',
  openProviderIds: ['claude', 'gemini'],
  activeProviderId: 'gemini',
})

// The person picked Claude, then went back to Chat, while Gemini was opening:
// Gemini is recorded as open, but Chat stays in front with nothing active.
const choices = latestReads()
const geminiChoice = choices.begin() // activate('gemini') starts opening
choices.begin() // reclaimChat() while it opens
assert.deepEqual(afterOpen(chat, 'gemini', geminiChoice.stale), {
  dominant: 'chat',
  openProviderIds: ['claude', 'gemini'],
  activeProviderId: null,
})

// Already recorded as open: no duplicate.
assert.deepEqual(afterOpen({ ...chat, openProviderIds: ['gemini'] }, 'gemini', true).openProviderIds, [
  'gemini',
])

console.log('afterPaneOpen.test.ts: ok')
