// DEV-ONLY simulated run plan backend (items.id=904 step 8).
//
// Why it exists: no shipped Focus uses a model block and hosted model blocks are off
// (EXTERNAL_MODEL_BLOCKS_ALLOWED false, .claude/rules/model-resolver.md), so a real chat
// never gets `plan_required` and the chooser could not be seen in a dev build. This
// FAKES the three plan reads and the approval in memory, and makes the first send of a
// chat answer `plan_required` until a plan is approved there. Nothing reaches the real
// plan commands. The components are the real ones.
//
// Guards (all must hold, otherwise this returns null and does nothing), the
// device library simulation precedent (chat/):
//   1. The call sites wrap the call in the literal `import.meta.env.DEV`, which Vite
//      replaces with `false` in a production bundle, so the calls and this module are
//      dead code and tree-shaken away. It cannot ship.
//   1b. The same env check again inside, as defense in depth.
//   2. localStorage['qr.devSimulateRunPlan'] holds one of the MODES below: off by
//      default, set by hand, never by app code.
//
// Removal: delete this file, its test, and the calls in runPlanApi.ts and ChatPane.tsx
// once a shipped Focus has a model block (items.id=903).
import type {
  ApproveRunPlanRequest,
  OfferView,
  PlanProviderFact,
  RunPlanApprovalView,
  RunPlanView,
} from '../bindings.ts'

export const DEV_SIMULATE_RUN_PLAN_KEY = 'qr.devSimulateRunPlan'

/** local      the resolver picks a local model; a cloud option beside it
 *  cloud      the same, the cloud option on a plan (plan_included)
 *  too_weak   local is measured below the bar; only the cloud option can be chosen
 *  one_time   as local, in a one-time chat: the approval says one_time_chat, so the
 *             chip shows its "until Quiet Rabbit is closed" line (task125 review F5)
 *  refused    as cloud, but every approval is refused with invalid_ceiling, to see that
 *             the chosen card and the typed limit stay (items.id=952) */
export const SIMULATED_MODES = ['local', 'cloud', 'too_weak', 'one_time', 'refused'] as const
export type SimulatedMode = (typeof SIMULATED_MODES)[number]

type Result<T> = { status: 'ok'; data: T } | { status: 'error'; error: string }

const SIM_HOST = 'sim-host'

function offer(over: Partial<OfferView>): OfferView {
  return {
    strategy: 'local',
    subject: 'local',
    provider_id: '',
    model_id: 'sim-local',
    cost_tier: 'local',
    est_cost_micros: '0',
    standing: 'qualifies',
    attained_bar: 'standard',
    above_worth_bar: false,
    selectable: true,
    not_selectable_reason: null,
    needs_approval: false,
    ...over,
  }
}

export function simulatedPlan(mode: SimulatedMode, focusId: string): RunPlanView {
  const weak = mode === 'too_weak'
  const local = weak
    ? offer({ standing: 'below_bar', attained_bar: 'basic', selectable: false, not_selectable_reason: 'below_bar' })
    : offer({})
  const hosted = offer({
    strategy: 'paid_api',
    subject: 'hosted',
    provider_id: SIM_HOST,
    model_id: 'sim-cloud',
    cost_tier: mode === 'cloud' ? 'plan_included' : 'metered',
    est_cost_micros: '1234567',
    standing: 'not_measured',
    attained_bar: null,
    needs_approval: true,
  })
  return {
    focus_id: focusId,
    digest: `sim-${mode}`,
    needs_approval: true,
    approved: false,
    handoff_listed: false,
    document_profile: null,
    estimate_micros: '1234567',
    ceiling_max_micros: '25000000',
    plan_token: null,
    steps: [
      {
        action_id: 'draft',
        kind: 'model_block',
        task_type: 'creative_writing',
        required_bar: 'standard',
        worth_paying_bar: 'standard',
        destinations: ['local', 'hosted_api'],
        highest_tier: 'unrestricted',
        hosted_possible: true,
        answer: weak
          ? { kind: 'selected', subject: 'hosted', provider_id: SIM_HOST, model_id: 'sim-cloud', cost_tier: 'metered', est_cost_micros: '1234567', required_bar: null, reason: null }
          : { kind: 'selected', subject: 'local', provider_id: '', model_id: 'sim-local', cost_tier: 'local', est_cost_micros: '0', required_bar: null, reason: null },
        offers: [local, hosted],
      },
    ],
    strategies: [
      { kind: 'local', listed: !weak, reason: weak ? 'too_weak' : 'available' },
      { kind: 'paid_api', listed: true, reason: 'offered' },
      { kind: 'manual_handoff', listed: false, reason: 'a_path_calls_a_model' },
    ],
    alternatives: [],
    // items.id=1064 P2: no screen shows the duration yet.
    duration: { status: 'not_measured_yet', low_seconds: null, high_seconds: null, not_measured_steps: 1 },
  }
}

export class SimulatedRunPlan {
  readonly mode: SimulatedMode
  private readonly approvedChats = new Set<string>()

  constructor(mode: SimulatedMode) {
    this.mode = mode
  }

  /** Whether a send in this chat must answer plan_required (until an approval). */
  sendNeedsPlan(contextKey: string): boolean {
    return !this.approvedChats.has(contextKey)
  }

  getRunPlan(focusId: string): Result<RunPlanView> {
    return { status: 'ok', data: simulatedPlan(this.mode, focusId) }
  }

  facts(ids: string[]): Result<PlanProviderFact[]> {
    return {
      status: 'ok',
      data: ids
        .filter((id) => id === SIM_HOST)
        .map((id) => ({ provider_id: id, display_name: 'Simulated cloud', privacy_level: 'medium', is_local: false })),
    }
  }

  approve(request: ApproveRunPlanRequest): Result<RunPlanApprovalView> {
    if (request.digest !== `sim-${this.mode}`) return { status: 'error', error: 'plan_changed' }
    if (this.mode === 'refused') return { status: 'error', error: 'invalid_ceiling' }
    if (request.context_key) this.approvedChats.add(request.context_key)
    return {
      status: 'ok',
      data: {
        focus_id: request.focus_id,
        approved: true,
        home: 'memory',
        digest: request.digest,
        ceiling_micros: request.ceiling_micros,
        choices: request.choices,
        one_time_chat: this.mode === 'one_time',
        plan_token: request.plan_token,
      },
    }
  }
}

let instance: { mode: SimulatedMode; sim: SimulatedRunPlan } | null = null

export function devSimulatedRunPlan(): SimulatedRunPlan | null {
  // Typed loosely on purpose: this file is also run by the Node test, which has
  // neither Vite's ImportMeta.env nor DOM types.
  const env = (import.meta as { env?: { DEV?: boolean } }).env
  if (!env?.DEV) return null
  try {
    const storage = (globalThis as { localStorage?: { getItem(key: string): string | null } }).localStorage
    const mode = storage?.getItem(DEV_SIMULATE_RUN_PLAN_KEY)
    if (!mode || !(SIMULATED_MODES as readonly string[]).includes(mode)) return null
    if (!instance || instance.mode !== mode) {
      instance = { mode: mode as SimulatedMode, sim: new SimulatedRunPlan(mode as SimulatedMode) }
    }
    return instance.sim
  } catch {
    return null
  }
}
