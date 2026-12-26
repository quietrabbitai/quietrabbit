// items.id=1098: what the search download part of Chat History shows. Pure, so
// it is tested with node (searchDownloadView.test.ts).

import type { SearchModelStatus } from '../bindings.ts'

export type DownloadView =
  | 'none'
  | 'offer'
  | 'link'
  | 'details'
  | 'downloading'
  | 'failed'
  | 'remove'

export interface DownloadFacts {
  readonly status: SearchModelStatus | null
  /** The user is searching, so results are shown above. */
  readonly searching: boolean
  /** The user opened the name, maker, size and terms. */
  readonly details: boolean
  /** A download the user did not cancel ended without the model. */
  readonly failed: boolean
}

export function downloadView({ status, searching, details, failed }: DownloadFacts): DownloadView {
  if (status === null || status.state === 'unavailable') return 'none'
  if (status.state === 'downloading') return 'downloading'
  if (status.state === 'installed') return searching ? 'none' : 'remove'
  if (details) return 'details'
  if (failed) return 'failed'
  if (status.offer_hidden) return 'link'
  return searching ? 'offer' : 'none'
}

/** The weights are one file of about 620 MB. Ollama reports each file on its
 *  own, so the small ones (licence, settings) must not move the number. */
const WEIGHTS_AT_LEAST = 100_000_000

export function downloadPercent(
  previous: number,
  current: number | null,
  total: number | null,
): number {
  if (current === null || total === null || total < WEIGHTS_AT_LEAST) return previous
  return Math.max(previous, Math.min(100, Math.floor((current * 100) / total)))
}
