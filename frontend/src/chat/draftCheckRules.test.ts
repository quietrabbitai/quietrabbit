import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { MessageInfo } from '../bindings.ts'
import { awaitsTypedAnswer, checkLines, checkRecord, readyAnswers, versionNote } from './draftCheckRules.ts'

const record = {
  items: [
    { said: '13 March', yours: '3 March', state: 'open' as const },
    { said: '$45', yours: null, state: 'open' as const },
  ],
  missing: ['3 March'],
  state: 'open' as const,
}

function message(kind: string, json: unknown): MessageInfo {
  return { kind, check_json: json === null ? null : JSON.stringify(json), content: '' } as MessageInfo
}

test('lines are matched to their details, whatever stands above them', () => {
  const content = 'Lead\nHeader\nfirst\nsecond\nmissing'
  assert.deepEqual(checkLines(content, record), {
    lead: ['Lead', 'Header'],
    items: ['first', 'second'],
    missing: ['missing'],
  })
  assert.equal(checkLines('first', record), null)
})

test('only an open check that is still the last message takes a typed answer', () => {
  const open = message('fact_check', record)
  assert.equal(awaitsTypedAnswer([open]), true)
  assert.equal(awaitsTypedAnswer([open, message('text', null)]), false)
  assert.equal(awaitsTypedAnswer([message('fact_check', { ...record, state: 'answered' })]), false)
  assert.equal(awaitsTypedAnswer([]), false)
  assert.equal(checkRecord(message('text', record)), null)
  assert.equal(checkRecord(message('fact_check', { nonsense: 1 })), null)
})

test('answers are sent only when every open detail has one', () => {
  const keep = { index: 0, choice: 'keep' as const, value: null }
  assert.equal(readyAnswers(record, { 0: keep }), null)
  assert.equal(readyAnswers(record, { 0: keep, 1: { index: 1, choice: 'value', value: ' ' } }), null)
  const remove = { index: 1, choice: 'remove' as const, value: null }
  assert.deepEqual(readyAnswers(record, { 0: keep, 1: remove }), [keep, remove])
})

test('a version note is read from a reply only', () => {
  const note = { version: 2, changed: ['removed $45'] }
  assert.deepEqual(versionNote(message('text', note)), note)
  assert.equal(versionNote(message('fact_check', note)), null)
  assert.equal(versionNote(message('text', null)), null)
})
