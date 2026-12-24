// Plain-assertion test for firstRun.ts (items.id=637):
//
//   node --experimental-strip-types src/auth/firstRun.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  afterWrongWords,
  allCreateErrorSuffixes,
  createErrorSuffix,
  gateView,
  isRefusal,
  LOGIN_NO_ACCOUNT,
  NO_PENDING_PHRASE,
  TRIES_BEFORE_SHOWING_AGAIN,
  WRONG_WORDS,
} from './firstRun.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const read = (...parts: string[]) => fs.readFileSync(path.join(here, ...parts), 'utf8')
const en = JSON.parse(read('..', 'i18n', 'en.json')) as {
  auth: { createAccount: { errors: Record<string, string> } }
}

// -- the gate --------------------------------------------------------------
assert.equal(gateView({ confirmed: true, first_phrase_available: false }), 'open')
assert.equal(gateView({ confirmed: true, first_phrase_available: true }), 'open')
assert.equal(gateView({ confirmed: false, first_phrase_available: true }), 'firstPhrase')
assert.equal(gateView({ confirmed: false, first_phrase_available: false }), 'newPhrase')

// -- wrong words: the words come back, nothing else happens ----------------
let tries = 0
for (let i = 1; i <= TRIES_BEFORE_SHOWING_AGAIN * 3; i++) {
  const next = afterWrongWords(tries)
  tries = next.tries
  assert.equal(next.showAgain, i % TRIES_BEFORE_SHOWING_AGAIN === 0, `try ${i}`)
}

// -- refusals --------------------------------------------------------------
for (const code of ['insufficient_space', 'database_unreadable', 'rolled_back', 'busy', 'data_damaged', 'internal'] as const) {
  assert.equal(isRefusal(code), true, code)
}
for (const code of [
  'confirmation_failed',
  'no_pending_phrase',
  'invalid_credentials',
  'account_locked',
  'writers_active',
  'drain_cancelled',
  'not_logged_in',
  'epoch_changed',
  'needs_resume',
] as const) {
  assert.equal(isRefusal(code), false, code)
}

// -- the backend's codes, read from its source -----------------------------
const backend = read('..', '..', '..', 'src-tauri', 'src', 'commands', 'auth.rs')
const constant = (name: string) => {
  const found = backend.match(new RegExp(`const ${name}: &str =\\s*"([a-z_]+)";`))
  assert.ok(found, `${name} in commands/auth.rs`)
  return found[1]
}
for (const name of [
  'CREATE_ACCOUNT_EXISTS',
  'CREATE_NAME_EMPTY',
  'CREATE_PASSWORD_EMPTY',
  'CREATE_PASSWORD_TOO_SHORT',
  'CREATE_PASSWORD_BLOCKED',
  'CREATE_PASSWORD_MISMATCH',
]) {
  assert.notEqual(createErrorSuffix(constant(name)), null, name)
}
assert.equal(constant('LOGIN_NO_ACCOUNT'), LOGIN_NO_ACCOUNT)
assert.equal(constant('RECOVERY_NO_PENDING_PHRASE'), NO_PENDING_PHRASE)
assert.equal(constant('RECOVERY_CONFIRMATION_FAILED'), WRONG_WORDS)
assert.equal(createErrorSuffix('internal error'), null)
for (const suffix of allCreateErrorSuffixes()) {
  assert.ok(en.auth.createAccount.errors[suffix], `en.json auth.createAccount.errors.${suffix}`)
}
