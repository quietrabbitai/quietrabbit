// Plain-assertion test for contextMenu.ts (items.id=1088):
//   node --experimental-strip-types src/lib/contextMenu.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { allowsEditMenu } from './contextMenu.ts'

const el = (tagName: string, more: Record<string, unknown> = {}) =>
  ({ tagName, readOnly: false, matches: () => false, ...more }) as unknown as EventTarget

for (const type of ['text', 'password', 'email', 'search', 'tel', 'url', 'number']) {
  assert.equal(allowsEditMenu(el('INPUT', { type })), true, type)
}
assert.equal(allowsEditMenu(el('TEXTAREA', { type: 'textarea' })), true)
for (const type of ['checkbox', 'radio', 'button', 'submit', 'range', 'file']) {
  assert.equal(allowsEditMenu(el('INPUT', { type })), false, type)
}
assert.equal(allowsEditMenu(el('INPUT', { type: 'text', readOnly: true })), false)
assert.equal(allowsEditMenu(el('TEXTAREA', { readOnly: true })), false)
// Disabled itself or through its fieldset.
assert.equal(allowsEditMenu(el('TEXTAREA', { matches: (s: string) => s === ':disabled' })), false)
for (const tag of ['DIV', 'PRE', 'BUTTON', 'SELECT', 'CANVAS']) assert.equal(allowsEditMenu(el(tag)), false, tag)
assert.equal(allowsEditMenu(null), false)

const app = readFileSync(new URL('../App.tsx', import.meta.url), 'utf8')
assert.match(app, /if \(!allowsEditMenu\(event\.target\)\) event\.preventDefault\(\)/)

console.log('contextMenu.test.ts: ok')
