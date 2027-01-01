// Plain-assertion test for the restore-access submit (items.id=696, task 227 (c)).
//
//   node --experimental-strip-types src/auth/restoreSubmit.test.ts
//
// (also wired as part of `npm test`.) The rule, and source pins on
// RestoreAccessForm.tsx for what a rendered test would check.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { keepsWords, restoreSubmit } from './restoreSubmit.ts'

// 24 made-up lower-case words.
const PHRASE = Array.from({ length: 24 }, (_, i) => `word${'abcdefghijklmnopqrstuvwx'[i]}`.replace(/[0-9]/g, '')).join(' ')
const GOOD = 'correct horse battery'

assert.deepEqual(restoreSubmit(PHRASE, GOOD, GOOD), { kind: 'send' })
assert.equal(keepsWords(restoreSubmit(PHRASE, GOOD, GOOD)), false, 'a submit that is sent clears the words')

// Only the new password is wrong: caught here, the words stay.
for (const [next, confirm, problem] of [
  ['short', 'short', 'too_short'],
  [GOOD, `${GOOD}!`, 'mismatch'],
  ['', '', 'empty'],
] as const) {
  const outcome = restoreSubmit(PHRASE, next, confirm)
  assert.deepEqual(outcome, { kind: 'password', problem }, problem)
  assert.equal(keepsWords(outcome), true, problem)
}

// The phrase is wrong (alone or with the password): everything is cleared.
for (const phrase of ['', 'too few words', `${PHRASE} extra`, PHRASE.replace('worda', 'Word1')]) {
  for (const next of [GOOD, 'short']) {
    const outcome = restoreSubmit(phrase, next, next)
    assert.deepEqual(outcome, { kind: 'phrase_invalid' }, phrase)
    assert.equal(keepsWords(outcome), false, phrase)
  }
}

// The form: both passwords are cleared on every submit; the words only when
// the rule says so, and always before the backend is called.
const HERE = path.dirname(fileURLToPath(import.meta.url))
const form = fs.readFileSync(path.join(HERE, 'RestoreAccessForm.tsx'), 'utf8')
const submit = form.slice(form.indexOf('const handleSubmit'), form.indexOf('if (flow.state.kind'))
assert.match(submit, /const outcome = restoreSubmit\(submittedPhrase, next, confirm\)/)
assert.match(submit, /setNext\(''\)\s*setConfirm\(''\)/)
assert.match(submit, /if \(!keepsWords\(outcome\)\) setPhrase\(''\)/)
assert.ok(
  submit.indexOf("setPhrase('')") < submit.indexOf('flow.begin('),
  'the words are cleared before anything is sent',
)
assert.equal((submit.match(/setPhrase\(/g) ?? []).length, 1)
// Nothing of the words is logged, stored or copied.
assert.ok(!/console\.|localStorage|sessionStorage|clipboard/.test(form + fs.readFileSync(path.join(HERE, 'restoreSubmit.ts'), 'utf8')))
// The old blanket comment is gone, and the rule's header says why.
assert.ok(!form.includes('Cleared on every submit, valid or not.'))

console.log('restoreSubmit.test.ts: all assertions passed')
