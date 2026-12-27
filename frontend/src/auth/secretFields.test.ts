// Recovery words and passwords are typed into password boxes only (items.id=1076,
// Jason's ruling 2026-12-26). That is the one mark every webview hands to the
// input method, so it does not learn or send what is typed.
//   node --experimental-strip-types src/auth/secretFields.test.ts
import assert from 'node:assert/strict'
import { readdirSync, readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import path from 'node:path'
import { endWord, enterAction, joinPasted, pasteInto, typedView } from './typedSecretRules.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const src = path.join(here, '..')
const read = (file: string) => readFileSync(path.join(src, file), 'utf8')

// -- paste never joins words -------------------------------------------------
for (const gap of ['\n', '\r\n', '\r', '\t', '\u00a0', '\u0085', '\u200b', '\u2028', '\u3000', ' \r\n\t ']) {
  assert.equal(joinPasted(`zebra${gap}walnut${gap}orbit`), 'zebra walnut orbit', JSON.stringify(gap))
}
assert.equal(joinPasted('zebra\n'), 'zebra ')
// At the caret, and over the selection.
assert.deepEqual(pasteInto('zebra orbit', 6, 6, 'walnut\n'), { value: 'zebra walnut orbit', caret: 13 })
assert.deepEqual(pasteInto('zebra xxx orbit', 6, 9, 'walnut'), { value: 'zebra walnut orbit', caret: 12 })
assert.deepEqual(pasteInto('', 0, 0, 'zebra\r\nwalnut\torbit\u00a0quartz'), {
  value: 'zebra walnut orbit quartz',
  caret: 25,
})

// Pasted beside a word with no space between, it gets one.
for (const [value, start, end, pasted, want] of [
  ['zebra', 5, 5, 'walnut', 'zebra walnut'],
  ['walnut', 0, 0, 'zebra', 'zebra walnut'],
  ['zebra orbit', 5, 5, 'walnut', 'zebra walnut orbit'],
  ['zebra walnut', 5, 12, 'orbit', 'zebra orbit'],
  ['zebra walnut', 0, 6, 'orbit', 'orbit walnut'],
  // Inside a word, or over the end of one, it is a correction and stays joined.
  ['zera', 2, 2, 'b', 'zebra'],
  ['zebxx', 3, 5, 'ra', 'zebra'],
] as const) {
  assert.equal(pasteInto(value, start, end, pasted).value, want, `${value} ${start} ${end} ${pasted}`)
}

// -- Enter ends a word in the recovery box and never submits it ----------------
for (const [value, start, end, want, caret] of [
  ['zebra', 5, 5, 'zebra ', 6], // at the end
  ['zebrawalnut', 5, 5, 'zebra walnut', 6], // in the middle
  ['zebra xxx orbit', 6, 9, 'zebra orbit', 6], // over a selection
  ['zebraxxxorbit', 5, 8, 'zebra orbit', 6],
  ['zebra ', 6, 6, 'zebra ', 6], // a space before: no second one
  ['zebra walnut', 5, 5, 'zebra walnut', 6], // a space after: step over it
  ['', 0, 0, '', 0], // empty box
  ['zebra', 0, 5, '', 0],
  ['zebra', 0, 0, ' zebra', 1],
] as const) {
  assert.deepEqual(endWord(value, start, end), { value: want, caret }, `${value} ${start} ${end}`)
}
const enter = { key: 'Enter', keyCode: 13, isComposing: false, ctrlKey: false, altKey: false, metaKey: false }
assert.equal(enterAction(enter, false), 'endWord')
assert.equal(enterAction({ ...enter, metaKey: true }, false), 'endWord') // it submits, and was a line break
assert.equal(enterAction({ ...enter, altKey: true }, false), 'block') // it submits, and was nothing
assert.equal(enterAction({ ...enter, ctrlKey: true }, false), 'leave') // it does not submit
assert.equal(enterAction({ ...enter, isComposing: true }, false), 'leave')
assert.equal(enterAction({ ...enter, keyCode: 229 }, false), 'leave')
assert.equal(enterAction({ ...enter, key: 'a' }, false), 'leave')
// The word check keeps Enter as it is.
for (const event of [enter, { ...enter, altKey: true }]) assert.equal(enterAction(event, true), 'leave')

// -- what shows under a box ----------------------------------------------------
assert.deepEqual(typedView('zebra  Walnut ', 'words', false), { kind: 'words', words: ['zebra', 'Walnut'] })
// One word of the word check: no number, so none contradicts "Word 7".
assert.deepEqual(typedView('walnut', 'word', false), { kind: 'text', text: 'walnut' })
// A password shows exactly as typed, spaces included.
assert.deepEqual(typedView(' two  words ', 'password', false), { kind: 'text', text: ' two  words ' })
for (const kind of ['words', 'word', 'password'] as const) {
  assert.equal(typedView('zebra', kind, true), null, 'nothing shows while disabled')
  assert.equal(typedView('', kind, false), null)
}
assert.equal(typedView('  ', 'words', false), null)

// -- the fields themselves -----------------------------------------------------
const recovery = read('auth/RecoveryWordsField.tsx')
const password = read('auth/PasswordField.tsx')
for (const [name, text] of [['RecoveryWordsField', recovery], ['PasswordField', password]]) {
  assert.match(text, /type="password"/, name)
  assert.ok(!/type=("text"|\{)/.test(text), `${name} never becomes another type`)
  assert.ok(!text.includes('<textarea'), name)
}
assert.match(recovery, /autoComplete="off"/)
assert.match(recovery, /onPaste=\{[\s\S]*onDrop=\{/)
assert.match(recovery, /pasteInto\(/)
// Enter: the field stops the submit before anything else.
assert.match(recovery, /onKeyDown=\{handleKeyDown\}/)
assert.match(recovery, /if \(action === 'leave'\) return\s+event\.preventDefault\(\)/)
// The eye button: masked again on submit, and nothing shows while disabled.
assert.match(password, /addEventListener\('submit', mask\)/)
assert.match(password, /const revealed = shown && !disabled/)
assert.match(password, /revealed \? typedView\(/)

const typed = read('auth/TypedSecret.tsx')
assert.ok(!/aria-live|aria-describedby|role="(status|alert|log)"/.test(typed + recovery + password))
assert.match(recovery, /aria-details=/)
assert.match(password, /aria-details=/)
const css = read('auth/TypedSecret.css')
assert.match(css, /\.typed-secret \{[^}]*user-select: none;/)
assert.match(css, /\.typed-secret \{[^}]*overflow-wrap: anywhere;/)
assert.match(css, /\.typed-secret \{[^}]*min-width: 0;/)

// -- every recovery box uses the field -----------------------------------------
for (const file of ['auth/RestoreAccessForm.tsx', 'auth/InterruptedChangeScreen.tsx', 'auth/RecoveryPhraseDisplay.tsx']) {
  assert.match(read(file), /<RecoveryWordsField\s/, file)
}

// -- guard: a new unmarked box fails here ---------------------------------------
/** The raw `<input>` and `<textarea>` tags of a file, each up to its `/>`. */
const boxes = (text: string) => text.match(/<(input|textarea)\b[\s\S]*?\/>/g) ?? []
// Boxes under auth/ that hold no secret. A new one needs a line here.
const NOT_SECRET = ['login-display-name', 'create-display-name', 'restore-display-name']
const files = readdirSync(src, { recursive: true, encoding: 'utf8' })
  .map((file) => file.split(path.sep).join('/'))
  .filter((file) => file.endsWith('.tsx'))
assert.ok(files.includes('auth/LoginForm.tsx'))
let checked = 0
for (const file of files) {
  for (const box of boxes(read(file))) {
    checked += 1
    const masked = /^<input\b/.test(box) && /\btype="password"/.test(box)
    // A read-only box cannot be typed into (the hidden user name for password managers).
    if (masked || /\breadOnly\b/.test(box)) continue
    if (file.startsWith('auth/')) {
      const id = /\bid="([^"]*)"/.exec(box)?.[1]
      assert.ok(id !== undefined && NOT_SECRET.includes(id), `${file}: a box that is not a password box\n${box}`)
    } else {
      assert.ok(!/phrase|mnemonic|recovery/i.test(box), `${file}: a recovery-word box outside auth/\n${box}`)
    }
  }
}
assert.ok(checked > 10)

console.log('secretFields.test.ts: ok')
