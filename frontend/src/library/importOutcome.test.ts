// items.id=596: run with `node --experimental-strip-types` (npm test).
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { importOutcome, importReport } from './importOutcome.ts'

// A stored document links as the new version.
assert.deepEqual(importOutcome({ output_id: 'new-1', duplicate_of: null }), {
  kind: 'stored',
  outputId: 'new-1',
})

// A duplicate names the earlier import; nothing was stored.
assert.deepEqual(
  importOutcome({
    output_id: null,
    duplicate_of: { output_id: 'old-1', original_filename: 'notes.txt' },
  }),
  { kind: 'duplicate', earlierOutputId: 'old-1', earlierName: 'notes.txt' },
)
assert.deepEqual(
  importOutcome({ output_id: null, duplicate_of: { output_id: 'old-2', original_filename: null } }),
  { kind: 'duplicate', earlierOutputId: 'old-2', earlierName: null },
)

// Neither set is not treated as a success.
assert.deepEqual(importOutcome({ output_id: null, duplicate_of: null }), { kind: 'malformed' })

// The pane reads the answer only through importOutcome, offers "Import anyway" by
// sending the same file again with importDuplicate true, and never deletes or merges.
const pane = readFileSync(new URL('./LibraryPane.tsx', import.meta.url), 'utf8')
assert.ok(pane.includes('importOutcome(storeResult.data)'), 'the pane uses importOutcome')
assert.ok(pane.includes('runImport(duplicateOf.path, true)'), 'Import anyway resends')
assert.ok(pane.includes('runImport(path, false, read)'), 'a first import does not allow a duplicate')
assert.ok(!/deleteOutput|delete_output/.test(pane), 'the notice never deletes')

// Every notice string exists.
const en = JSON.parse(readFileSync(new URL('../i18n/en.json', import.meta.url), 'utf8'))
const lib = en.navShell.libraryPane
for (const key of [
  'importDuplicateNotice',
  'importDuplicateNoticeNoName',
  'importDuplicateOpen',
  'importDuplicateImportAnyway',
]) {
  assert.equal(typeof lib[key], 'string', key)
}
assert.ok(lib.importDuplicateNotice.includes('{{name}}'))

// items.id=1088: an import that ends after the person moved on says nothing on the
// document now selected.
assert.equal(importReport('success', false, true), 'here')
assert.equal(importReport('error', false, true), 'here')
assert.equal(importReport('pending', true, true), 'silent')
assert.equal(importReport('success', true, true), 'silent')
assert.equal(importReport('error', true, true), 'above')
assert.equal(importReport('duplicate', true, true), 'above')
assert.equal(importReport('error', true, false), 'silent', 'never on another Persona')
// A selection change makes the import stale, and the re-list follows the view shown.
assert.equal(pane.match(/dropSelectionReads\(\)/g)?.length, 3)
assert.ok(!pane.includes('commands.listOutputs(personaId, null, null, null, sourceView).then((result) => {\n                  if'))
assert.ok(pane.includes('commands.listOutputs(personaId, null, null, null, sourceViewRef.current)'))

// Only leaving the selection makes an import stale: starting another one, or
// cancelling its picker, does not leave the first at "Importing…".
assert.equal(pane.match(/importReads\.begin\(\)/g)?.length, 1)
assert.match(pane, /selectionRead\.current \?\?= importReads\.begin\(\)/)
assert.match(pane, /importReads\.cancel\(\)\s*selectionRead\.current = null/)

console.log('importOutcome.test.ts: ok')

// items.id=1088: the Focus comes from the row, which has one for every document
// (commands/library.rs tests the import itself).
assert.match(pane, /selected\.home_focus_id,/)
assert.ok(!pane.includes('selected?.focus_slug'))
