// The progress trail of the Focus screen (items.id=902, design D3 and decisions.id=946
// point 3). No React: trail.test.ts covers it.
//
// A trail of finished phases, what is being done now and, only where it is
// certain, what comes next. NEVER "Step N of M": RunStatusPayload.total_steps
// counts every row of the definition, and a guarded Focus passes rows over
// (skipped_steps is for diagnostics only). The payload says nothing about the next
// row, so `next` stays null until a payload field makes it certain.

/** The fields of a run-status-update the trail reads. */
export interface TrailEvent {
  focus_run_id: string
  status: string
  step_display_name: string | null
}

export interface Trail {
  /** Phase names already finished, oldest first, each once. */
  finished: string[]
  /** What the run is doing now, or null between phases and once it ended. */
  now: string | null
  /** What comes next, only when certain. Always null with today's payload. */
  next: string | null
}

export const EMPTY_TRAIL: Trail = { finished: [], now: null, next: null }

/** Fold one event into the trail of `runId`. Events of another run are ignored,
 *  so a late event of an earlier run cannot move this one's trail. */
export function foldTrail(trail: Trail, event: TrailEvent, runId: string): Trail {
  if (event.focus_run_id !== runId) return trail
  const name = event.step_display_name
  const finish = (t: Trail): string[] =>
    t.now !== null && !t.finished.includes(t.now) ? [...t.finished, t.now] : t.finished
  if (event.status !== 'running') {
    // Waiting keeps "now" (the run stopped in that phase); an end finishes it only
    // when it completed.
    if (event.status === 'complete') return { finished: finish(trail), now: null, next: null }
    if (event.status === 'failed' || event.status === 'cancelled') {
      return { finished: trail.finished, now: null, next: null }
    }
    return { ...trail, next: null }
  }
  if (name === null || name === trail.now) return { ...trail, next: null }
  return { finished: finish(trail), now: name, next: null }
}
