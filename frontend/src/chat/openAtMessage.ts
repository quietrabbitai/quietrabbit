// items.id=1098: "open this chat at this message". Search results ask; the
// chat pane, once it shows that chat and holds that message, scrolls to it and
// takes the request. It holds ids only, never message text.

export interface MessageRequest {
  readonly contextKey: string
  readonly messageId: string
}

export interface OpenAtMessage {
  /** Replaces any earlier request. A request with no message clears it. */
  request(contextKey: string, messageId: string | null): void
  current(): MessageRequest | null
  /** The request was served. */
  done(served: MessageRequest): void
  subscribe(listener: () => void): () => void
}

export function openAtMessageStore(): OpenAtMessage {
  let pending: MessageRequest | null = null
  const listeners = new Set<() => void>()
  const set = (next: MessageRequest | null) => {
    pending = next
    listeners.forEach((listener) => listener())
  }
  return {
    request(contextKey, messageId) {
      set(messageId === null ? null : { contextKey, messageId })
    },
    current: () => pending,
    done(served) {
      if (pending === served) set(null)
    },
    subscribe(listener) {
      listeners.add(listener)
      return () => listeners.delete(listener)
    },
  }
}

export const openAtMessage = openAtMessageStore()

/** The request, if it is for this chat and the chat holds the message. */
export function requestToServe(
  pending: MessageRequest | null,
  contextKey: string,
  messages: ReadonlyArray<{ id: string }>,
): MessageRequest | null {
  if (!pending || pending.contextKey !== contextKey) return null
  return messages.some((m) => m.id === pending.messageId) ? pending : null
}
