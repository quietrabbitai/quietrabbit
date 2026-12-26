// Plain-assertion test for documentName.ts (items.id=1088):
//   node --experimental-strip-types src/library/documentName.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { documentName } from './documentName.ts'

const doc = (more: Partial<Parameters<typeof documentName>[0]>) => ({
  original_filename: null,
  request_snippet: null,
  content: null,
  ...more,
})
const name = (more: Parameters<typeof doc>[0]) => documentName(doc(more), 'Untitled')

assert.equal(name({ original_filename: 'lease.pdf', request_snippet: 'read this', content: 'x' }), 'lease.pdf')
assert.equal(name({ request_snippet: 'Write to my landlord', content: 'Dear Sam' }), 'Write to my landlord')
assert.equal(name({ content: '## Dear Sam,\n\nThe  heating' }), 'Dear Sam, The heating')
assert.equal(name({ request_snippet: '  \n ', content: 'Dear Sam' }), 'Dear Sam')
assert.equal(name({ content: '** \n' }), 'Untitled')
assert.equal(name({}), 'Untitled')
// Long text is cut at a word, and never inside an emoji.
assert.equal(
  name({ request_snippet: 'Please write a long and careful letter to my landlord about the broken heating' }),
  'Please write a long and careful letter to my…',
)
assert.equal(name({ request_snippet: '👩‍👩‍👧'.repeat(60) }), `${'👩‍👩‍👧'.repeat(48)}…`)

const row = readFileSync(new URL('./DocumentRow.tsx', import.meta.url), 'utf8')
assert.ok(!row.includes('output.output_type'), 'never an internal name')
assert.match(row, /documentName\(output, t\('navShell\.libraryPane\.untitled'\)\)/)
const pane = readFileSync(new URL('./LibraryPane.tsx', import.meta.url), 'utf8')
assert.equal(pane.match(/getDocumentLinkName\(/g)?.length, 2, 'links show the date too')

console.log('documentName.test.ts: ok')
