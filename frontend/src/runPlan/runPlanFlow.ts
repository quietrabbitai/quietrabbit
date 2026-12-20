// The run plan reads and the approval as steps with no React (items.id=904 F6 of the
// task125 review): useRunPlan calls these and puts what they return into its state, so
// the steps can be tested under plain Node. Each takes the calls it makes, so a test can
// hand it calls that fail.
import type { ApproveRunPlanRequest, PlanProviderFact, RunPlanApprovalView, RunPlanView } from '../bindings.ts'
import type { ReadToken } from '../lib/reads.ts'

export type PlanResult<T> = { status: 'ok'; data: T } | { status: 'error'; error: string }

export type RunPlanState =
  | { phase: 'loading' }
  | { phase: 'failed'; error: string }
  | {
      phase: 'ready'
      plan: RunPlanView
      facts: PlanProviderFact[]
      /** The plan was read again because it changed since it was shown. */
      changed: boolean
      /** An approval is being sent. */
      busy: boolean
      /** The last approval's error code, if any. */
      error: string | null
    }

export type ReadyState = Extract<RunPlanState, { phase: 'ready' }>

export interface PlanReads {
  getRunPlan: () => Promise<PlanResult<RunPlanView>>
  getPlanProviderFacts: (providerIds: string[]) => Promise<PlanResult<PlanProviderFact[]>>
}

function providerIdsOf(plan: RunPlanView): string[] {
  const ids = new Set<string>()
  for (const step of plan.steps) for (const o of step.offers) if (o.provider_id !== '') ids.add(o.provider_id)
  return [...ids]
}

/** Reads the plan and its providers' facts. Null when the read went stale meanwhile
 *  (its answer is dropped). */
export async function readPlan(api: PlanReads, read: ReadToken, changed: boolean): Promise<RunPlanState | null> {
  const result = await api.getRunPlan()
  if (read.stale) return null
  if (result.status !== 'ok') return { phase: 'failed', error: result.error }
  const plan = result.data
  const ids = providerIdsOf(plan)
  // The facts only name and colour the cards: when they cannot be read, the cards
  // show the id-free fallback and no chip (never a guessed one).
  const facts = ids.length === 0 ? null : await api.getPlanProviderFacts(ids)
  if (read.stale) return null
  return {
    phase: 'ready',
    plan,
    facts: facts && facts.status === 'ok' ? facts.data : [],
    changed,
    busy: false,
    error: null,
  }
}

/** What an approval came to. `state` is the next state (null: leave it), `reload`
 *  asks for the plan to be read again, `approval` is the approval when it was made. */
export interface ApprovalStep {
  state: RunPlanState | null
  reload: boolean
  approval: RunPlanApprovalView | null
}

/** Sends one approval for the `busy` state `sending` (already set by the caller). */
export async function sendApproval(
  approve: (request: ApproveRunPlanRequest) => Promise<PlanResult<RunPlanApprovalView>>,
  read: ReadToken,
  sending: ReadyState,
  request: ApproveRunPlanRequest,
): Promise<ApprovalStep> {
  const result = await approve(request)
  if (read.stale) return { state: null, reload: false, approval: null }
  if (result.status === 'ok') {
    return { state: { ...sending, busy: false, error: null }, reload: false, approval: result.data }
  }
  if (result.error === 'plan_changed') return { state: null, reload: true, approval: null }
  return { state: { ...sending, busy: false, error: result.error }, reload: false, approval: null }
}
