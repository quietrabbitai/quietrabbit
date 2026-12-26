// items.id=908: reading a draft check message and a draft's version note. The
// sentences are written by code on the Rust side (conductor/fact_check_chat.rs);
// this only takes them apart so each detail gets its own buttons.
import type { CheckAnswer, MessageInfo } from '../bindings.ts'

export type CheckItem = {
  said: string
  yours: string | null
  state: 'open' | 'kept' | 'changed'
  to?: string | null
}

export type CheckRecord = {
  items: CheckItem[]
  missing: string[]
  state: 'open' | 'answered' | 'superseded'
}

/** Above this many details the message offers one rewrite (MOST_ASKED). */
export const MOST_ASKED = 5

function parse(json: string | null): Record<string, unknown> | null {
  if (!json) return null
  try {
    const value: unknown = JSON.parse(json)
    return typeof value === 'object' && value !== null ? (value as Record<string, unknown>) : null
  } catch {
    return null
  }
}

export function checkRecord(m: MessageInfo): CheckRecord | null {
  if (m.kind !== 'fact_check') return null
  const value = parse(m.check_json)
  if (!value || !Array.isArray(value.items) || !Array.isArray(value.missing)) return null
  return value as unknown as CheckRecord
}

/** The message's lines: what stands above the details, one line a detail, and the
 *  line about missing facts. Null when they do not line up with the record. */
export function checkLines(content: string, record: CheckRecord) {
  const lines = content.split('\n')
  const tail = record.missing.length > 0 ? 1 : 0
  const items = record.items.length > MOST_ASKED ? 0 : record.items.length
  const lead = lines.length - items - tail
  if (lead < 0) return null
  return {
    lead: lines.slice(0, lead),
    items: lines.slice(lead, lead + items),
    missing: lines.slice(lead + items),
  }
}

/** Whether a typed message may be an answer: the chat's last message is a check
 *  that is still open. The backend decides whether it is one. */
export function awaitsTypedAnswer(messages: MessageInfo[]): boolean {
  const last = messages[messages.length - 1]
  if (!last) return false
  const record = checkRecord(last)
  return record !== null && record.state === 'open' && record.items.length <= MOST_ASKED
}

/** The answers to send, once every open detail has one. */
export function readyAnswers(
  record: CheckRecord,
  chosen: Record<number, CheckAnswer | undefined>,
): CheckAnswer[] | null {
  const answers: CheckAnswer[] = []
  for (const [index, item] of record.items.entries()) {
    if (item.state !== 'open') continue
    const answer = chosen[index]
    if (!answer || (answer.choice === 'value' && !answer.value?.trim())) return null
    answers.push(answer)
  }
  return answers.length > 0 ? answers : null
}

export type VersionNote = { version: number; changed: string[] }

export function versionNote(m: MessageInfo): VersionNote | null {
  if (m.kind !== 'text') return null
  const value = parse(m.check_json)
  if (!value || typeof value.version !== 'number' || !Array.isArray(value.changed)) return null
  return { version: value.version, changed: value.changed as string[] }
}
