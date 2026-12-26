// items.id=1090: what a failed search says. Pure, so it is tested with node
// (chatSearchAlert.test.ts).

/** `fileDamaged`: this Persona's chats file is damaged, which the damage banner
 *  and the line under the search box already say. The search then adds no
 *  alert about it. Any other error is still said. */
export function searchAlert(error: string, fileDamaged: boolean): 'none' | 'failed' | 'shared' {
  if (error !== 'chat_search_failed') return 'shared'
  return fileDamaged ? 'none' : 'failed'
}
