// items.id=1098: node --experimental-strip-types src/navShell/persona/popoverShift.test.ts
import assert from 'node:assert/strict'
import { popoverShift } from './popoverShift.ts'

// Where it stands with right: 0, and how far to move it right to be inside.
assert.equal(popoverShift({ left: 500, right: 700 }, 1000), 0)
assert.equal(popoverShift({ left: -120, right: 80 }, 1000), 128)
assert.equal(popoverShift({ left: 2, right: 202 }, 1000), 6)
// Past the right edge.
assert.equal(popoverShift({ left: 850, right: 1050 }, 1000), -58)
// Wider than the window: the left edge is the one kept.
assert.equal(popoverShift({ left: -50, right: 250 }, 200), 58)
console.log('popoverShift.test.ts: ok')
