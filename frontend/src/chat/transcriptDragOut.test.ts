// M-15 (handoff 4 task 10): selected transcript text dragged into another
// window fires no `copy` event, so the copy-time review never saw it. The
// transcript list must refuse a drag. This is a source check (the repo has no
// DOM test runner): it fails when the message list has no dragstart handler
// that cancels the drag.
//
//   node --experimental-strip-types src/chat/transcriptDragOut.test.ts
//
// (also wired as part of `npm test`.) Linux PRIMARY selection (select, then
// middle-click paste elsewhere) is NOT covered here or fixed: it could not be
// reproduced without a WebKitGTK runtime.
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const src = readFileSync(new URL('./ChatPane.tsx', import.meta.url), 'utf8')
const list = src.match(/<ul className="chat-pane__message-list"[^>]*>/)
assert.ok(list, 'the transcript message list is where the test expects it')
assert.match(
  list[0],
  /onDragStart=\{blockTranscriptDrag\}/,
  'the transcript message list cancels a drag (copy review cannot see drag-out)',
)
assert.match(
  src,
  /const blockTranscriptDrag = \(e: React\.DragEvent\) => \{\s*e\.preventDefault\(\)/,
  'blockTranscriptDrag cancels the drag',
)
console.log('transcriptDragOut.test.ts: all assertions passed')
