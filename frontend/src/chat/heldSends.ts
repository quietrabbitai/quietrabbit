// items.id=1088: the message box, and a refused message on its way back to it.
// A refused message goes ABOVE what the box holds, and only while the Persona it
// was sent from is shown. Pure, so it runs under node type stripping. Memory only.

export interface Composer {
  draft: string
  /** The Persona the box is shown for. */
  persona: string
  /** Refused texts waiting for their Persona, by Persona id. */
  held: Readonly<Record<string, string>>
  /** The refused text now at the top of the box. `away`: its chat had been left. */
  placed: { persona: string; text: string; away: boolean } | null
}

export function composer(persona: string): Composer {
  return { draft: '', persona, held: {}, placed: null }
}

export function typed(c: Composer, draft: string): Composer {
  return { ...c, draft }
}

const startsWithBlock = (draft: string, text: string): boolean =>
  draft === text || draft.startsWith(`${text}\n`)

const above = (text: string, below: string): string => (below === '' ? text : `${text}\n${below}`)

function place(c: Composer, text: string, away: boolean): Composer {
  // Still in the box (it was never cleared): nothing to add, but it is marked so
  // that it stays with its Persona.
  const draft = c.draft.trim() === text ? text : c.draft
  if (startsWithBlock(draft, text)) return { ...c, draft, placed: { persona: c.persona, text, away } }
  const earlier = c.placed && startsWithBlock(c.draft, c.placed.text) ? c.placed.text : null
  return {
    ...c,
    draft: above(text, c.draft),
    placed: { persona: c.persona, text: earlier === null ? text : above(text, earlier), away },
  }
}

/** `text`, sent from `from`, was refused. `away`: the person had left that chat. */
export function refused(c: Composer, from: string, text: string, away: boolean): Composer {
  if (from === c.persona) return place(c, text, away)
  const waiting = c.held[from]
  return { ...c, held: { ...c.held, [from]: waiting ? above(text, waiting) : text } }
}

/** The box is shown for `persona`. A refused text of the Persona left, still
 *  unedited, goes back to waiting; this Persona's waiting text comes in. */
export function shownAs(c: Composer, persona: string): Composer {
  if (persona === c.persona) return c
  let { draft, held, placed } = c
  if (placed && startsWithBlock(draft, placed.text)) {
    draft = draft.slice(placed.text.length + 1)
    held = { ...held, [placed.persona]: placed.text }
  }
  placed = null
  const next: Composer = { draft, persona, held, placed }
  const waiting = held[persona]
  if (waiting === undefined) return next
  const rest = { ...held }
  delete rest[persona]
  return place({ ...next, held: rest }, waiting, true)
}

/** `text` is being sent: it leaves the box, and what else is there stays. */
export function takeForSend(c: Composer, text: string): Composer {
  let draft = c.draft
  if (draft.trim() === text) draft = ''
  else if (draft.startsWith(`${text}\n`)) draft = draft.slice(text.length + 1)
  // Whatever of a refused message stays in the box stays marked as its Persona's.
  let placed = c.placed
  if (placed && draft !== c.draft) {
    placed =
      draft !== '' && placed.text.startsWith(`${text}\n`)
        ? { ...placed, text: placed.text.slice(text.length + 1) }
        : null
  }
  return { ...c, draft, placed }
}

/** Whether to say that a message sent from a chat since left is back in the box. */
export function awayNotice(c: Composer): boolean {
  return c.placed !== null && c.placed.away && startsWithBlock(c.draft, c.placed.text)
}

/** commands/crisis_refusal.rs puts this between a refusal and the crisis
 *  resources (a Rust test pins that the two are equal). */
const CRISIS_BLOCK_MARK = '\u001ecrisis\u001e'

/** items.id=1105 (decisions.id=607): any refused send can carry the crisis
 *  resources after its error. `code` is the error as it would have come alone,
 *  newlines of its own included. The words of the block are the backend's and
 *  are shown as they come. */
export function splitRefusal(error: string): { code: string; crisis: string | null } {
  const at = error.lastIndexOf(CRISIS_BLOCK_MARK)
  if (at < 0) return { code: error, crisis: null }
  return { code: error.slice(0, at), crisis: error.slice(at + CRISIS_BLOCK_MARK.length) }
}

/** items.id=823 IPC-7 (task 200 F3): a send that was refused AFTER its turn was
 *  saved (`turn_saved_no_reply`). The turn is in the chat, so it does not go back
 *  to the box, where a second press of Send would store it twice. */
export function savedAnyway(error: string): boolean {
  return error === 'turn_saved_no_reply'
}
