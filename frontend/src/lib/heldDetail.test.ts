import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import { heldAction, heldReason, mayBeSavedAnyway, notSavedKind, notSavedText } from './heldDetail.ts'

const en = JSON.parse(readFileSync(new URL('../i18n/en.json', import.meta.url), 'utf8'))
const kinds = JSON.parse(
  readFileSync(
    new URL('../../../src-tauri/block_data/restricted_fact_kinds.json', import.meta.url),
    'utf8',
  ),
)
const held = en.navShell.held
const t = (key: string, values?: Record<string, string>) => {
  const text = key.split('.').reduce((o: any, k) => o?.[k], en)
  assert.equal(typeof text, 'string', key)
  return (text as string).replace(/\{\{(\w+)\}\}/g, (_, n) => values?.[n] ?? `{{${n}}}`)
}

test('every kind of the check has a name, and no other', () => {
  assert.deepEqual(Object.keys(held.kind).sort(), Object.keys(kinds.kinds).sort())
})

test('the reason names the kind, and a phrase has no button', () => {
  const card = { kind: 'card_number', releasable: true }
  assert.match(heldReason(t, card), /a card number.*stays on this computer/)
  assert.equal(heldAction(t, card), held.notOne)
  assert.equal(heldAction(t, { kind: null, releasable: true }), held.allowAgain)
  assert.equal(heldAction(t, { kind: 'recovery_phrase', releasable: false }), null)
})

test('a refused save says what was not saved', () => {
  assert.equal(notSavedKind('fact_not_saved:password'), 'password')
  assert.equal(notSavedKind('invalid_value'), null)
  assert.match(notSavedText(t, 'password'), /a password, so it wasn't saved/)
  assert.ok(notSavedText(t, 'security_code').includes(held.noSecurityCodes))
  assert.equal(mayBeSavedAnyway('recovery_phrase'), false)
  assert.equal(mayBeSavedAnyway('pin'), true)
})

test('no sentence says QR', () => {
  assert.doesNotMatch(JSON.stringify(held), /\bQR\b/)
})
