// Plain-assertion test for focusChat.ts (items.id=902).
//
//   node --experimental-strip-types src/focusScreen/focusChat.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { createUnsentChat } from '../navShell/unsentChat.ts'
import { focusOfChat } from './focusChat.ts'

const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8')

// --- the chat's Focus: no chat, a plain chat, a chat of a Focus ---
assert.equal(focusOfChat(null), 'quiet-rabbit-chat')
assert.equal(focusOfChat(createUnsentChat('p')), 'quiet-rabbit-chat')
assert.equal(createUnsentChat('p').focus_id, null)
assert.equal(focusOfChat(createUnsentChat('p', 'writing-assistant')), 'writing-assistant')

// --- the host: the chat's own Focus reaches the chat, which is never hidden or
// remounted: it holds crisis resources, a review window or a refused text ---
const pane = read('../navShell/CloudChatAccessPane.tsx')
assert.ok(pane.includes('focusId={focusOfChat(shownChat)}'))
assert.ok(!/<ChatPane[^>]*\b(key|hidden)=/.test(pane))

console.log('focusChat.test.ts: all assertions passed')
