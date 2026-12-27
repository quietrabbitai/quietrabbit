// items.id=1105: the check-this line stands under a draft and is never part of
// its text. Source checks (the repo has no DOM test runner).
//
//   node --experimental-strip-types src/chat/draftNote.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8')

const css = read('./DraftNote.css')
assert.match(css, /^\s*user-select: none;/m, 'the line cannot be selected')
assert.match(css, /-webkit-user-select: none;/)

const chat = read('./ChatPane.tsx')
assert.match(chat, /m\.is_draft && !m\.is_error && m\.content !== ''/)
// Outside the element that holds the reply's own words.
const start = chat.indexOf('<span className="chat-pane__message-content">')
const end = chat.indexOf('<DraftNote />')
assert.ok(start > 0 && end > start)
assert.ok(chat.slice(start, end).includes('</span>'))

const library = read('../library/LibraryPane.tsx')
assert.ok(library.indexOf('<DraftNote />') > library.indexOf('</pre>'), 'after the text, not in it')
