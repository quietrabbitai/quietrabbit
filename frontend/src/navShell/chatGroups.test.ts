// items.id=1098: node --experimental-strip-types src/navShell/chatGroups.test.ts
import assert from 'node:assert/strict'
import { groupByChat } from './chatGroups.ts'

const hit = (message_id: string, id: string, title: string | null = id) => ({
  message_id,
  chat: { id, title },
})
const shape = (hits: ReturnType<typeof hit>[]) =>
  groupByChat(hits).map((g) => [g.chat.id, g.hits.map((h) => h.message_id)])

assert.deepEqual(shape([]), [])
// Chats in the order of their best hit, messages in the order the search gave,
// no chat twice.
assert.deepEqual(shape([hit('1', 'b'), hit('2', 'a'), hit('3', 'b'), hit('4', 'c'), hit('5', 'a')]), [
  ['b', ['1', '3']],
  ['a', ['2', '5']],
  ['c', ['4']],
])
// A chat with many hits keeps them all.
const many = Array.from({ length: 30 }, (_, i) => hit(String(i), i % 10 === 9 ? 'other' : 'long'))
const groups = groupByChat(many)
assert.deepEqual(
  groups.map((g) => g.hits.length),
  [27, 3],
)
assert.deepEqual(
  groups.flatMap((g) => g.hits.map((h) => h.message_id)).sort(),
  many.map((h) => h.message_id).sort(),
)
// Two chats with one title, or none, are two chats.
assert.equal(shape([hit('1', 'a', 'Garden'), hit('2', 'b', 'Garden')]).length, 2)
assert.equal(shape([hit('1', 'a', null), hit('2', 'b', null)]).length, 2)
assert.equal(groupByChat([hit('1', 'a', null)])[0].chat.title, null)
console.log('chatGroups.test.ts: ok')
