// items.id=1098: node --experimental-strip-types src/chat/openAtMessage.test.ts
import assert from 'node:assert/strict'
import { openAtMessageStore, requestToServe } from './openAtMessage.ts'

const store = openAtMessageStore()
let told = 0
const stop = store.subscribe(() => told++)

store.request('chat-1', 'm2')
const first = store.current()!
assert.equal(told, 1)
// Another chat's messages, or a list still loading, leave the request waiting.
assert.equal(requestToServe(first, 'chat-2', [{ id: 'm2' }]), null)
assert.equal(requestToServe(first, 'chat-1', [{ id: 'm1' }]), null)
assert.equal(requestToServe(first, 'chat-1', [{ id: 'm1' }, { id: 'm2' }]), first)

// A later request wins, and serving the earlier one does not drop it.
store.request('chat-1', 'm3')
store.done(first)
assert.equal(store.current()?.messageId, 'm3')
store.done(store.current()!)
assert.equal(store.current(), null)

// Opening a chat from the list asks for no message.
store.request('chat-1', 'm2')
store.request('chat-1', null)
assert.equal(store.current(), null)

stop()
told = 0
store.request('chat-1', 'm1')
assert.equal(told, 0)
console.log('openAtMessage.test.ts: ok')
