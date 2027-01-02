// items.id=584: client-side placeholders for a not-yet-persisted chat, and which
// chat the pane shows. Extracted out of
// CloudChatAccessPane.tsx so they can be tested React-free on Node's built-in
// TypeScript support (same precedent as keepActiveChatForPersona.ts).

// '../bindings.ts' with the extension: see frictionGateDetail.ts on TS2835.
import type { ChatInfo } from '../bindings.ts'
import { PLAIN_CHAT_FOCUS_ID } from '../chat/plainChat.ts'
import { keepActiveChatForPersona } from './keepActiveChatForPersona.ts'

/** items.id=546: a fresh "chat-{uuid}" context_key held locally. No `chats`
 *  row exists until the first send under that key (chat_store::
 *  ensure_chat_and_bump_activity). items.id=902: in `focusId`, as the row will
 *  say it: null for the plain chat. */
export function createUnsentChat(personaId: string, focusId: string = PLAIN_CHAT_FOCUS_ID): ChatInfo {
  const id = crypto.randomUUID()
  const now = new Date().toISOString()
  return {
    id,
    persona_id: personaId,
    context_key: `chat-${id}`,
    title: null,
    archived_at: null,
    created_at: now,
    last_message_at: now,
    kind: 'qr',
    provider_id: null,
    model_id: null,
    focus_id: focusId === PLAIN_CHAT_FOCUS_ID ? null : focusId,
  }
}

/** items.id=1079: the chat the pane shows for this Persona. Every one is an
 *  ordinary chat that History lists once it has a reply, including the one
 *  shown after sign-in. The chat already shown is kept while it is this
 *  Persona's, also across leaving for the Board or the Library, so that the
 *  bar and the opened pane show the same chat. A new one starts on the "New
 *  chat" button or a Persona change. */
export function chatForPersona(activeChat: ChatInfo | null, personaId: string | null): ChatInfo | null {
  const kept = keepActiveChatForPersona(activeChat, personaId)
  return kept ?? (personaId === null ? null : createUnsentChat(personaId))
}
