// The copy-time review's state machine (items.id=416, 501; shared by every
// screen that copies saved text, items.id=498). Plain TypeScript with its
// effects passed in, so the node test drives it directly; useCopyReview.ts is
// the React side.
import type { AutoResolved, CopySpan } from '../chat/copyDecisions.ts'
import { COPY_REVIEW_RUN_ID_PREFIX, resolveCopyText } from '../chat/copyDecisions.ts'
import type { ElementDecision } from '../cloudChatAccess/consentDecisions.ts'

// items.id=416 (decisions.id=766): speed-conditional copy-review UX
// constants. EMPIRICALLY MEASURED 2026-09-04 against this app's real
// installed webkit2gtk-4.1 2.52.6: navigator.clipboard.writeText() after a
// real click gesture passed through 4900ms and failed (NotAllowedError) at
// 5000ms.
/** Below this, no "Scanning..." indicator shows at all. */
export const COPY_REVIEW_REVEAL_THRESHOLD_MS = 175
/** Once "Scanning..." is shown, it stays up at least this long before
 *  flipping to the outcome. */
export const COPY_REVIEW_MIN_HOLD_MS = 650
/** How long a resolved outcome stays visible before clearing back to idle. */
export const COPY_REVIEW_DISPLAY_HOLD_MS = 2500
/** The same for an outcome that is a sentence about removed details. */
export const COPY_REVIEW_NOTICE_HOLD_MS = 6000
/** The clipboard needs a recent click: a write this long after the gesture is
 *  refused. With a safety margin below the measured ~4900ms. */
export const COPY_REVIEW_TRANSIENT_ACTIVATION_CAP_MS = 4000

/** Where a copy review started: the native copy event (Ctrl+C / right-click)
 *  or a button. */
export type CopySource = 'native' | 'button'

/** What happens when the review outlasts the cap. 'fail' (chat): give up and
 *  say the copy failed. 'offer' (Library): let it finish, then ask for one
 *  "Copy now" click. The clipboard is never filled late by itself. */
export type SlowReview = 'fail' | 'offer'

export interface FlowPayload {
  focus_run_id: string
  spans: CopySpan[]
}

export type CopyReviewState<P> =
  | { phase: 'idle' }
  | { phase: 'scanning'; source: CopySource }
  | { phase: 'passed'; source: CopySource; removed: boolean }
  /** Everything in the text is kept private: nothing was copied. */
  | { phase: 'nothing-left'; source: CopySource }
  /** The check is done, too late for the click that started it. */
  | { phase: 'ready'; source: CopySource; text: string; removed: boolean }
  | { phase: 'blocked'; source: CopySource; message: string | null }
  | { phase: 'failed'; source: CopySource }
  /** items.id=501 slice 2 (decisions.id=846 addendum Q2): the copy review
   *  flagged something. The Privacy Guardian modal is open; `text` is the
   *  stored copy (completion uses it, NOT a re-run -- a re-run mints a new
   *  review key, so the decisions would not be found). `payload` is null for
   *  the instant between the command returning and the consent_request event
   *  arriving (the modal shows its scanning state). Cancelling returns to
   *  idle without touching the clipboard. */
  | {
      phase: 'awaiting-consent'
      source: CopySource
      text: string
      payload: P | null
      /** Spans gate3 resolved silently from a prior/standing decision --
       *  not in `payload`, but their decisions apply to the copied text too. */
      autoResolved: AutoResolved[]
    }

export interface ReviewData {
  approved: boolean
  pending_consent: boolean
  plain_language: string | null
  auto_resolved: AutoResolved[]
}

export interface FlowDeps<P extends FlowPayload> {
  slow: SlowReview
  request(text: string): Promise<{ status: 'ok'; data: ReviewData } | { status: 'error' }>
  submit(runId: string, decisionsJson: string): Promise<{ status: string }>
  write(text: string): Promise<void>
  onState(state: CopyReviewState<P>): void
  setTimeout(fn: () => void, ms: number): number
  clearTimeout(id: number): void
  /** Dev builds only (devSimulatedCopyFlag). */
  simulate?(text: string): { auto: AutoResolved[]; payload: P | null } | null
}

/** items.id=1089: the copy is recorded first. No record, no copy. */
export function recordedWrite(
  record: () => Promise<{ status: string }>,
  write: (text: string) => Promise<void>,
): (text: string) => Promise<void> {
  return async (text) => {
    const recorded = await record()
    if (recorded.status !== 'ok') throw new Error('copy not recorded')
    await write(text)
  }
}

export function createCopyReviewFlow<P extends FlowPayload>(deps: FlowDeps<P>) {
  let state: CopyReviewState<P> = { phase: 'idle' }
  let clearTimer: number | null = null
  // A consent_request that arrived before its command's own response.
  let buffered: P | null = null
  // Raised by reset (and by a newer run where a review may be slow): every
  // continuation of an older one then does nothing.
  let generation = 0

  const set = (next: CopyReviewState<P>) => {
    state = next
    deps.onState(next)
  }
  const stopClearTimer = () => {
    if (clearTimer !== null) deps.clearTimeout(clearTimer)
    clearTimer = null
  }
  const show = (next: CopyReviewState<P>) => {
    stopClearTimer()
    set(next)
    // "Copy now" waits for its click.
    if (next.phase === 'ready') return
    const sentence =
      next.phase === 'nothing-left' || (next.phase === 'passed' && next.removed)
    clearTimer = deps.setTimeout(
      () => {
        clearTimer = null
        set({ phase: 'idle' })
      },
      sentence ? COPY_REVIEW_NOTICE_HOLD_MS : COPY_REVIEW_DISPLAY_HOLD_MS,
    )
  }

  const run = (text: string, source: CopySource) => {
    if (deps.slow === 'offer') generation++
    const mine = generation
    const stale = () => mine !== generation
    let revealed = false
    let settled = false
    let late = false
    // An earlier outcome goes now: a silent pass would otherwise leave it up,
    // and its timer must not clear this run's state.
    stopClearTimer()
    if (state.phase !== 'idle' && state.phase !== 'awaiting-consent') set({ phase: 'idle' })

    const revealTimer = deps.setTimeout(() => {
      if (stale()) return
      revealed = true
      set({ phase: 'scanning', source })
    }, COPY_REVIEW_REVEAL_THRESHOLD_MS)

    const finish = (next: CopyReviewState<P>) => {
      if (stale()) return
      if (revealed) {
        deps.setTimeout(() => {
          if (!stale()) show(next)
        }, COPY_REVIEW_MIN_HOLD_MS)
      } else {
        show(next)
      }
    }

    // items.id=501 slice 2: the cap below guards only the backend request
    // (cleared when it returns); writing the clipboard after the modal happens
    // in the continuation of its own confirm click, a fresh user gesture.
    const awaitConsent = (payload: P | null, autoResolved: AutoResolved[]) => {
      stopClearTimer()
      set({ phase: 'awaiting-consent', source, text, payload, autoResolved })
    }

    const capTimer = deps.setTimeout(() => {
      if (settled || stale()) return
      if (deps.slow === 'offer') {
        late = true
        return
      }
      settled = true
      deps.clearTimeout(revealTimer)
      // Never fail silently, even on a proactive give-up.
      finish({ phase: 'failed', source })
    }, COPY_REVIEW_TRANSIENT_ACTIVATION_CAP_MS)

    const settle = () => {
      settled = true
      deps.clearTimeout(revealTimer)
      deps.clearTimeout(capTimer)
    }

    buffered = null
    deps
      .request(text)
      .then((result) => {
        if (settled || stale()) return
        settle()

        if (result.status !== 'ok') {
          finish({ phase: 'failed', source })
          return
        }
        const data = result.data
        if (data.pending_consent) {
          const payload = buffered
          buffered = null
          awaitConsent(payload, data.auto_resolved)
          return
        }
        if (!data.approved) {
          finish({ phase: 'blocked', source, message: data.plain_language })
          return
        }
        const sim = deps.simulate?.(text) ?? null
        const autoResolved = [...data.auto_resolved, ...(sim?.auto ?? [])]
        if (sim?.payload) {
          awaitConsent(sim.payload, autoResolved)
          return
        }
        // Spans gate3 resolved silently (all of them, since nothing was left
        // for the modal) still apply to the copied text -- a keep_private
        // span must never reach the clipboard unredacted.
        const outcome = resolveCopyText(text, [], [], autoResolved)
        if (outcome.kind === 'failed') {
          finish({ phase: 'failed', source })
          return
        }
        if (outcome.kind === 'nothing') {
          finish({ phase: 'nothing-left', source })
          return
        }
        const ready: CopyReviewState<P> = {
          phase: 'ready',
          source,
          text: outcome.text,
          removed: outcome.removed,
        }
        if (late) {
          finish(ready)
          return
        }
        return deps
          .write(outcome.text)
          .then(() => {
            // Silent on a fast, unflagged native pass. A button always
            // confirms, and a removal is always said.
            if (revealed || source === 'button' || outcome.removed) {
              finish({ phase: 'passed', source, removed: outcome.removed })
            }
          })
          .catch(() => {
            finish(deps.slow === 'offer' ? ready : { phase: 'failed', source })
          })
      })
      .catch(() => {
        if (settled || stale()) return
        settle()
        finish({ phase: 'failed', source })
      })
  }

  /** The consent_request event of a copy review (its key has the prefix). */
  const receivePayload = (payload: P) => {
    if (!payload.focus_run_id.startsWith(COPY_REVIEW_RUN_ID_PREFIX)) return
    buffered = payload
    if (state.phase === 'awaiting-consent' && state.payload === null) {
      set({ ...state, payload })
    }
  }

  // items.id=501 slice 2 (decisions.id=846 addendum Q2 option A): the user
  // confirmed the flagged copy's modal. Record the decisions (keyed to the
  // review's synthetic key -- no message row), then write the DECIDED text.
  // Fails closed: if the decisions cannot be recorded or applied, nothing is
  // copied.
  const resolve = (decisions: ElementDecision[]) => {
    if (state.phase !== 'awaiting-consent' || !state.payload) return
    const { source, text, payload, autoResolved } = state
    const outcome = resolveCopyText(text, payload.spans, decisions, autoResolved)
    if (outcome.kind === 'failed') {
      show({ phase: 'failed', source })
      return
    }
    const mine = generation
    const finish = (next: CopyReviewState<P>) => {
      if (mine === generation) show(next)
    }
    set({ phase: 'scanning', source })
    deps
      .submit(payload.focus_run_id, JSON.stringify(decisions))
      .then((result) => {
        if (mine !== generation) return
        if (result.status !== 'ok') {
          finish({ phase: 'failed', source })
          return
        }
        if (outcome.kind === 'nothing') {
          finish({ phase: 'nothing-left', source })
          return
        }
        const { text: copied, removed } = outcome
        return deps
          .write(copied)
          .then(() => finish({ phase: 'passed', source, removed }))
          .catch(() =>
            finish(
              deps.slow === 'offer'
                ? { phase: 'ready', source, text: copied, removed }
                : { phase: 'failed', source },
            ),
          )
      })
      .catch(() => finish({ phase: 'failed', source }))
  }

  /** "Don't copy" and the modal's cancel: the clipboard is left alone and
   *  nothing is recorded. */
  const decline = () => {
    buffered = null
    stopClearTimer()
    set({ phase: 'idle' })
  }

  /** The "Copy now" click. write() is called inside the click itself. */
  const copyNow = () => {
    if (state.phase !== 'ready') return
    const { source, text, removed } = state
    const mine = generation
    deps
      .write(text)
      .then(() => {
        if (mine === generation) show({ phase: 'passed', source, removed })
      })
      .catch(() => {
        if (mine === generation) show({ phase: 'failed', source })
      })
  }

  /** Drops whatever is pending: the text it was for is no longer on screen. */
  const reset = () => {
    generation++
    decline()
  }

  return { run, receivePayload, resolve, decline, copyNow, reset }
}
