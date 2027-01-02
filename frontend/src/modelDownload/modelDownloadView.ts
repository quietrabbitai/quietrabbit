// items.id=1105: what a download of an optional model shows. Pure, so it is
// tested with node (modelDownloadView.test.ts). Shared: the chat card uses it
// now, onboarding can use it as it is (items.id=580).

import type { OptionalModelStatus } from '../bindings.ts'

export type ModelDownloadView =
  | 'none'
  | 'offer'
  | 'no_space'
  | 'downloading'
  | 'failed'
  | 'installed'
  | 'turned_off'

/** A model this computer can run and does not have ready. A running download
 *  always shows, whoever started it. */
export function modelDownloadView(
  status: OptionalModelStatus | null,
  failed: boolean,
): ModelDownloadView {
  if (status === null) return 'none'
  if (status.state === 'downloading') return 'downloading'
  if (status.state === 'installed') return 'installed'
  if (!status.suits_computer) return 'none'
  if (status.state === 'turned_off') return 'turned_off'
  if (status.enough_space === false) return 'no_space'
  return failed ? 'failed' : 'offer'
}

/** The chat card. Below the computer's spec there is none. "Ready" shows only
 *  after the card saw the model on its way. */
export function cardView(
  status: OptionalModelStatus | null,
  failed: boolean,
  watched: boolean,
): ModelDownloadView {
  if (status === null || !status.suits_computer) return 'none'
  const view = modelDownloadView(status, failed)
  if (view === 'installed') return watched ? view : 'none'
  return view
}

/** "8 GB": the size as a person reads it. */
export function gigabytes(megabytes: number): string {
  return String(Math.round(megabytes / 100) / 10)
}
