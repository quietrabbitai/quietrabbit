// Plain-assertion test for initial.ts (items.id=1088):
//   node --experimental-strip-types src/navShell/persona/initial.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { initialOf } from './initial.ts'

assert.equal(initialOf('ana'), 'A')
assert.equal(initialOf('  work '), 'W')
assert.equal(initialOf('😀 Fun'), '😀')
assert.equal(initialOf('👩‍👩‍👧 Home'), '👩‍👩‍👧')
assert.equal(initialOf('🇩🇪 Trip'), '🇩🇪')
assert.equal(initialOf('e\u0301cole'), 'E\u0301')
assert.equal(initialOf('   '), '')
assert.equal(initialOf(''), '')
assert.ok(readFileSync(new URL('./PersonaIdentity.tsx', import.meta.url), 'utf8').includes('initialOf('))

console.log('initial.test.ts: ok')
