// Saved provider keys (K-1, handoff 4 task 10): the pure part of the settings
// control that removes a saved provider API key. Kept apart from the component
// so it can be tested without a DOM.

import type { SavedProviderKey } from '../bindings.ts'

export type RemoveResult = { status: 'ok'; data: boolean } | { status: 'error'; error: string }

/** Which message to show after a remove attempt, and the list to show next. */
export function afterRemove(
  keys: SavedProviderKey[],
  providerId: string,
  result: RemoveResult,
): { keys: SavedProviderKey[]; message: 'removed' | 'alreadyGone' | 'failed' } {
  if (result.status === 'error') return { keys, message: 'failed' }
  const rest = keys.filter((k) => k.provider_id !== providerId)
  return { keys: rest, message: result.data ? 'removed' : 'alreadyGone' }
}
