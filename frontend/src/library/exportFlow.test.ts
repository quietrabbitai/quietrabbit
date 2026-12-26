// items.id=1051: run with node --experimental-strip-types src/library/exportFlow.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { afterCheck, afterExport, canSave, kindSuffixes, problem } from './exportFlow.ts'

const en = JSON.parse(readFileSync(new URL('../i18n/en.json', import.meta.url), 'utf8'))
const at = (key: string): unknown => key.split('.').reduce((o, k) => o?.[k], en)

// Nothing found: the warning. Something found: the warning names the kinds.
assert.deepEqual(afterCheck({ status: 'ok', data: [] }), { phase: 'confirm', kinds: [], error: null })
assert.deepEqual(afterCheck({ status: 'ok', data: ['pin'] }), {
  phase: 'confirm',
  kinds: ['pin'],
  error: null,
})
assert.deepEqual(afterCheck({ status: 'error', error: { code: 'no_text' } }), {
  phase: 'failed',
  error: { code: 'no_text' },
})

// With details found, nothing is sent until they are confirmed and a password typed.
assert.equal(canSave([], false, ''), true)
assert.equal(canSave(['pin'], false, 'pw'), false)
assert.equal(canSave(['pin'], true, ''), false)
assert.equal(canSave(['pin'], true, 'pw'), true)

// The save window closed: back to nothing.
assert.deepEqual(afterExport([], { status: 'ok', data: { saved: false, marked: false } }), {
  phase: 'idle',
})
assert.deepEqual(afterExport([], { status: 'ok', data: { saved: true, marked: false } }), {
  phase: 'saved',
  marked: false,
})
// A detail that appeared since the check asks for the password then.
assert.deepEqual(
  afterExport([], { status: 'error', error: { code: 'password_required', kinds: ['pin'] } }),
  { phase: 'confirm', kinds: ['pin'], error: null },
)
// A password problem keeps the form so it can be tried again.
for (const code of ['invalid_credentials', 'busy', 'rotation_in_progress', 'attempt_not_saved'] as const) {
  assert.deepEqual(afterExport(['pin'], { status: 'error', error: { code } }), {
    phase: 'confirm',
    kinds: ['pin'],
    error: { code },
  })
}
assert.equal(
  afterExport([], { status: 'error', error: { code: 'write_failed' } }).phase,
  'failed',
)

// Every error and every kind has words.
const words = (error: Parameters<typeof problem>[0]): unknown => {
  const { password, suffix } = problem(error)
  const base = password ? 'auth.rotationErrors' : 'navShell.libraryPane.export.error'
  return at(`${base}.${suffix}`) ?? at(`${base}.${suffix}_other`)
}
const codes = [
  'not_logged_in', 'not_found', 'imported', 'no_text', 'invalid_credentials', 'rotation_in_progress',
  'busy', 'attempt_not_saved', 'session_ended', 'write_failed', 'internal',
] as const
for (const code of codes) assert.ok(words({ code }), code)
assert.ok(words({ code: 'name_taken', name: 'a.docx' }))
assert.ok(words({ code: 'account_locked', retry_after_secs: 61 }))
assert.deepEqual(problem({ code: 'account_locked', retry_after_secs: 61 }).params, { count: 2 })

// The kinds the backend can name (high_risk.rs Kind::id).
const rust = readFileSync(
  new URL('../../../src-tauri/src/conductor/privacy/high_risk.rs', import.meta.url),
  'utf8',
)
const ids = [...rust.matchAll(/Kind::\w+ => "(\w+)",/g)].map((m) => m[1])
assert.equal(ids.length, 13)
for (const id of ids) {
  const [suffix] = kindSuffixes([id])
  assert.notEqual(suffix, 'other', id)
  assert.ok(at(`navShell.libraryPane.export.kind.${suffix}`), id)
}
// Two kinds that read the same are named once, and an unknown one still reads.
assert.equal(kindSuffixes(['national_id', 'national_identity_number']).length, 1)
assert.deepEqual(kindSuffixes(['new_kind']), ['other'])

console.log('exportFlow.test.ts: all assertions passed')
