// Plain-assertion test for rotationErrors.ts (items.id=769 stage 1), same
// convention as the other *.test.ts files:
//
//   node --experimental-strip-types src/auth/rotationErrors.test.ts
//
// (also wired as part of `npm test`.)
//
// The exhaustiveness of the code table is enforced by tsc (BASE is a
// Record<KeyRotationError['code'], string>); this test covers what tsc cannot:
// that every suffix the table can return has copy in en.json, and the
// per-screen choices.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  allLoginErrorSuffixes,
  allRotationErrorSuffixes,
  classifyLoginError,
  lockedMinutes,
  loginErrorParams,
  loginErrorSuffix,
  requiresSignOut,
  rotationErrorMessage,
} from './rotationErrors.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const en = JSON.parse(fs.readFileSync(path.join(here, '..', 'i18n', 'en.json'), 'utf8')) as {
  auth: { rotationErrors: Record<string, string>; loginErrors: Record<string, string> }
}
const copy = en.auth.rotationErrors
const loginCopy = en.auth.loginErrors

// Every suffix has a string (plural keys count as present via _one/_other).
for (const suffix of allRotationErrorSuffixes()) {
  const present =
    typeof copy[suffix] === 'string' ||
    (typeof copy[`${suffix}_one`] === 'string' && typeof copy[`${suffix}_other`] === 'string')
  assert.ok(present, `en.json auth.rotationErrors.${suffix} is missing`)
}
// ...and no string is unreachable from the table.
const reachable = new Set<string>()
for (const suffix of allRotationErrorSuffixes()) {
  reachable.add(suffix)
  reachable.add(`${suffix}_one`)
  reachable.add(`${suffix}_other`)
}
for (const key of Object.keys(copy)) {
  assert.ok(reachable.has(key), `en.json auth.rotationErrors.${key} is not returned by rotationErrors.ts`)
}

// Params travel only for the two codes that carry numbers.
assert.deepEqual(rotationErrorMessage({ code: 'active_runs', count: 2 }, 'changePassword'), {
  suffix: 'activeRuns',
  params: { count: 2 },
})
assert.deepEqual(
  rotationErrorMessage({ code: 'insufficient_space', needed_mb: 900, available_mb: 120 }, 'restore'),
  { suffix: 'insufficientSpace', params: { needed: 900, available: 120 } },
)
assert.equal(rotationErrorMessage({ code: 'busy' }, 'newPhrase').params, undefined)

// The required rollback wording, and its per-screen variants.
assert.equal(copy.rolledBack, 'Nothing was changed. Your old password still works.')
assert.equal(
  copy.rolledBackNewPhrase,
  'Nothing was changed. Your old password and recovery phrase still work.',
)
assert.equal(rotationErrorMessage({ code: 'rolled_back' }, 'changePassword').suffix, 'rolledBack')
assert.equal(rotationErrorMessage({ code: 'rolled_back' }, 'cancel').suffix, 'rolledBack')
assert.equal(rotationErrorMessage({ code: 'rolled_back' }, 'newPhrase').suffix, 'rolledBackNewPhrase')
assert.equal(rotationErrorMessage({ code: 'rolled_back' }, 'restore').suffix, 'rolledBackRestore')

// Wrong credential wording differs by screen; the cancel screen never reveals
// whether the OLD password was typed (it is just wrong there).
assert.equal(rotationErrorMessage({ code: 'invalid_credentials' }, 'changePassword').suffix, 'currentPasswordWrong')
assert.equal(rotationErrorMessage({ code: 'invalid_credentials' }, 'newPhrase').suffix, 'currentPasswordWrong')
assert.equal(rotationErrorMessage({ code: 'invalid_credentials' }, 'restore').suffix, 'restoreInvalidCredentials')
assert.equal(rotationErrorMessage({ code: 'invalid_credentials' }, 'cancel').suffix, 'cancelInvalidCredentials')
assert.equal(rotationErrorMessage({ code: 'invalid_credentials' }, 'login').suffix, 'invalidCredentials')
assert.ok(!/old password/i.test(copy.cancelInvalidCredentials ?? ''))

// account_locked says how long, in whole minutes rounded up.
assert.equal(lockedMinutes(1), 1)
assert.equal(lockedMinutes(60), 1)
assert.equal(lockedMinutes(61), 2)
assert.equal(lockedMinutes(3600), 60)
assert.equal(lockedMinutes(0), 1)
assert.deepEqual(
  rotationErrorMessage({ code: 'account_locked', retry_after_secs: 299 }, 'cancel'),
  { suffix: 'accountLocked', params: { count: 5 } },
)
for (const strings of [copy, loginCopy]) {
  assert.match(strings.accountLocked_one ?? '', /\{\{count\}\} minute\./)
  assert.match(strings.accountLocked_other ?? '', /\{\{count\}\} minutes\./)
}
// The four called out cases name their cause.
assert.match(copy.activeRuns_one ?? '', /task/)
assert.match(copy.insufficientSpace ?? '', /disk space/)
assert.match(copy.busy ?? '', /chat reply/)
assert.match(copy.unrecognisedFiles ?? '', /recognise/)
assert.match(copy.rotationAlreadyComplete ?? '', /new password or your recovery phrase/)

// Which codes mean "leave the session".
assert.equal(requiresSignOut('needs_resume'), false, 'the backend ends that session itself')
assert.equal(requiresSignOut('epoch_changed'), true)
assert.equal(requiresSignOut('not_logged_in'), true)
assert.equal(requiresSignOut('rolled_back'), false)
assert.equal(requiresSignOut('invalid_credentials'), false)

// --- login() strings ----------------------------------------------------------
assert.equal(classifyLoginError('rotation_interrupted'), 'interrupted')
assert.equal(classifyLoginError('rotation_rolled_back'), 'rolledBack')
assert.equal(classifyLoginError('rotation_resume_failed'), 'resumeFailed')
assert.equal(classifyLoginError('account_locked:600'), 'locked')
assert.deepEqual(loginErrorParams('account_locked:601'), { count: 11 })
assert.equal(loginErrorParams('invalid credentials'), undefined)
assert.equal(classifyLoginError('account_locked:'), 'other')
assert.equal(classifyLoginError('account_locked:12x'), 'other')
assert.equal(classifyLoginError('invalid credentials'), 'invalidCredentials')
// items.id=1047 (R29-4): an attempt that couldn't be written because the
// data was busy is told apart from one that couldn't be written at all.
assert.equal(classifyLoginError('attempt_not_saved'), 'notSaved')
assert.equal(classifyLoginError('attempt_busy'), 'busy')
assert.equal(loginErrorSuffix('busy'), 'busy')
assert.equal(loginErrorSuffix('notSaved'), 'notSaved')
assert.equal(
  classifyLoginError("This account was created before the data-key format and can't be opened"),
  'legacyAccount',
)
// items.id=1083: an account file that can't be opened.
for (const [answer, problem] of [
  ['account_file_damaged_use_phrase', 'fileDamagedUsePhrase'],
  ['account_file_damaged', 'fileDamaged'],
  ['account_file_busy', 'fileBusy'],
  ['disk_full', 'diskFull'],
  ['account_file_unreadable', 'fileUnreadable'],
] as const) {
  assert.equal(classifyLoginError(answer), problem)
  assert.equal(loginErrorSuffix(problem), problem)
}
assert.equal(classifyLoginError("couldn't verify credentials: unsupported key wrapper format 1"), 'other')
assert.equal(classifyLoginError('internal error: account exists with no salt record'), 'other')
assert.equal(classifyLoginError(''), 'other')
assert.equal(classifyLoginError('Rotation_Interrupted'), 'other', 'exact match only')
assert.equal(classifyLoginError('toString'), 'other', 'inherited object keys are not codes')
assert.equal(classifyLoginError('__proto__'), 'other')

assert.equal(loginErrorSuffix('interrupted'), null, 'opens its own screen')
assert.equal(loginErrorSuffix('other'), null, 'shows the raw message')
for (const suffix of allLoginErrorSuffixes()) {
  const present =
    typeof loginCopy[suffix] === 'string' ||
    (typeof loginCopy[`${suffix}_one`] === 'string' && typeof loginCopy[`${suffix}_other`] === 'string')
  assert.ok(present, `en.json auth.loginErrors.${suffix} is missing`)
}
for (const key of Object.keys(loginCopy)) {
  const suffix = key.replace(/_(one|other)$/, '')
  assert.ok(allLoginErrorSuffixes().includes(suffix), `en.json auth.loginErrors.${key} is not returned by rotationErrors.ts`)
}
assert.equal(loginCopy.rolledBack, 'Nothing was changed. Your old password still works.')

console.log('rotationErrors.test.ts: all assertions passed')
