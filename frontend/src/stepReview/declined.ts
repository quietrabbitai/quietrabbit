// The user refused a run's outbound review and the backend cancelled the run
// (items.id=1068 U3). cancel_run emits no event, so the dialog says it here for the
// chat that shows the run.
type Listener = (runId: string) => void

const listeners = new Set<Listener>()

export function onReviewDeclined(listener: Listener): () => void {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

export function reviewDeclined(runId: string): void {
  for (const listener of listeners) listener(runId)
}
