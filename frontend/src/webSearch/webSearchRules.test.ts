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
import { editKeptAfterRefusal, editKeptWithCard, enterSends, inputRows, isThisChat, keepsEnd, offerSurvives, webSearchErrorText } from './webSearchRules.ts'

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
assert.equal(codes.length, 6)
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
// The notice for searches that are off names the place that turns them on, as the
// app names it.
assert.equal(
  t('navShell.webSearch.localOnly'),
  `Web searches are turned off for this chat. You can turn them on in the ${t(
    'navShell.library',
  )}, under ${t('navShell.history.yourFocusesAction')}.`,
)

// A setting that cannot be read has its own line, as a card and as a refusal: nobody
// knows then whether searches are off.
assert.equal(
  t('navShell.webSearch.settingUnreadable'),
  "Couldn't check whether web searches are turned on for this chat. Nothing was sent. Ask again to search.",
)
assert.equal(
  webSearchErrorText(t, 'web_search_setting_unreadable'),
  t('navShell.webSearch.settingUnreadable'),
)
// Every notice the backend can put up has a line of its own on the card.
const backendCard = read('..', '..', '..', 'src-tauri', 'src', 'commands', 'web_search.rs')
const notices = [...backendCard.matchAll(/Card::Notice\(Notice::(\w+)\) => WebSearchCard::\1,/g)].map((m) =>
  m[1].replace(/(?!^)[A-Z]/g, (c) => `_${c}`).toLowerCase(),
)
assert.deepEqual(notices, ['local_only', 'setting_unreadable', 'check_not_ready', 'check_failed'])
const lines = notices.map((kind) => {
  const line = card.match(
    new RegExp(`card\\?\\.kind === '${kind}' &&[\\s(]*<p>\\{t\\('(navShell\\.webSearch\\.\\w+)'\\)\\}</p>`),
  )
  assert.ok(line, `${kind} has a line on the card`)
  return t(line[1])
})
assert.equal(new Set(lines).size, notices.length)

// The card never dismisses on unmount; the chat does when it is left.
assert.ok(!card.includes('dismissWebSearch'))
const pane = read('..', 'chat', 'ChatPane.tsx')
assert.ok(pane.includes('commands.dismissWebSearch(personaId, contextKey)'))
assert.ok(/<textarea[\s\S]{0,200}chat-pane-input-/.test(pane))

// The card shortens the transcript: one that showed its end stays at its end.
{
  // 1000px of chat, a 600px pane at its end, then the card takes 200px.
  const at = (scrollTop: number, clientHeight = 400) => ({ scrollTop, scrollHeight: 1000, clientHeight })
  assert.equal(keepsEnd(at(400), 600), true)
  assert.equal(keepsEnd(at(396), 600), true)
  assert.equal(keepsEnd(at(395), 600), false)
  // Scrolled up: not moved.
  assert.equal(keepsEnd(at(100), 600), false)
  // Nothing to scroll before the card, and the card makes it overflow.
  assert.equal(keepsEnd({ scrollTop: 0, scrollHeight: 500, clientHeight: 300 }, 500), true)
  // The card grows again (edit box, two choices).
  assert.equal(keepsEnd(at(600, 300), 400), true)
  // Taller or unchanged: left alone.
  assert.equal(keepsEnd(at(400, 600), 400), false)
  assert.equal(keepsEnd(at(400, 600), 600), false)
  assert.equal(keepsEnd(at(597, 403), 400), false)
  const pane = read('..', 'chat', 'ChatPane.tsx')
  assert.match(pane, /new ResizeObserver\(\(\) => \{\s*if \(keepsEnd\(el, height\)\) el\.scrollTop = el\.scrollHeight\s*height = el\.clientHeight/)
}

// items.id=696 (task 227 (b)): a refusal that ends the offer keeps the search the
// person edited, on the card, where nothing can be sent from it; a refusal that
// leaves the offer keeps the edit box as it was.
{
  const edited = 'flights to the coast in may'
  for (const code of [...codes, 'persona_not_found', 'not logged in']) {
    const kept = editKeptAfterRefusal(code, edited)
    assert.equal(kept, offerSurvives(code) ? null : edited, code)
  }
  assert.equal(editKeptAfterRefusal('web_search_not_waiting', null), null, 'no edit, nothing kept')
  assert.equal(editKeptAfterRefusal('web_search_not_waiting', '  \n '), null, 'an empty edit is not kept')
  const card = read('SearchCard.tsx')
  // check() hands its text to refused(), which keeps what the rule keeps.
  assert.match(card, /refused\(result\.error, text\)/)
  assert.match(card, /setKept\(editKeptAfterRefusal\(code, edited\)\)/)
  // A new card clears it; the kept text is a read-only box with no button of its own.
  assert.match(card, /setCard\(result\.data\)\s*setDone\(null\)\s*setEdit\(null\)\s*setKept\(null\)/)
  const shown = card.slice(card.indexOf('{kept !== null && ('))
  const box = shown.slice(0, shown.indexOf('</>'))
  assert.match(box, /<textarea[\s\S]*readOnly[\s\S]*value=\{kept\}/)
  assert.ok(!/button\(|onClick|answer|check\(/.test(box), 'nothing can be sent from the kept text')
}

// items.id=696 follow-up (Jason 2027-01-01 21:12): the last edited search is kept
// on the two paths where it was lost after the edit itself was accepted: the
// edit answered with a card that offers nothing (the local-only notice, and the
// two check notices, which end the offer the same way), and a refusal of the
// Search press that follows an accepted edit (record failed, local only, no
// longer waiting).
{
  const edited = 'flights to the coast in may'
  for (const kind of ['local_only', 'setting_unreadable', 'check_not_ready', 'check_failed'] as const) {
    assert.equal(editKeptWithCard(kind, edited), edited, kind)
  }
  for (const kind of ['plain', 'sensitive'] as const) {
    assert.equal(editKeptWithCard(kind, edited), null, `${kind}: the edit is on the card`)
  }
  assert.equal(editKeptWithCard('local_only', '  '), null, 'an empty edit is not kept')
  // Every code the Search press can answer with, after an accepted edit.
  for (const code of [
    'web_search_record_failed',
    'web_search_local_only',
    'web_search_setting_unreadable',
    'web_search_not_waiting',
  ]) {
    assert.equal(editKeptAfterRefusal(code, edited), edited, code)
  }
  const card = read('SearchCard.tsx')
  // The accepted edit is remembered; a notice card keeps it at once.
  assert.match(card, /setLastEdit\(offersSearch\(result\.data\.kind\) \? text : null\)/)
  assert.match(card, /setKept\(editKeptWithCard\(result\.data\.kind, text\)\)/)
  // A refused Search press keeps the last accepted edit.
  const answer = card.slice(card.indexOf('const answer = useCallback'), card.indexOf('const check = useCallback'))
  assert.match(answer, /refused\(result\.error, lastEdit\)/)
  assert.match(answer, /\[personaId, contextKey, refused, lastEdit\]/)
  // A new card from the backend clears both.
  assert.match(card, /setKept\(null\)\s*setLastEdit\(null\)/)
  // The kept text shows beside a notice card too, never beside an offer.
  assert.match(card, /\{kept !== null && \(/)
  assert.ok(!card.includes('{card === null && kept !== null'))
}

console.log('webSearchRules.test.ts: all assertions passed')
