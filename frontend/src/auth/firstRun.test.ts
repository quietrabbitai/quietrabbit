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
  countsAsFailedCheck,
  createErrorSuffix,
  gateView,
  newPhraseIntro,
  isRefusal,
  isStuckPrompt,
  offersSkipAfterFailedChecks,
  phraseReminder,
  unconfirmedPhrase,
  LOGIN_NO_ACCOUNT,
  NO_PENDING_PHRASE,
  TRIES_BEFORE_SHOWING_AGAIN,
  WRONG_WORDS,
} from './firstRun.ts'
import { lockNoticeSuffix, shownLockReason } from './sessionLock.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const read = (...parts: string[]) => fs.readFileSync(path.join(here, ...parts), 'utf8')
const en = JSON.parse(read('..', 'i18n', 'en.json')) as {
  auth: { createAccount: { errors: Record<string, string> } }
}

// -- the gate --------------------------------------------------------------
assert.equal(gateView({ confirmed: true, first_phrase_available: false, confirmation_lost: false }), 'open')
assert.equal(gateView({ confirmed: true, first_phrase_available: true, confirmation_lost: false }), 'open')
assert.equal(gateView({ confirmed: false, first_phrase_available: true, confirmation_lost: false }), 'firstPhrase')
assert.equal(gateView({ confirmed: false, first_phrase_available: false, confirmation_lost: false }), 'newPhrase')
// items.id=1083: a record lost with a damaged file is not "you never confirmed".
assert.equal(newPhraseIntro({ confirmed: false, first_phrase_available: false, confirmation_lost: false }), 'never')
assert.equal(newPhraseIntro({ confirmed: false, first_phrase_available: false, confirmation_lost: true }), 'settingsDamaged')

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

// -- a failed first check: Try again, then also the app --------------------
assert.equal(offersSkipAfterFailedChecks(0, 'database error: x'), false)
assert.equal(offersSkipAfterFailedChecks(1, 'database error: x'), false, 'not before a retry')
assert.equal(offersSkipAfterFailedChecks(2, 'database error: x'), true)
assert.equal(offersSkipAfterFailedChecks(7, 'database error: x'), true, 'no limit')

// Not for a session that is gone or a key change under way. The texts are read
// from where the backend writes them.
const rust = (...parts: string[]) => read('..', '..', '..', 'src-tauri', 'src', ...parts)
const excluded: [string, string][] = [
  ['auth/session.rs', 'not logged in'],
  ['auth/writer_gate.rs', "the account's data key is being changed, try again in a moment"],
  ['auth/writer_gate.rs', 'a key rotation is already in progress for this account'],
  ['auth/epoch_guard.rs', "this account's key was changed in another session, unlock again"],
  ['auth/epoch_guard.rs', "the account's data key is being changed, try again in a moment"],
]
for (const [file, text] of excluded) {
  assert.ok(rust(...file.split('/')).includes(`"${text}"`), `${file}: ${text}`)
  assert.equal(countsAsFailedCheck(text), false, text)
  assert.equal(offersSkipAfterFailedChecks(9, text), false, text)
}
assert.equal(countsAsFailedCheck('could not check the account key epoch: disk'), true)

// -- a change that could not get through -----------------------------------
assert.equal(isStuckPrompt('ceiling'), true)
assert.equal(isStuckPrompt('not_stopping'), true)
for (const kind of ['idle', 'ask', 'waiting'] as const) assert.equal(isStuckPrompt(kind), false, kind)

// Every place a change can fail tells the gate.
const flow = read('NewRecoveryPhraseFlow.tsx')
const begin = flow.slice(flow.indexOf('const handleBegin'), flow.indexOf('const start ='))
assert.ok(begin.includes('if (isRefusal(result.error.code)) onRefused?.()'), 'the step before the words')
const outcome = flow.slice(flow.indexOf('useWritersFlow('), flow.indexOf('const cancelPhrase'))
assert.ok(outcome.includes('if (isRefusal(result.error.code)) onRefused?.()'), 'the confirm step')
assert.ok(flow.includes('if (stuck) onRefused?.()'), 'a stuck task')

// -- the reminder ----------------------------------------------------------
assert.equal(phraseReminder('confirmed'), null)
assert.equal(phraseReminder('none'), 'missing')
// A record lost with a damaged file is not "you have none": it has its own
// state from the gate to the line at the top.
const lost = { confirmed: false, first_phrase_available: false, confirmation_lost: true }
assert.equal(unconfirmedPhrase(lost), 'lost')
assert.equal(unconfirmedPhrase({ ...lost, confirmation_lost: false }), 'none')
assert.equal(phraseReminder('lost'), 'lost')
assert.ok(read('PhraseGate.tsx').includes('knownUnconfirmed.current = unconfirmedPhrase(result.data)'))
// A failed check is never a confirmation, and never offers to replace a phrase.
assert.equal(phraseReminder('unknown'), 'unchecked')

// Mounted on one condition, above the content, with nothing that hides it.
const shell = read('..', 'navShell', 'NavShell.tsx')
assert.match(shell, /\{phraseReminder && \(\s*<PhraseReminder\s+kind=\{phraseReminder\}/)
assert.equal(shell.match(/phraseReminder && \(/g)?.length, 1)
assert.ok(shell.indexOf('<PhraseReminder') < shell.indexOf('nav-shell__content'))
assert.ok(shell.indexOf('<PhraseReminder') < shell.indexOf('showPrivacyCheckBanner(privacyFilter) &&'))
const reminder = read('..', 'navShell', 'PhraseReminder.tsx')
assert.ok(!/dismiss\w*\(|onClose|return null|setFilled\(false\)/i.test(reminder))
assert.ok(reminder.includes('<output>') && !reminder.includes('role="alert"'))
assert.ok(read('..', 'App.tsx').includes('phraseReminder={phraseReminder(phrase)}'))
assert.match(reminder, /\{kind !== 'unchecked' && \(\s*<button[^>]*onClick=\{onMakeOne\}/)
for (const key of ['text', 'lost', 'unchecked']) {
  assert.ok(reminder.includes(`t('auth.phraseReminder.${key}')`), key)
}

// -- what the sign-in screen says after a new phrase -----------------------
const changed = 'recovery_phrase_changed'
assert.equal(shownLockReason(changed, 'phraseGate', 'unknown'), 'recovery_phrase_set')
assert.equal(shownLockReason(changed, 'loggedIn', 'none'), 'recovery_phrase_set')
assert.equal(shownLockReason(changed, 'loggedIn', 'lost'), 'recovery_phrase_set')
assert.equal(shownLockReason(changed, 'loggedIn', 'confirmed'), changed)
assert.equal(shownLockReason(changed, 'loggedIn', 'unknown'), changed)
assert.equal(shownLockReason('idle', 'phraseGate', 'none'), 'idle')
assert.equal(lockNoticeSuffix('recovery_phrase_set'), 'recoveryPhraseSet')
assert.ok(read('..', 'App.tsx').includes('shownLockReason(reason, bootStateRef.current, phraseRef.current)'))
