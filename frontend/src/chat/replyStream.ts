// items.id=1080: the pure rules of a reply shown as it is written, tested on
// Node's built-in TypeScript support (same precedent as lateReplyRecovery.ts).
//
// The words are reply text: display only. Nothing here logs or stores them.

/** The payload of the "message-delta" event (chat_stream/mod.rs). Hand-declared:
 *  the event is not reachable from a command, so bindings.ts does not have it. */
export interface MessageDeltaPayload {
  focus_run_id: string
  action_id: string
  seq: number
  event:
    | { type: 'start' }
    | { type: 'delta'; text: string }
    | { type: 'end'; outcome: ReplyEnd }
}

export type ReplyEnd = 'complete' | 'failed' | 'cancelled'

export interface ReplyBuffer {
  /** The words in order so far. null until a "start" or a snapshot says where
   *  they begin: a pane that opened part way has pieces but no beginning yet. */
  text: string | null
  /** The number of the next piece `text` lacks. */
  nextSeq: number
  /** Pieces that arrived ahead of their turn. */
  waiting: ReadonlyMap<number, string>
  ended: ReplyEnd | null
}

export const emptyBuffer: ReplyBuffer = { text: null, nextSeq: 0, waiting: new Map(), ended: null }

function drain(buffer: ReplyBuffer): ReplyBuffer {
  let { text, nextSeq } = buffer
  if (text === null) return buffer
  const waiting = new Map(buffer.waiting)
  for (let piece = waiting.get(nextSeq); piece !== undefined; piece = waiting.get(nextSeq)) {
    text += piece
    waiting.delete(nextSeq)
    nextSeq += 1
  }
  for (const seq of waiting.keys()) if (seq < nextSeq) waiting.delete(seq)
  return { ...buffer, text, nextSeq, waiting }
}

export function applyDelta(buffer: ReplyBuffer, payload: MessageDeltaPayload): ReplyBuffer {
  const { event, seq } = payload
  // A second start is the same reply asked for again: the words begin anew.
  if (event.type === 'start') return { ...emptyBuffer, text: '' }
  if (event.type === 'end') return { ...buffer, ended: event.outcome }
  return drain({ ...buffer, waiting: new Map(buffer.waiting).set(seq, event.text) })
}

/** One event into the buffers, by run id. A run that ends while it is not the
 *  one shown is dropped, so its words are not kept for the life of the pane: the
 *  row was saved before "end", so a pane that shows it later reads it there. */
export function hearReply(
  buffers: Map<string, ReplyBuffer>,
  payload: MessageDeltaPayload,
  activeRunId: string | null,
): void {
  const runId = payload.focus_run_id
  if (payload.event.type === 'end' && runId !== activeRunId) buffers.delete(runId)
  else buffers.set(runId, applyDelta(buffers.get(runId) ?? emptyBuffer, payload))
}

/** get_reply_stream's answer: the words so far and the next piece's number. */
export function applySnapshot(
  buffer: ReplyBuffer,
  snapshot: { text: string; next_seq: number },
): ReplyBuffer {
  if (buffer.text !== null && buffer.nextSeq > snapshot.next_seq) return buffer
  return drain({ ...buffer, text: snapshot.text, nextSeq: snapshot.next_seq })
}

/** Whether a reply is being written that the user can stop. */
export function canStop(buffer: ReplyBuffer | null): boolean {
  return buffer !== null && buffer.text !== null && buffer.ended === null
}

export type ReplyNews = 'writing' | 'ready' | 'stopped' | 'didNotFinish'

/** What a screen reader is told about the reply, once per change. */
export function replyNews(buffer: ReplyBuffer | null): ReplyNews | null {
  if (buffer === null) return null
  if (buffer.ended === 'complete') return 'ready'
  if (buffer.ended === 'cancelled') return 'stopped'
  if (buffer.ended === 'failed') return 'didNotFinish'
  return buffer.text === null ? null : 'writing'
}

/** How far from the bottom still counts as reading the end, in pixels. */
export const END_SLACK = 4

/** Whether the transcript shows its end, so new words should be followed. */
export function atEnd(box: { scrollTop: number; scrollHeight: number; clientHeight: number }): boolean {
  return box.scrollHeight - box.scrollTop - box.clientHeight <= END_SLACK
}
