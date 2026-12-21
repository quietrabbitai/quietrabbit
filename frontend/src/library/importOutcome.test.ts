// items.id=596: run with `node --experimental-strip-types` (npm test).
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { importOutcome } from './importOutcome.ts'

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
assert.ok(pane.includes('runImport(path, false)'), 'a first import does not allow a duplicate')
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

console.log('importOutcome.test.ts: ok')
