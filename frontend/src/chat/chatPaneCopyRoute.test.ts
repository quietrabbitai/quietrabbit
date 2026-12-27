// Handoff 28 task 212, mutation C18, updated at the handoff 29 join for
// items.id=1087: every selection copied from the chat pane goes through the
// copy review. The earlier shortcut (a selection of pure chrome written to the
// clipboard directly) was removed on purpose by items.id=1087, because the
// selection may reach past the message list (Ctrl+A, the device panel).
// ChatPane is not rendered in these plain node tests, so the routing is pinned
// in its source.
//
//   node --experimental-strip-types src/chat/chatPaneCopyRoute.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const src = readFileSync(new URL('./ChatPane.tsx', import.meta.url), 'utf8')
const start = src.indexOf('const blockTranscriptDrag = useCopyGestures(')
assert.ok(start > 0, 'the copy gesture handler')
const end = src.indexOf('\n  )\n', start)
assert.ok(end > start, 'the end of the copy gesture handler')
const handler = src.slice(start, end)
assert.ok(handler.includes("runCopyReview(text, 'native')"), 'every copy is reviewed')
assert.ok(!handler.includes('navigator.clipboard'), 'no copy is written to the clipboard around the review')
assert.ok(!handler.includes('touchesMessage'), 'no selection is sorted out of the review')
assert.ok(!handler.includes('return'), 'nothing returns before the review')
// No other copy path of the pane writes the clipboard directly.
assert.ok(!src.includes('navigator.clipboard.writeText'), 'ChatPane writes the clipboard only through the review')
console.log('chatPaneCopyRoute.test.ts: all assertions passed')
