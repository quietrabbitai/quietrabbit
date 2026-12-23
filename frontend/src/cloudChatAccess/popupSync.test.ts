// Plain-assertion test for popupSync.ts and its use by the pane view
// (items.id=1026).
//
//   node --experimental-strip-types src/cloudChatAccess/popupSync.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { mergeListedPopups } from './popupSync.ts'

const listed = [
  { provider_id: 'a', rect: 1 },
  { provider_id: 'b', rect: 2 },
]

// A new view has nothing and takes the host's popups.
assert.deepEqual(mergeListedPopups({}, listed, new Set()), { a: 1, b: 2 })
// One closed since the list was asked for stays closed.
assert.deepEqual(mergeListedPopups({}, listed, new Set(['a'])), { b: 2 })
// One opened since keeps its newer rect.
assert.deepEqual(mergeListedPopups({ a: 9 }, listed, new Set(['a'])), { a: 9, b: 2 })

// The view lists only after both listeners are on.
const here = path.dirname(fileURLToPath(import.meta.url))
const pane = fs.readFileSync(path.join(here, '../navShell/CloudChatAccessPane.tsx'), 'utf8')
assert.match(pane, /Promise\.all\(\[opened, closed\]\)\.then\([\s\S]{0,200}commands\.listPanePopups\(\)/)
assert.match(pane, /mergeListedPopups\(/)

console.log('popupSync: all assertions passed')
