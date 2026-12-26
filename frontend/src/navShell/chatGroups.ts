// items.id=1098: search results by chat. Pure, so it is tested with node
// (chatGroups.test.ts).

export interface ChatGroup<H extends { chat: { id: string } }> {
  readonly chat: H['chat']
  readonly hits: H[]
}

/** Chats in the order of their best hit; inside a chat, the search's order.
 *  By chat id: two chats with one title are two chats. */
export function groupByChat<H extends { chat: { id: string } }>(
  hits: ReadonlyArray<H>,
): ChatGroup<H>[] {
  const groups = new Map<string, ChatGroup<H>>()
  for (const hit of hits) {
    const group = groups.get(hit.chat.id)
    if (group) group.hits.push(hit)
    else groups.set(hit.chat.id, { chat: hit.chat, hits: [hit] })
  }
  return [...groups.values()]
}
