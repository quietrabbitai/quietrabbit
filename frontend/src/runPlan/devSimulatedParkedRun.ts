// DEV-ONLY simulated parked run (items.id=1068, decision D4).
//
// Why it exists: a real park is hard to produce by hand. This fakes one for the newest
// reply of the open chat: its row holds the park code (as the backend saves it), its run
// reads awaiting_user with a park on the step 'draft', and resuming it brings the real
// reply back after RESUME_MS. Nothing is written and no backend command changes state.
// With qr.devSimulateRunPlan = local, 'draft' is a plan step, so "Write it on this
// computer" is offered; with that switch off it is not.
//
// Guards (all must hold, otherwise this returns null and does nothing), as in
// the run plan simulation:
//   1. The call sites wrap the call in the literal `import.meta.env.DEV`, which Vite
//      replaces with `false` in a production bundle. It cannot ship.
//   1b. The same env check again inside.
//   2. localStorage['qr.devSimulateParkedRun'] holds a park code: off by default, set by
//      hand, never by app code.
//
// Removal: delete this file, its test, and the DEV blocks in parkedRunApi.ts.
import type { MessageInfo, RunParkView } from '../bindings.ts'
import { isParkCode } from './planStops.ts'

export const DEV_SIMULATE_PARKED_RUN_KEY = 'qr.devSimulateParkedRun'

/** How long a faked resume keeps "writing" on screen. */
export const RESUME_MS = 6000

export class SimulatedParkedRun {
  readonly code: string
  private readonly now: () => number
  private readonly parked = new Set<string>()
  private readonly resumedAt = new Map<string, number>()

  constructor(code: string, now: () => number = Date.now) {
    this.code = code
    this.now = now
  }

  private over(runId: string): boolean {
    const at = this.resumedAt.get(runId)
    return at !== undefined && this.now() - at >= RESUME_MS
  }

  private holds(runId: string): boolean {
    return this.parked.has(runId) && !this.over(runId)
  }

  /** The chat's rows with the faked park written into them. */
  messages(rows: MessageInfo[]): MessageInfo[] {
    const newest = [...rows].reverse().find((m) => m.sender === 'assistant' && m.focus_run_id)
    // A reply still being written is left alone until it has text.
    if (newest?.focus_run_id && newest.content !== '' && !this.over(newest.focus_run_id)) {
      this.parked.add(newest.focus_run_id)
    }
    return rows.map((m) =>
      m.sender === 'assistant' && m.focus_run_id && this.holds(m.focus_run_id)
        ? { ...m, content: this.code, is_error: true }
        : m,
    )
  }

  /** The faked status, or null to ask the backend. */
  status(runId: string): string | null {
    if (!this.holds(runId)) return null
    return this.resumedAt.has(runId) ? 'running' : 'awaiting_user'
  }

  /** The faked park, or null to ask the backend. */
  park(runId: string): RunParkView | null {
    if (this.status(runId) !== 'awaiting_user') return null
    return { run_id: runId, action_id: 'draft', code: this.code, params_json: '{}' }
  }

  /** The faked run that is waiting, for the hand check's "resumed from elsewhere". */
  waiting(): string | null {
    return [...this.parked].reverse().find((id) => this.status(id) === 'awaiting_user') ?? null
  }

  /** Takes the resume of a faked run; false when the run is not one. */
  resume(runId: string): boolean {
    if (!this.holds(runId)) return false
    this.resumedAt.set(runId, this.now())
    return true
  }
}

/** The console call that stands for answering the review dialog: it resumes the faked
 *  run outside the pane and announces it, as the backend does. */
export const DEV_ANSWER_REVIEW = 'qrDevAnswerReview'

export function installAnswerReview(
  sim: SimulatedParkedRun,
  announce: (runId: string) => void,
  target: object = globalThis,
): void {
  Object.assign(target, {
    [DEV_ANSWER_REVIEW]: () => {
      const runId = sim.waiting()
      if (runId === null || !sim.resume(runId)) return 'no parked run'
      announce(runId)
      return 'resumed'
    },
  })
}

let instance: SimulatedParkedRun | null = null

export function devSimulatedParkedRun(): SimulatedParkedRun | null {
  // Typed loosely on purpose: this file is also run by the Node test, which has
  // neither Vite's ImportMeta.env nor DOM types.
  const env = (import.meta as { env?: { DEV?: boolean } }).env
  if (!env?.DEV) return null
  try {
    const storage = (globalThis as { localStorage?: { getItem(key: string): string | null } }).localStorage
    const code = storage?.getItem(DEV_SIMULATE_PARKED_RUN_KEY)
    if (!isParkCode(code)) return null
    if (!instance || instance.code !== code) instance = new SimulatedParkedRun(code)
    return instance
  } catch {
    return null
  }
}
