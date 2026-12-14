// The Cloud Chat pair after a pane finished opening (handoff 4 task 16, code
// review FE-5). No React; covered by afterPaneOpen.test.ts.
//
// Opening a provider's pane is an async Rust command. If the person chose
// something else while it was opening (another provider, or back to Chat),
// the late result must not take the focus back: the pane is open, so it is
// recorded as open, but which side is in front and which provider is active
// stay as the later choice left them.

import type { DominancePairState } from './navShellConfig.ts'

export function afterOpen(
  prev: DominancePairState,
  providerId: string,
  laterChoiceMade: boolean,
): DominancePairState {
  const openProviderIds = prev.openProviderIds.includes(providerId)
    ? prev.openProviderIds
    : [...prev.openProviderIds, providerId]
  if (laterChoiceMade) return { ...prev, openProviderIds }
  return { ...prev, dominant: 'cloudChat', openProviderIds, activeProviderId: providerId }
}
