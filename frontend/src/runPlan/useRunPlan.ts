// The run plan reads and the approval for one chat (items.id=904). It fetches the plan
// and the facts of its providers, approves a chosen card, and reads the plan again when
// the backend answers plan_changed (the plan moved under the user: a model was measured,
// a key was removed). Every read takes a token (lib/reads.ts), so an answer for an
// earlier chat or an earlier plan is dropped. The steps themselves are in runPlanFlow.ts.
import { useCallback, useEffect, useRef, useState } from 'react'
import type { RunPlanApprovalView } from '../bindings'
import { latestReads } from '../lib/reads'
import type { PlanCard } from './planCards'
import { approvalRequest } from './planCards'
import { approveRunPlan, getPlanProviderFacts, getRunPlan } from './runPlanApi'
import { readPlan, sendApproval, type RunPlanState } from './runPlanFlow'

export type { RunPlanState } from './runPlanFlow'

export interface RunPlanController {
  state: RunPlanState
  /** Approves the card; resolves with the approval, or null when it was refused (the
   *  state then says why) or the chat changed meanwhile. */
  approve: (card: PlanCard, ceiling: bigint) => Promise<RunPlanApprovalView | null>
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
      const api = {
        getRunPlan: () => getRunPlan(personaId, contextKey, focusId),
        getPlanProviderFacts,
      }
      readPlan(api, read, changed).then((next) => {
        if (next) setState(next)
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
      const read = readsRef.current.begin()
      const sending = { ...state, busy: true, error: null }
      setState(sending)
      const step = await sendApproval(
        approveRunPlan,
        read,
        sending,
        approvalRequest(state.plan, card, ceiling, { personaId, contextKey }),
      )
      if (step.reload) load(true)
      else if (step.state) setState(step.state)
      return step.approval
    },
    [state, personaId, contextKey, load],
  )

  return { state, approve }
}
