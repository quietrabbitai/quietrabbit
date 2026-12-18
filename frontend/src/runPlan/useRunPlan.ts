// The run plan reads and the approval for one chat (items.id=904). It fetches the plan
// and the facts of its providers, approves a chosen card, and reads the plan again when
// the backend answers plan_changed (the plan moved under the user: a model was measured,
// a key was removed). Every read takes a token (lib/reads.ts), so an answer for an
// earlier chat or an earlier plan is dropped.
import { useCallback, useEffect, useRef, useState } from 'react'
import type { PlanProviderFact, RunPlanApprovalView, RunPlanView } from '../bindings'
import { latestReads } from '../lib/reads'
import type { PlanCard } from './planCards'
import { approvalRequest } from './planCards'
import { approveRunPlan, getPlanProviderFacts, getRunPlan } from './runPlanApi'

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

export interface RunPlanController {
  state: RunPlanState
  /** Approves the card; resolves with the approval, or null when it was refused (the
   *  state then says why) or the chat changed meanwhile. */
  approve: (card: PlanCard, ceiling: bigint) => Promise<RunPlanApprovalView | null>
}

function providerIdsOf(plan: RunPlanView): string[] {
  const ids = new Set<string>()
  for (const step of plan.steps) for (const o of step.offers) if (o.provider_id !== '') ids.add(o.provider_id)
  return [...ids]
}

export function useRunPlan(personaId: string, contextKey: string, focusId: string): RunPlanController {
  const [state, setState] = useState<RunPlanState>({ phase: 'loading' })
  const readsRef = useRef(latestReads())

  const load = useCallback(
    (changed: boolean) => {
      // No 'loading' state is set here: the first read starts in it, and the chooser is
      // remounted (its key) for another chat or run, so a re-read after plan_changed
      // keeps the cards on screen until the new plan arrives.
      const read = readsRef.current.begin()
      getRunPlan(personaId, contextKey, focusId).then(async (result) => {
        if (read.stale) return
        if (result.status !== 'ok') {
          setState({ phase: 'failed', error: result.error })
          return
        }
        const plan = result.data
        const ids = providerIdsOf(plan)
        // The facts only name and colour the cards: when they cannot be read, the cards
        // show the id-free fallback and no chip (never a guessed one).
        const facts = ids.length === 0 ? null : await getPlanProviderFacts(ids)
        if (read.stale) return
        setState({
          phase: 'ready',
          plan,
          facts: facts && facts.status === 'ok' ? facts.data : [],
          changed,
          busy: false,
          error: null,
        })
      })
    },
    [personaId, contextKey, focusId],
  )

  useEffect(() => {
    const reads = readsRef.current
    load(false)
    return () => reads.cancel()
  }, [load])

  const approve = useCallback(
    async (card: PlanCard, ceiling: bigint): Promise<RunPlanApprovalView | null> => {
      if (state.phase !== 'ready' || state.busy) return null
      const plan = state.plan
      const read = readsRef.current.begin()
      setState({ ...state, busy: true, error: null })
      const result = await approveRunPlan(approvalRequest(plan, card, ceiling, { personaId, contextKey }))
      if (read.stale) return null
      if (result.status === 'ok') {
        setState({ ...state, busy: false, error: null })
        return result.data
      }
      if (result.error === 'plan_changed') {
        load(true)
        return null
      }
      setState({ ...state, busy: false, error: result.error })
      return null
    },
    [state, personaId, contextKey, load],
  )

  return { state, approve }
}
