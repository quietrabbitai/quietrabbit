// items.id=939: the pure, React-free rules of the web search card and the chat
// box's Enter key, tested on Node's built-in TypeScript support.
//
// The card never holds an address and never sends a search text to be opened:
// it answers with the offer's id and a button (commands/web_search.rs).
//
// CHAT-BRAND REVIEW: all copy under navShell.webSearch.* is placeholder wording.

export type T = (key: string, params?: Record<string, unknown>) => string

/** The sentence of an error code from the web search commands. Another code
 *  (a session or persona error) passes through for the shared error text. */
export function webSearchErrorText(t: T, code: string): string {
  switch (code) {
    case 'web_search_not_waiting':
      return t('navShell.webSearch.errorNotWaiting')
    case 'web_search_local_only':
      return t('navShell.webSearch.localOnly')
    case 'web_search_setting_unreadable':
      return t('navShell.webSearch.settingUnreadable')
    case 'web_search_record_failed':
      return t('navShell.webSearch.errorRecordFailed')
    case 'web_search_too_long':
      return t('navShell.webSearch.errorTooLong')
    case 'web_search_empty':
      return t('navShell.webSearch.errorEmpty')
    default:
      return code
  }
}

/** A refused edit leaves the offer as it was; any other refusal ends it. */
export function offerSurvives(code: string): boolean {
  return code === 'web_search_empty' || code === 'web_search_too_long'
}

/** items.id=696 (task 227 (b)): what the card keeps of the search the person
 *  edited when a refusal ends the offer: the edited text itself, so that it is
 *  not lost with the card. Nothing can be sent from it, because the offer is
 *  gone. A refusal that leaves the offer keeps the edit box as it was (null
 *  here), and nothing is kept of a search that was not edited. */
export function editKeptAfterRefusal(code: string, edited: string | null): string | null {
  if (offerSurvives(code) || edited === null || edited.trim() === '') return null
  return edited
}

/** Whether a card kind offers a search to send (the other kinds are notices). */
export function offersSearch(kind: string): boolean {
  return kind === 'plain' || kind === 'sensitive'
}

/** items.id=696 follow-up: what the card keeps of an accepted edit when the
 *  edit's answer is a notice that offers nothing (local only, the setting
 *  unreadable, or the check
 *  not ready or failed): the edited text, as after a refusal. An offer shows
 *  the edited search itself, so nothing is kept beside it. */
export function editKeptWithCard(kind: string, edited: string): string | null {
  if (offersSearch(kind) || edited.trim() === '') return null
  return edited
}

/** Enter sends, Shift+Enter is a new line. An Enter that only confirms an input
 *  method's composition does neither. */
export function enterSends(e: { key: string; shiftKey: boolean; isComposing: boolean }): boolean {
  return e.key === 'Enter' && !e.shiftKey && !e.isComposing
}

/** The chat box's height in lines: it grows with the text, to six. */
export function inputRows(draft: string): number {
  return Math.min(6, draft.split('\n').length)
}

/** The payload of the "web-search-card" event: which chat, and no search text. */
export interface CardEvent {
  persona_id: string
  context_key: string
}

/** Whether a card event is about this chat. */
export function isThisChat(
  event: CardEvent,
  personaId: string,
  contextKey: string,
): boolean {
  return event.persona_id === personaId && event.context_key === contextKey
}

/** How far from its end, in pixels, a transcript still counts as at its end
 *  (scroll positions are fractional when the page is zoomed). */
const END_SLACK = 4

/** Whether a transcript that just changed height goes back to its end: only when
 *  it got shorter (the search card appeared or grew under it) and showed its end
 *  at the old height. A user who had scrolled up is not moved. */
export function keepsEnd(
  now: { scrollTop: number; scrollHeight: number; clientHeight: number },
  previousHeight: number,
): boolean {
  return (
    now.clientHeight < previousHeight &&
    now.scrollHeight - now.scrollTop - previousHeight <= END_SLACK
  )
}
