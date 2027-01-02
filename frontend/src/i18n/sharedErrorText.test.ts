// Plain-assertion test for sharedErrorText.ts (items.id=638), same
// convention as the other *.test.ts files:
//
//   node --experimental-strip-types src/i18n/sharedErrorText.test.ts
//
// (also wired as part of `npm test`.)
//
// The session guard (items.id=638) lets many commands answer with two new
// codes. Without copy they would show on screen as raw text, so this test
// checks: each code has its English text in en.json, the text is the wording
// drafted for Jason, any other error passes through unchanged, and every
// screen that shows a command's error text through a `{ message: ... }`
// template passes it through sharedErrorText first.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import type { TFunction } from 'i18next'
import { sharedErrorText, SHARED_ERROR_CODES } from './sharedErrorText.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const SRC_ROOT = path.resolve(here, '..')
const en = JSON.parse(fs.readFileSync(path.join(here, 'en.json'), 'utf8')) as Record<string, unknown>

// A stand-in for i18next's t(): looks a dotted key up in en.json, and returns
// the key itself when it is missing (what i18next does).
function lookup(key: string): string {
  let node: unknown = en
  for (const part of key.split('.')) {
    if (node === null || typeof node !== 'object' || !(part in node)) return key
    node = (node as Record<string, unknown>)[part]
  }
  return typeof node === 'string' ? node : key
}
const t = lookup as unknown as TFunction

// The two codes items.id=638 added, with the wording drafted for Jason.
assert.equal(
  sharedErrorText(t, 'persona_lookup_unavailable'),
  "Couldn't check this Persona just now. Try again.",
)
assert.equal(
  sharedErrorText(t, 'friction_gate_nonce_invalid'),
  'This confirmation has expired. Save your change again to see it.',
)
assert.equal(
  sharedErrorText(t, 'turn_saved_no_reply'),
  "Your message was saved, but the reply could not be started. Send a new message to continue.",
)
assert.equal(
  sharedErrorText(t, 'chat_focus_mismatch'),
  'This chat was started in a different Focus. Start a new chat to send this.',
)
assert.equal(
  sharedErrorText(t, 'focus_limit_unavailable'),
  "Couldn't open this Focus's settings just now. Try again.",
)
assert.deepEqual([...SHARED_ERROR_CODES].sort(), [
  'chat_focus_mismatch',
  'focus_limit_unavailable',
  'friction_gate_nonce_invalid',
  'persona_lookup_unavailable',
  'turn_saved_no_reply',
  'writing_model_needed',
])
// Every listed code has copy, never the raw code.
for (const code of SHARED_ERROR_CODES) {
  const text = sharedErrorText(t, code)
  assert.notEqual(text, code, `${code} has no text`)
  assert.ok(!text.startsWith('errors.'), `${code}: en.json key missing (${text})`)
}
// ...and en.json holds no shared error text that nothing returns.
const sharedCopy = (en.errors as Record<string, unknown> | undefined) ?? {}
const returned = new Set(SHARED_ERROR_CODES.map((c) => sharedErrorText(t, c)))
for (const [key, value] of Object.entries(sharedCopy)) {
  assert.ok(returned.has(value as string), `en.json errors.${key} is not returned by sharedErrorText`)
}

// Anything else passes through unchanged: other codes keep their own
// per-screen handling, and a backend message is shown as before.
for (const other of ['persona_not_found', 'not logged in', 'Could not reach the database', '']) {
  assert.equal(sharedErrorText(t, other), other)
}

// Every `{ message: ... }` error template outside the sign-in screens goes
// through sharedErrorText, so either code reads as text wherever it lands.
// The sign-in screens are left out: they run before any session exists, and
// neither code can come back there.
function walk(dir: string): string[] {
  const out: string[] = []
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name)
    if (entry.isDirectory()) out.push(...walk(full))
    else if (entry.name.endsWith('.tsx')) out.push(full)
  }
  return out
}
const SIGN_IN_FILES = new Set(['auth/CreateAccountForm.tsx', 'auth/LoginForm.tsx', 'App.tsx'])
const unwrapped: string[] = []
let wrapped = 0
for (const file of walk(SRC_ROOT)) {
  const rel = path.relative(SRC_ROOT, file).split(path.sep).join('/')
  if (SIGN_IN_FILES.has(rel)) continue
  const text = fs.readFileSync(file, 'utf8')
  for (const m of text.matchAll(/\{\s*message:\s*([^}]*)\}/g)) {
    if (m[1].trimStart().startsWith('sharedErrorText(t,')) wrapped += 1
    else unwrapped.push(`${rel}: { message: ${m[1].trim()} }`)
  }
}
assert.deepEqual(unwrapped, [], 'error templates that show a shared code raw')

// The same holds for a command's error rendered on its own, `{copyError}`.
const bare: string[] = []
for (const file of walk(SRC_ROOT)) {
  const rel = path.relative(SRC_ROOT, file).split(path.sep).join('/')
  if (SIGN_IN_FILES.has(rel)) continue
  for (const m of fs.readFileSync(file, 'utf8').matchAll(/^\s*\{(\w+Error)\}\s*$/gm)) {
    bare.push(`${rel}: {${m[1]}}`)
  }
}
assert.deepEqual(bare, [], 'bare error renders that show a shared code raw')
assert.ok(wrapped >= 20, `expected the error templates to be found, found ${wrapped}`)

console.log('sharedErrorText.test.ts: all assertions passed')
