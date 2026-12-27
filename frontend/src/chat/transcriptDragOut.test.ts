// M-15 (handoff 4 task 10; items.id=498): saved text dragged into another
// window fires no `copy` event, so the copy-time review never saw it. Every
// element that shows such text must carry the guards of useCopyGestures:
// refuse the drag, intercept the copy, give up the PRIMARY selection. These are
// source checks (the repo has no DOM test runner).
//
//   node --experimental-strip-types src/chat/transcriptDragOut.test.ts
//
// (also wired as part of `npm test`.) The behaviour of the PRIMARY watch is in
// transcriptSelection.test.ts, of the review itself in
// copyReview/copyReviewFlow.test.ts.
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8')

// --- the guards ---
const hook = read('../copyReview/useCopyGestures.ts')
assert.match(
  hook,
  /const blockDrag = \(e: DragEvent\) => \{\s*e\.preventDefault\(\)/,
  'the drag handler cancels the drag',
)
assert.match(hook, /return blockDrag\n\}/, 'the hook hands out the drag handler')
assert.match(hook, /watchTranscriptSelection\(\s*document,/, 'PRIMARY is given up')
assert.match(hook, /releasePrimarySelection\(\)/, 'PRIMARY is given up')
assert.match(hook, /document\.addEventListener\('copy', handleCopy\)/, 'copy is intercepted')
assert.match(hook, /e\.preventDefault\(\) \/\/ synchronous/, 'the native copy is stopped')
assert.match(hook, /if \(e\.defaultPrevented\) return/, 'one copy, one review')

// --- the elements that show saved text ---
const callers = [
  {
    file: './ChatPane.tsx',
    element: /<ul className="chat-pane__message-list"[^>]*>/,
    ref: /ref=\{messageListRef\}/,
    drag: /onDragStart=\{blockTranscriptDrag\}/,
    wired: /const blockTranscriptDrag = useCopyGestures\(\s*\(\) => messageListRef\.current,/,
    reviews: /runCopyReview\(text, 'native'\)/,
  },
  {
    file: '../library/LibraryPane.tsx',
    element: /<pre\s+className="library-pane__content"[^>]*>/,
    ref: /ref=\{contentRef\}/,
    drag: /onDragStart=\{blockContentDrag\}/,
    wired: /const blockContentDrag = useCopyGestures\(\s*\(\) => contentRef\.current,/,
    reviews: /\(text\) => runCopyReview\(text, 'native'\)/,
  },
  {
    file: '../navShell/MyFactsView.tsx',
    element: /<div className="my-facts" ref=[^>]*>/,
    ref: /ref=\{contentRef\}/,
    drag: /onDragStart=\{blockDrag\}/,
    wired: /const blockDrag = useCopyGestures\(\s*\(\) => contentRef\.current,/,
    reviews: /\(text\) => copyReview\.run\(text, 'native'\)/,
  },
  {
    file: './DeviceLibrary.tsx',
    element: /<section\s+className="device-library"[^>]*>/,
    ref: /ref=\{contentRef\}/,
    drag: /onDragStart=\{blockDrag\}/,
    wired: /const blockDrag = useCopyGestures\(\s*\(\) => contentRef\.current,/,
    reviews: /\(text\) => copyReview\.run\(text, 'native'\)/,
  },
]
for (const caller of callers) {
  const src = read(caller.file)
  const element = src.match(caller.element)
  assert.ok(element, `${caller.file}: the element is where the test expects it`)
  assert.match(element[0], caller.ref, `${caller.file}: the guards watch this element`)
  assert.match(element[0], caller.drag, `${caller.file}: the element cancels a drag`)
  assert.match(src, caller.wired, `${caller.file}: the guards are wired to the element`)
  assert.match(src, caller.reviews, `${caller.file}: a native copy is reviewed`)
}

// --- the Library never copies around the review ---
const library = read('../library/LibraryPane.tsx')
assert.ok(!library.includes('copyOutputToClipboard'), 'the retired copy command is gone')
assert.ok(!library.includes('clipboard.writeText'), 'the pane writes no clipboard itself')
assert.match(library, /useCopyReview\(personaId, 'offer'\)/, 'a slow review offers Copy now')
assert.match(library, /runCopyReview\(result\.data\.content, 'button'\)/, 'Copy document reviews')
assert.match(library, /resetCopyReview\(\)/, 'another document drops a pending copy')
assert.match(read('./ChatPane.tsx'), /useCopyReview\(personaId, 'fail'\)/, 'chat keeps its cap')

console.log('transcriptDragOut.test.ts: all assertions passed')
