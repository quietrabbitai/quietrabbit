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
