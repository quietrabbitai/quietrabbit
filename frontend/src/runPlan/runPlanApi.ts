// The run plan calls the screen makes (items.id=904), each answered by the real command
// or, in a dev build with the simulation switch on, by the in-memory fake
// (devSimulatedRunPlan.ts). The `import.meta.env.DEV` literal lets a production bundle
// drop the fake entirely.
import {
  commands,
  type ApproveRunPlanRequest,
  type PlanProviderFact,
  type RunPlanApprovalView,
  type RunPlanView,
} from '../bindings'
import { devSimulatedRunPlan } from './devSimulatedRunPlan'

export type PlanResult<T> = { status: 'ok'; data: T } | { status: 'error'; error: string }

export function getRunPlan(
  personaId: string,
  contextKey: string,
  focusId: string,
): Promise<PlanResult<RunPlanView>> {
  if (import.meta.env.DEV) {
    const sim = devSimulatedRunPlan()
    if (sim) return Promise.resolve(sim.getRunPlan(focusId))
  }
  return commands.getRunPlan(personaId, contextKey, focusId)
}

export function getPlanProviderFacts(providerIds: string[]): Promise<PlanResult<PlanProviderFact[]>> {
  if (import.meta.env.DEV) {
    const sim = devSimulatedRunPlan()
    if (sim) return Promise.resolve(sim.facts(providerIds))
  }
  return commands.getPlanProviderFacts(providerIds)
}

export function approveRunPlan(request: ApproveRunPlanRequest): Promise<PlanResult<RunPlanApprovalView>> {
  if (import.meta.env.DEV) {
    const sim = devSimulatedRunPlan()
    if (sim) return Promise.resolve(sim.approve(request))
  }
  return commands.approveRunPlan(request)
}

/** In a dev build with the simulation on: whether this send is answered plan_required
 *  instead of being sent. Always false otherwise. */
export function simulatedSendNeedsPlan(contextKey: string): boolean {
  if (import.meta.env.DEV) {
    const sim = devSimulatedRunPlan()
    if (sim) return sim.sendNeedsPlan(contextKey)
  }
  return false
}
