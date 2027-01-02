// items.id=902: which Focus a chat belongs to. Pure, so a node test covers it
// (focusChat.test.ts).
import type { ChatInfo } from '../bindings.ts'
import { PLAIN_CHAT_FOCUS_ID } from '../chat/plainChat.ts'

/** chats.focus_id: null is the plain chat. */
export function focusOfChat(chat: Pick<ChatInfo, 'focus_id'> | null): string {
  return chat?.focus_id ?? PLAIN_CHAT_FOCUS_ID
}
