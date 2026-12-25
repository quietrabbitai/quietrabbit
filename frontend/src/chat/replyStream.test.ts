// items.id=1080: run with `node --experimental-strip-types`.

import assert from 'node:assert/strict'
import fs from 'node:fs'
import {
  applyDelta,
  applySnapshot,
  atEnd,
  canStop,
  emptyBuffer,
  hearReply,
  replyNews,
  type MessageDeltaPayload,
  type ReplyBuffer,
} from './replyStream.ts'

const say = (seq: number, event: MessageDeltaPayload['event']): MessageDeltaPayload => ({
  focus_run_id: 'r',
  action_id: 'a',
  seq,
  event,
})
const piece = (seq: number, text: string) => say(seq, { type: 'delta', text })
const start = say(0, { type: 'start' })
const all = (from: ReplyBuffer, ...events: MessageDeltaPayload[]) => events.reduce(applyDelta, from)

// Pieces join in their own order, and a repeat adds nothing.
{
  const b = all(emptyBuffer, start, piece(1, 'lo'), piece(0, 'Hel'), piece(0, 'Hel'), piece(2, '!'))
  assert.equal(b.text, 'Hello!')
  assert.equal(b.nextSeq, 3)
  assert.equal(b.waiting.size, 0)
}

// A second start is the reply asked for again.
assert.equal(all(emptyBuffer, start, piece(0, 'old'), start, piece(0, 'new')).text, 'new')

// Opened part way: nothing is shown until the beginning is known.
{
  const late = all(emptyBuffer, piece(2, 'c'), piece(3, 'd'))
  assert.equal(late.text, null)
  assert.equal(canStop(late), false)
  assert.equal(applySnapshot(late, { text: 'ab', next_seq: 2 }).text, 'abcd')
  // A snapshot that already holds the first waiting piece does not repeat it.
  assert.equal(applySnapshot(late, { text: 'abc', next_seq: 3 }).text, 'abcd')
  // An older snapshot never takes words away.
  const ahead = all(emptyBuffer, start, piece(0, 'a'), piece(1, 'b'))
  assert.equal(applySnapshot(ahead, { text: 'a', next_seq: 1 }).text, 'ab')
}

// Stop applies from the start to the end, and each change is told once.
{
  assert.equal(canStop(null), false)
  assert.equal(replyNews(null), null)
  const writing = all(emptyBuffer, start)
  assert.equal(canStop(writing), true)
  assert.equal(replyNews(writing), 'writing')
  for (const [outcome, news] of [
    ['complete', 'ready'],
    ['cancelled', 'stopped'],
    ['failed', 'didNotFinish'],
  ] as const) {
    const done = all(writing, say(0, { type: 'end', outcome }))
    assert.equal(canStop(done), false)
    assert.equal(replyNews(done), news)
  }
}

// The end is followed only by a reader who is at it.
assert.equal(atEnd({ scrollTop: 600, scrollHeight: 1000, clientHeight: 400 }), true)
assert.equal(atEnd({ scrollTop: 596, scrollHeight: 1000, clientHeight: 400 }), true)
assert.equal(atEnd({ scrollTop: 595, scrollHeight: 1000, clientHeight: 400 }), false)

// Reply words are never logged, stored or put on the clipboard.
const read = (file: string) => fs.readFileSync(new URL(file, import.meta.url), 'utf8')
for (const file of ['./replyStream.ts', './useReplyStream.ts']) {
  assert.ok(!/console\.|localStorage|sessionStorage|indexedDB|clipboard/.test(read(file)), file)
}

// Words for a run that is not shown: kept until it ends, then dropped. Before
// sendMessage answers no run is shown, and the words must still be there.
{
  const buffers = new Map<string, ReplyBuffer>()
  const end = say(2, { type: 'end', outcome: 'complete' })
  for (const event of [start, piece(0, 'Hel')]) hearReply(buffers, event, null)
  assert.equal(buffers.get('r')?.text, 'Hel')
  hearReply(buffers, end, 'r')
  assert.equal(buffers.get('r')?.ended, 'complete')
  // Left, then more events: they add the run again, and its end removes it.
  buffers.delete('r')
  hearReply(buffers, piece(1, 'lo'), 'other')
  assert.equal(buffers.size, 1)
  hearReply(buffers, end, 'other')
  assert.equal(buffers.size, 0)
  // An end with no run shown is dropped too: the saved row covers it.
  hearReply(buffers, end, null)
  assert.equal(buffers.size, 0)
}

// The pane: Stop, the one announcement, and the follow flag.
const pane = read('./ChatPane.tsx')
assert.match(pane, /commands\.cancelChatStream\(/)
assert.match(pane, /<output className="chat-pane__sr-only">\{replyAnnouncement\}<\/output>/)
const hook = read('./useReplyStream.ts')
assert.match(hook, /hearReply\(buffers\.current, payload, shown\.current\)/)
assert.match(hook, /shown\.current = activeRunId\n/)

// A layout effect: no scroll event can fall between the new words and the follow.
assert.match(
  pane,
  /useLayoutEffect\(\(\) => \{\n {4}if \(collapsed\) return\n {4}const el = transcriptRef\.current\n {4}if \(!el\) return\n {4}if \(followEndRef\.current\) el\.scrollTop = el\.scrollHeight\n {2}\}, \[collapsed, messages, shownContent\]\)/,
)
assert.match(pane, /status === 'paused'/)

console.log('replyStream.test.ts: all assertions passed')
