// Plain-assertion test for plainError.ts (items.id=1083): no raw database,
// migration or file-system text reaches a screen.
//
//   node --experimental-strip-types src/lib/plainError.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { cleanError, rawError, type HiddenKind } from './plainError.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const read = (...parts: string[]) => fs.readFileSync(path.join(here, '..', ...parts), 'utf8')

const damaged = [
  'Migration error: error returned from database: (code: 26) file is not a database',
  'Database error: error returned from database: (code: 11) database disk image is malformed',
  'Quiet Rabbit found a problem with its database. Your data may need attention.',
]
for (const text of damaged) assert.equal(rawError(text)?.kind, 'damaged', text)

const internal = [
  'error returned from database: (code: 5) database is locked',
  'Database error: no rows returned by a query that expected to return at least one row',
  'Database: pool timed out while waiting for an open connection',
  'Migration error: Quiet Rabbit couldn\'t finish setting up. Your data is safe.',
  'Migration lock held by another process — try again in a moment',
  'I/O error: No space left on device (os error 28)',
  'the withdrawal could not be recorded: Permission denied (os error 13)',
  'database error: error with configuration: x',
  'a database cannot be opened with the current key: personas/p/messages.db: x',
  'could not open /home/someone/.local/share/x/users/u/outputs.db',
  'no such table: chats',
  'UNIQUE constraint failed: chats.id',
  'attempt to write a readonly database',
  'unable to open database file',
]
for (const text of internal) assert.equal(rawError(text)?.kind, 'internal', text)

// What screens match on, and sentences written for people, stay as they are.
for (const text of [
  'persona_lookup_unavailable',
  'internal error',
  'data_damaged',
  'No account exists on this computer yet.',
  "Quiet Rabbit couldn't write to your disk, so it didn't check your password.",
  'The key is being changed. Try again when it has finished.',
  'That password did not open the file, or the file is damaged.',
]) {
  assert.equal(rawError(text), null, text)
}

// The log gets the kind and SQLite's number, never the text.
assert.deepEqual(rawError(damaged[0]), { kind: 'damaged', code: 26 })
assert.deepEqual(rawError(internal[5]), { kind: 'internal', code: null })

const say = (kind: HiddenKind) => `<${kind}>`
const noted: [HiddenKind, number | null][] = []
const note = (kind: HiddenKind, code: number | null) => noted.push([kind, code])
assert.equal(cleanError(damaged[0], say, note), '<damaged>')
assert.equal(cleanError('persona_lookup_unavailable', say, note), 'persona_lookup_unavailable')
// Typed errors: every text in them, whatever its field is called.
assert.deepEqual(
  cleanError({ code: 'io', message: internal[5], items: [{ personaName: 'Work' }], n: 3, x: null }, say, note),
  { code: 'io', message: '<internal>', items: [{ personaName: 'Work' }], n: 3, x: null },
)
assert.deepEqual(noted, [
  ['damaged', 26],
  ['internal', null],
])

// Every command's error goes through it, in the generated file and its source.
assert.match(read('bindings.ts'), /error: commandError\(e\) as any/)
assert.match(read('..', '..', 'src-tauri', 'src', 'ipc.rs'), /error: commandError\(e\) as any/)
// The screens whose file the damage banner names say so once, not as an empty list.
for (const file of [
  ['chat', 'ChatPane.tsx'],
  ['navShell', 'HistoryScreen.tsx'],
  ['library', 'LibraryPane.tsx'],
  ['navShell', 'MyFactsView.tsx'],
]) {
  assert.match(read(...file), /isDamagedFileText\(/, file.join('/'))
}
console.log('plainError.test.ts: all assertions passed')
