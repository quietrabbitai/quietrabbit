// Plain-assertion test for unsentChat.ts (items.id=584, 1079), matching
// frictionGateDetail.test.ts's convention: run directly on Node's built-in
// TypeScript support, no framework.
//
//   node --experimental-strip-types src/navShell/unsentChat.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { chatForPersona, createUnsentChat } from './unsentChat.ts'

// A placeholder chat belongs to the given persona and uses the chat-{id} key.
const chat = createUnsentChat('persona-p')
assert.equal(chat.persona_id, 'persona-p')
assert.equal(chat.context_key, `chat-${chat.id}`)
assert.equal(chat.title, null)
assert.equal(chat.archived_at, null)
assert.notEqual(createUnsentChat('persona-p').context_key, chat.context_key)

// items.id=1079: the chat shown is kept while it is this Persona's.
assert.equal(chatForPersona(chat, 'persona-p'), chat)
// After sign-in, or after a Persona change, it is an ordinary chat.
for (const before of [null, chat]) {
  const next = chatForPersona(before, 'persona-q')
  assert.equal(next?.persona_id, 'persona-q')
  assert.ok(next?.context_key.startsWith('chat-'))
}
assert.equal(chatForPersona(null, null), null)
assert.equal(chatForPersona(chat, null), null)

// The pane takes its chat from here and has no other key: no unnamed chat, and
// no reset when the pane is opened from its bar.
const pane = readFileSync(new URL('./CloudChatAccessPane.tsx', import.meta.url), 'utf8')
assert.ok(pane.includes('chatForPersona(activeChat, personaId)'))
assert.ok(!pane.includes('`tier3-access-'))
assert.equal(pane.match(/createUnsentChat\(/g)?.length, 2, 'a Persona pick and the New chat button')

console.log('unsentChat.test.ts: all assertions passed')
