// The parked run of a chat, read when the pane has no event for it (items.id=1068): the
// run parked while the pane was closed, in another chat, before a restart, or before the
// pane knew the run's id. No React: covered by parkedRun.test.ts.
import type { MessageInfo, RunParkView, RunPlanView } from '../bindings.ts'
import { isFreshReply, type ResumeBaseline } from '../chat/finalFailure.ts'
import type { ReadToken } from '../lib/reads.ts'
import { planCards } from './planCards.ts'
import { isStopCodeReply } from './planStops.ts'
import type { PlanResult } from './runPlanFlow.ts'

/** The newest runs of a chat that are looked at. */
export const MAX_PARK_CANDIDATES = 10

/** The run ids of this chat's replies, newest first. The context key is checked because
 *  the previous chat's rows stay in state until the new chat's list arrives. */
export function parkCandidates(messages: MessageInfo[], contextKey: string): string[] {
  const ids: string[] = []
  for (let i = messages.length - 1; i >= 0 && ids.length < MAX_PARK_CANDIDATES; i--) {
    const m = messages[i]
    if (m.context_key !== contextKey || m.sender !== 'assistant' || !m.focus_run_id) continue
    if (!ids.includes(m.focus_run_id)) ids.push(m.focus_run_id)
  }
  return ids
}

/** What the pane's events said while a read was under way. A read that a newer event
 *  overtook is dropped, so it cannot bring back a stop that is over. */
export class RunMoves {
  private readonly moved = new Map<string, number>()
  private parkEvents = 0

  /** The run is no longer parked: any status but awaiting_user, or a resume. */
  noteMoved(runId: string): void {
    this.moved.set(runId, this.movedCount(runId) + 1)
  }

  /** A run of this chat parked and its event set the notice. */
  notePark(): void {
    this.parkEvents++
  }

  movedCount(runId: string): number {
    return this.moved.get(runId) ?? 0
  }

  get parkCount(): number {
    return this.parkEvents
  }
}

export interface ParkReads {
  getRunStatus: (runId: string) => Promise<PlanResult<string | null>>
  getRunPark: (runId: string) => Promise<PlanResult<RunParkView | null>>
}

/** A call's data, or undefined when it answered an error or threw. */
async function dataOf<T>(call: () => Promise<PlanResult<T>>): Promise<T | undefined> {
  try {
    const result = await call()
    return result.status === 'ok' ? result.data : undefined
  } catch {
    return undefined
  }
}

const FINISHED = ['complete', 'cancelled', 'failed']

/** The park of the newest run that is awaiting_user, or null. Its park is read once.
 *  `settled` remembers finished runs, which are not asked about again. */
export async function findParkedRun(
  api: ParkReads,
  runIds: string[],
  settled: Set<string>,
  moves: RunMoves,
  read: ReadToken,
): Promise<{ runId: string; code: string } | null> {
  const parksBefore = moves.parkCount
  for (const runId of runIds) {
    if (settled.has(runId)) continue
    const movedBefore = moves.movedCount(runId)
    const status = await dataOf(() => api.getRunStatus(runId))
    if (read.stale) return null
    if (status === undefined || status === null) continue
    if (FINISHED.includes(status)) {
      settled.add(runId)
      continue
    }
    if (status !== 'awaiting_user') continue
    const park = await dataOf(() => api.getRunPark(runId))
    if (read.stale || moves.movedCount(runId) !== movedBefore || moves.parkCount !== parksBefore) return null
    return park ? { runId, code: park.code } : null
  }
  return null
}

export interface LocalReads {
  getRunPark: ParkReads['getRunPark']
  getRunPlan: () => Promise<PlanResult<RunPlanView>>
}

/** Whether "Write it on this computer" can help this parked run: the parked step is one
 *  the run plan holds (a model-block step; an ordinary step would only park again) and
 *  the local card can be chosen. Anything that cannot be read is no. */
export async function localCanHelp(api: LocalReads, runId: string): Promise<boolean> {
  const park = await dataOf(() => api.getRunPark(runId))
  if (!park) return false
  const plan = await dataOf(api.getRunPlan)
  if (!plan || !plan.steps.some((s) => s.action_id === park.action_id)) return false
  return planCards(plan).cards.some((c) => c.kind === 'local' && c.choosable)
}

/** Whether a reply row holds the new reply of the run being tracked. While a parked run
 *  is resumed, the code its park left in the row is not one, whatever the pane's own
 *  (older) copy of the row held. */
export function isNewReply(
  row: { sender: string; is_error: boolean; content: string },
  runId: string,
  baseline: ResumeBaseline | null,
): boolean {
  if (baseline !== null && baseline.runId === runId && isStopCodeReply(row)) return false
  return isFreshReply(row.content, runId, baseline)
}
