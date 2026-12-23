// Plain-assertion test for the web search card (items.id=939), same convention
// as privacyCheckBanner.test.ts.
//
//   node --experimental-strip-types src/webSearch/webSearchRules.test.ts
//
// (also wired as part of `npm test`.) It reads the component's source for the
// rules a rendered test would check: nothing is sent by default.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { enterSends, inputRows, isThisChat, offerSurvives, webSearchErrorText } from './webSearchRules.ts'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const read = (...p: string[]) => fs.readFileSync(path.join(HERE, ...p), 'utf8')
const en = JSON.parse(read('..', 'i18n', 'en.json'))
const t = (key: string) => {
  const value = key.split('.').reduce((o: any, k) => o?.[k], en)
  assert.equal(typeof value, 'string', `missing en.json key ${key}`)
  return value as string
}

// Every error code the backend can return has a sentence.
const open = read('..', '..', '..', 'src-tauri', 'src', 'conductor', 'web_search', 'open.rs')
const codes = [...open.matchAll(/#\[error\("(web_search_[a-z_]+)"\)\]/g)].map((m) => m[1])
assert.equal(codes.length, 5)
for (const code of codes) assert.notEqual(webSearchErrorText(t, code), code)
assert.equal(webSearchErrorText(t, 'persona_not_found'), 'persona_not_found')
assert.equal(offerSurvives('web_search_empty'), true)
assert.equal(offerSurvives('web_search_record_failed'), false)

// Enter sends; Shift+Enter and a composing Enter do not.
const key = (over: Partial<{ key: string; shiftKey: boolean; isComposing: boolean }>) => ({
  key: 'Enter',
  shiftKey: false,
  isComposing: false,
  ...over,
})
assert.equal(enterSends(key({})), true)
assert.equal(enterSends(key({ shiftKey: true })), false)
assert.equal(enterSends(key({ isComposing: true })), false)
assert.equal(enterSends(key({ key: 'a' })), false)
assert.equal(inputRows(''), 1)
assert.equal(inputRows('a\nb\nc'), 3)
assert.equal(inputRows('\n'.repeat(20)), 6)
assert.equal(isThisChat({ persona_id: 'p', context_key: 'c' }, 'p', 'c'), true)
assert.equal(isThisChat({ persona_id: 'p', context_key: 'c' }, 'p', 'd'), false)

// The card: every sentence exists, no form or autofocus, and every answer is
// inside a click handler with an id and a button, never a text or an address.
const card = read('SearchCard.tsx')
for (const m of card.matchAll(/t\('(navShell\.webSearch\.[A-Za-z]+)'\)/g)) t(m[1])
assert.ok(!/<form|autoFocus|type="submit"|onKeyDown/.test(card))
assert.equal((card.match(/answerWebSearch\(/g) ?? []).length, 1)
assert.ok(card.includes('.answerWebSearch(personaId, contextKey, searchId, choice)'))
for (const m of card.matchAll(/answer\((?:card\.id|searchId), '[a-z_]+'\)/g)) {
  const before = card.slice(0, m.index)
  assert.ok(before.slice(before.lastIndexOf('button(')).includes('() =>'), m[0])
}
assert.ok(!card.includes('dangerouslySetInnerHTML') && !card.includes('console.'))
// The card never dismisses on unmount; the chat does when it is left.
assert.ok(!card.includes('dismissWebSearch'))
const pane = read('..', 'chat', 'ChatPane.tsx')
assert.ok(pane.includes('commands.dismissWebSearch(personaId, contextKey)'))
assert.ok(/<textarea[\s\S]{0,200}chat-pane-input-/.test(pane))

console.log('webSearchRules.test.ts: all assertions passed')
