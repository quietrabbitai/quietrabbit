// Plain-assertion test for what the restore-access and interrupted-change forms
// do with the 24 words (items.id=696, task 227 (c), with Jason's ruling of
// 2027-01-01 21:12).
//
//   node --experimental-strip-types src/auth/restoreSubmit.test.ts
//
// (also wired as part of `npm test`.) The rule, and source pins on both forms
// for what a rendered test would check.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { KEEP_WORDS_CODES, keepsWordsAfterAnswer, restoreSubmit } from './restoreSubmit.ts'

// 24 made-up lower-case words.
const PHRASE = Array.from({ length: 24 }, (_, i) => `word${'abcdefghijklmnopqrstuvwx'[i]}`.replace(/[0-9]/g, '')).join(' ')
const GOOD = 'correct horse battery'

assert.deepEqual(restoreSubmit(PHRASE, GOOD, GOOD), { kind: 'send' })

// Caught in the form: a wrong new password, or words the form finds wrong
// (count or characters). The words stay: the form clears them on no outcome
// (pinned below).
for (const [next, confirm, problem] of [
  ['short', 'short', 'too_short'],
  [GOOD, `${GOOD}!`, 'mismatch'],
  ['', '', 'empty'],
] as const) {
  const outcome = restoreSubmit(PHRASE, next, confirm)
  assert.deepEqual(outcome, { kind: 'password', problem }, problem)
}
for (const phrase of ['too few words', `${PHRASE} extra`, PHRASE.replace('worda', 'Word1')]) {
  for (const next of [GOOD, 'short']) {
    const outcome = restoreSubmit(phrase, next, next)
    assert.deepEqual(outcome, { kind: 'phrase_invalid' }, phrase)
  }
}

// The backend's answer. The words stay only when it says they do not open the
// account (one code for a wrong phrase and an unknown account) or that they are
// not a phrase; they go on success, on a cancelled prompt and on every other code.
assert.deepEqual([...KEEP_WORDS_CODES], ['invalid_credentials', 'phrase_invalid'])
const bindings = fs.readFileSync(new URL('../bindings.ts', import.meta.url), 'utf8')
const rotation = bindings.slice(bindings.indexOf('export type KeyRotationError'))
const codes = [...rotation.slice(0, rotation.indexOf('\nexport ')).matchAll(/\{ code: "([a-z_]+)"/g)].map((m) => m[1])
assert.ok(codes.length >= 10, 'the codes of KeyRotationError')
for (const code of codes) {
  const kept = keepsWordsAfterAnswer({ status: 'error', error: { code } as { code: 'internal' } })
  assert.equal(kept, code === 'invalid_credentials' || code === 'phrase_invalid', code)
}
assert.equal(keepsWordsAfterAnswer({ status: 'ok' }), false, 'success clears the words')
assert.equal(keepsWordsAfterAnswer(null), false, 'a cancelled prompt clears the words')

const HERE = path.dirname(fileURLToPath(import.meta.url))
const read = (name: string) => fs.readFileSync(path.join(HERE, name), 'utf8')

// Restore access: both passwords are cleared on every submit; the words only as
// the rule says, in the form and after the answer; Back leaves the form, which
// drops them (App unmounts it).
const form = read('RestoreAccessForm.tsx')
const submit = form.slice(form.indexOf('const handleSubmit'), form.indexOf('if (flow.state.kind'))
assert.match(submit, /const outcome = restoreSubmit\(submittedPhrase, next, confirm\)/)
assert.match(submit, /setNext\(''\)\s*setConfirm\(''\)/)
assert.ok(!submit.includes('setPhrase('), 'the submit itself never clears the words')
const answered = form.slice(form.indexOf('useWritersFlow(('), form.indexOf('const handleSubmit'))
assert.match(answered, /if \(!keepsWordsAfterAnswer\(result\)\) setPhrase\(''\)/)
assert.ok(answered.indexOf("setPhrase('')") < answered.indexOf('onBack()'), 'cleared before leaving on success')
assert.match(form, /<button type="button" onClick=\{onBack\} disabled=\{submitting\}>/)
assert.equal((form.match(/setPhrase\(''\)/g) ?? []).length, 1)

// Interrupted change, cancel with the phrase: the same rule. The words are
// cleared on success, on the form's own Back and after every other answer; the
// password is cleared on every submit.
const interrupted = read('InterruptedChangeScreen.tsx')
const cancel = interrupted.slice(interrupted.indexOf('const handleCancel'), interrupted.indexOf('if (cancelled)'))
assert.match(cancel, /setPassword\(''\)/)
assert.ok(!/^\s*setPhrase\(''\)\s*$/m.test(cancel.slice(0, cancel.indexOf('setSubmitting(true)'))), 'not cleared before the check')
assert.match(cancel, /if \(!keepsWordsAfterAnswer\(result\)\) setPhrase\(''\)/)
assert.match(interrupted, /setMethod\(null\)\s*setPhrase\(''\)\s*setError\(null\)/)

// Back (and every way off either screen) changes LoginForm's mode, which
// unmounts the form, and its words with it.
const login = read('LoginForm.tsx')
assert.match(login, /if \(mode === 'restore'\) \{\s*return \(\s*<RestoreAccessForm\s+initialDisplayName=\{displayName\}\s+onBack=\{backToLogin\}/)
assert.match(login, /if \(mode === 'interrupted'\) \{\s*return \(\s*<InterruptedChangeScreen/)

// Nothing of the words is logged, stored or copied.
for (const src of [form, interrupted, read('restoreSubmit.ts')]) {
  assert.ok(!/console\.|localStorage|sessionStorage|clipboard/.test(src))
}

console.log('restoreSubmit.test.ts: all assertions passed')
