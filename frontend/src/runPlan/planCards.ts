// The cards of the run plan screen (items.id=904, design STRATEGY_REVIEW_DESIGN_ITEM900
// S1 to S4). No React, no Tauri: covered by planCards.test.ts.
//
// WHAT THIS DOES. It reads one RunPlanView (commands/run_plan.rs) and says, for each of
// the three cards (On this computer, One step in the cloud, Copy to a cloud chat),
// whether it is shown, whether it can be chosen and why not, what it costs, what quality
// it is known to have, and the exact pins approve_run_plan must be given for it. The
// backend decides everything again on approve (conductor/plan_approval.rs): this module
// only keeps the screen from offering a choice the backend would refuse.
//
// THE RULES IT KEEPS (each has a test in planCards.test.ts):
//   * Preselection (S2): the local card is preselected only when the resolver itself
//     picked a local model for every planned step. A cloud or paid card is never
//     preselected (decisions.id=942 addendum 5).
//   * Local and too weak (PLAN_904 D2 A): a local model MEASURED below the bar cannot be
//     pinned (plan_approval refuses it), so the local card can be chosen only when every
//     step either has the resolver's own local pick or a selectable unmeasured local
//     model.
//   * Pins: a step the resolver gave a local model gets no pin; an unmeasured local model
//     is pinned as local_unmeasured; the cloud card pins the first selectable paid_api
//     offer of every step that has one (PLAN_904 D8 A) and leaves the other steps local.
//   * Cost (S4, Jason's cost wording ruling of 2026-12-18): the cloud card always shows
//     the API list-price estimate as an estimate; where a pinned offer is plan_included
//     it only adds the note that the plan may cover some or all of it. Nothing here says
//     a cost is covered.
//   * The estimate the card shows is the SUM of every pinned step's estimate. The backend
//     bounds a ceiling by the dearest reachable path (RunPlan::estimate_micros), which
//     the view does not carry; the sum is never below it, so a ceiling at least the sum
//     is never refused as below the estimate.
//   * The ceiling (PLAN_904 D1 C) is per run: at least the estimate, at most
//     ceiling_max_micros, as a decimal micro-USD string, never through a float.
//   * The copy-to-a-cloud-chat card is listed when the plan lists the hand-off or a mode
//     alternative gives it, and cannot be chosen here (PLAN_904 D4 B: its panel is
//     items.id=912).
import type {
  ApproveRunPlanRequest,
  OfferView,
  PinInput,
  PlanProviderFact,
  PlanStepView,
  PrivacyGuardianDefaultLevel,
  RunPlanView,
} from '../bindings.ts'
import { inputUsd, microsOf, roundUpToCent } from './planMoney.ts'

export type CardKind = 'local' | 'api' | 'web'

/** What a card's quality line is known to be (PLAN_904 D7 A, from attained_bar). */
export type QualityWord = 'good' | 'basic' | 'unmeasured'

/** Why a card cannot be chosen. */
export type NotChoosable =
  /** A local model is measured below the bar for a step (D2 A). */
  | 'below_bar'
  /** No local model can run a step. */
  | 'no_local'
  /** Some step has neither a cloud offer nor a local model to fall back on. */
  | 'step_uncovered'
  /** The estimate is more than the most a ceiling may be. */
  | 'over_max'
  /** The copy-to-a-cloud-chat card: its panel is not built here (D4 B). */
  | 'not_here'

export interface CeilingRange {
  /** The estimate: the lowest ceiling approve accepts (micro-USD). */
  min: bigint
  /** ceiling_max_micros. */
  max: bigint
  /** The estimate rounded up to the cent, at most max. */
  default: bigint
}

export interface PlanCard {
  kind: CardKind
  /** The card can be chosen and approved. */
  choosable: boolean
  notChoosable: NotChoosable | null
  quality: QualityWord
  /** micro-USD; 0 for the local and web cards. */
  estimate: bigint
  /** A pinned offer is plan_included: the cost line adds the plan note. */
  planIncluded: boolean
  /** The hosted providers the card would use, in step order, without repeats. */
  providerIds: string[]
  /** Exactly what approve_run_plan must be given for this card. */
  pins: PinInput[]
  /** The spending limit's range: the cloud card only, and only when it can be chosen. */
  ceiling: CeilingRange | null
  /** ceiling_max_micros, for the line of a card whose estimate is over it. */
  ceilingMax: bigint
}

export interface PlanCards {
  /** The shown cards, in the design's order (local, api, web). */
  cards: PlanCard[]
  preselected: CardKind | null
  /** Local is not strong enough: show the note. `can_use` when the local card can still be
   *  chosen (an unmeasured model), `cannot` when it cannot. */
  weak: 'can_use' | 'cannot' | null
}

const BAR_RANK: Record<string, number> = { below_basic: 0, basic: 1, standard: 2, high: 3 }

/** The quality word of one offer's attained bar. */
export function qualityOf(attainedBar: string | null): QualityWord {
  if (attainedBar === null || !(attainedBar in BAR_RANK)) return 'unmeasured'
  return BAR_RANK[attainedBar] >= BAR_RANK.standard ? 'good' : 'basic'
}

/** The worst quality of several: any unmeasured step makes the card unmeasured. */
function worst(words: QualityWord[]): QualityWord {
  if (words.length === 0 || words.includes('unmeasured')) return 'unmeasured'
  return words.includes('basic') ? 'basic' : 'good'
}

function resolverPickedLocal(step: PlanStepView): boolean {
  return step.answer.kind === 'selected' && step.answer.subject === 'local'
}

/** The offer the resolver picked, when it is among the offers. */
function resolverOffer(step: PlanStepView): OfferView | undefined {
  const a = step.answer
  if (a.kind !== 'selected') return undefined
  return step.offers.find(
    (o) => o.subject === a.subject && o.model_id === a.model_id && o.provider_id === (a.provider_id ?? ''),
  )
}

function pinOf(step: PlanStepView, offer: OfferView): PinInput {
  return {
    action_id: step.action_id,
    strategy: offer.strategy,
    provider_id: offer.provider_id,
    model_id: offer.model_id,
  }
}

function firstSelectable(step: PlanStepView, strategy: string): OfferView | undefined {
  return step.offers.find((o) => o.strategy === strategy && o.selectable)
}

/** The local side of one step: no pin (the resolver's own local pick), a pin of an
 *  unmeasured local model, or why it cannot run locally. */
type LocalStep =
  | { ok: true; pin: PinInput | null; quality: QualityWord }
  | { ok: false; why: 'below_bar' | 'no_local' }

function localStep(step: PlanStepView): LocalStep {
  if (resolverPickedLocal(step)) {
    return { ok: true, pin: null, quality: qualityOf(resolverOffer(step)?.attained_bar ?? null) }
  }
  const unmeasured = firstSelectable(step, 'local_unmeasured')
  if (unmeasured) return { ok: true, pin: pinOf(step, unmeasured), quality: 'unmeasured' }
  const below = step.offers.find((o) => o.subject === 'local' && o.not_selectable_reason === 'below_bar')
  return below ? { ok: false, why: 'below_bar' } : { ok: false, why: 'no_local' }
}

/** The quality a local card shows when it cannot be chosen: its below-bar model's bar. */
function belowBarQuality(steps: PlanStepView[]): QualityWord {
  const bars = steps.flatMap((s) =>
    s.offers.filter((o) => o.subject === 'local' && o.attained_bar !== null).map((o) => qualityOf(o.attained_bar)),
  )
  return bars.length === 0 ? 'unmeasured' : worst(bars)
}

function localCard(plan: RunPlanView): PlanCard {
  const parts = plan.steps.map(localStep)
  const failed = parts.find((p) => !p.ok)
  if (plan.steps.length === 0 || failed) {
    const why = failed && !failed.ok ? failed.why : 'no_local'
    return {
      kind: 'local',
      choosable: false,
      notChoosable: why,
      quality: why === 'below_bar' ? belowBarQuality(plan.steps) : 'unmeasured',
      estimate: 0n,
      planIncluded: false,
      providerIds: [],
      pins: [],
      ceiling: null,
      ceilingMax: 0n,
    }
  }
  const ok = parts.filter((p): p is Extract<LocalStep, { ok: true }> => p.ok)
  const pins = ok.flatMap((p) => (p.pin ? [p.pin] : []))
  return {
    kind: 'local',
    choosable: true,
    notChoosable: null,
    quality: worst(ok.map((p) => p.quality)),
    // A local model's estimate is its offer's own (normally 0); the approval's ceiling
    // is this amount, so the backend's ceiling-below-estimate check always passes.
    estimate: pinnedEstimate(plan.steps, pins),
    planIncluded: false,
    providerIds: [],
    pins,
    ceiling: null,
    ceilingMax: 0n,
  }
}

/** The sum of the pinned offers' estimates. */
function pinnedEstimate(steps: PlanStepView[], pins: PinInput[]): bigint {
  let sum = 0n
  for (const pin of pins) {
    const offer = steps
      .find((s) => s.action_id === pin.action_id)
      ?.offers.find((o) => o.strategy === pin.strategy && o.provider_id === pin.provider_id && o.model_id === pin.model_id)
    sum += microsOf(offer?.est_cost_micros) ?? 0n
  }
  return sum
}

function apiListed(plan: RunPlanView): boolean {
  return plan.strategies.some((s) => s.kind === 'paid_api' && s.listed)
}

function apiCard(plan: RunPlanView): PlanCard {
  const pins: PinInput[] = []
  const providerIds: string[] = []
  const qualities: QualityWord[] = []
  let planIncluded = false
  let uncovered = false
  for (const step of plan.steps) {
    const paid = firstSelectable(step, 'paid_api')
    if (paid) {
      pins.push(pinOf(step, paid))
      if (!providerIds.includes(paid.provider_id)) providerIds.push(paid.provider_id)
      qualities.push(qualityOf(paid.attained_bar))
      planIncluded ||= paid.cost_tier === 'plan_included'
      continue
    }
    // D8 A: a step with no cloud offer stays local.
    const local = localStep(step)
    if (local.ok) {
      if (local.pin) pins.push(local.pin)
      qualities.push(local.quality)
    } else {
      uncovered = true
    }
  }
  // A selectable offer always has an estimate (run_plan.rs offer_for).
  const estimate = pinnedEstimate(plan.steps, pins)
  const max = microsOf(plan.ceiling_max_micros) ?? 0n
  const overMax = estimate > max
  const notChoosable: NotChoosable | null = uncovered ? 'step_uncovered' : overMax ? 'over_max' : null
  const rounded = roundUpToCent(estimate)
  return {
    kind: 'api',
    choosable: notChoosable === null,
    notChoosable,
    quality: worst(qualities),
    estimate,
    planIncluded,
    providerIds,
    pins,
    ceiling: overMax ? null : { min: estimate, max, default: rounded > max ? max : rounded },
    ceilingMax: max,
  }
}

function webListed(plan: RunPlanView): boolean {
  return plan.handoff_listed || plan.alternatives.some((a) => a.strategy === 'manual_handoff')
}

function webCard(): PlanCard {
  return {
    kind: 'web',
    choosable: false,
    notChoosable: 'not_here',
    quality: 'unmeasured',
    estimate: 0n,
    planIncluded: false,
    providerIds: [],
    pins: [],
    ceiling: null,
    ceilingMax: 0n,
  }
}

/** The cards of one plan, the preselection and the too-weak note. */
export function planCards(plan: RunPlanView): PlanCards {
  const local = localCard(plan)
  const cards: PlanCard[] = [local]
  if (apiListed(plan)) cards.push(apiCard(plan))
  if (webListed(plan)) cards.push(webCard())
  const everyStepLocal = plan.steps.length > 0 && plan.steps.every(resolverPickedLocal)
  const tooWeak = plan.strategies.some((s) => s.kind === 'local' && !s.listed && s.reason === 'too_weak')
  return {
    cards,
    preselected: everyStepLocal && local.choosable ? 'local' : null,
    weak: tooWeak ? (local.choosable ? 'can_use' : 'cannot') : null,
  }
}

/** What the user has chosen and typed on the screen, and the plan it was for. */
export interface PlanChoice {
  planKey: string
  chosen: CardKind | null
  ceilingText: string
}

/** The choice to show for `plan` (items.id=952). `previous` is kept, the same object,
 *  while the plan is the same in content: sending an approval, its failure and a re-read
 *  that finds nothing new change neither the card nor the typed limit. A plan that
 *  differs starts from its own preselection and default limit, so no figure chosen for
 *  another plan is carried into it. `autoLocal` preselects a choosable local card. */
export function choiceFor(previous: PlanChoice | null, plan: RunPlanView, autoLocal: boolean): PlanChoice {
  const planKey = JSON.stringify([autoLocal, plan])
  if (previous?.planKey === planKey) return previous
  const cards = planCards(plan)
  const api = cards.cards.find((c) => c.kind === 'api')
  return {
    planKey,
    chosen: autoLocal && cards.cards[0].choosable ? 'local' : cards.preselected,
    ceilingText: api?.ceiling ? inputUsd(api.ceiling.default) : '',
  }
}

/** Whether a ceiling the user set is allowed for this card. */
export function ceilingCheck(card: PlanCard, ceiling: bigint | null): 'ok' | 'not_a_number' | 'too_low' | 'too_high' {
  if (card.ceiling === null) return 'ok'
  if (ceiling === null) return 'not_a_number'
  if (ceiling < card.ceiling.min) return 'too_low'
  if (ceiling > card.ceiling.max) return 'too_high'
  return 'ok'
}

/** Where the approval goes: a chat (context_key) or a run with no chat (plan_token). */
export type ApprovalTarget =
  | { personaId: string; contextKey: string }
  | { personaId: string; planToken: string }

/** The approve_run_plan request for a chosen card. A card with no spending limit (the
 *  local card) sends its own estimate, normally 0: it spends nothing, and the gate stops
 *  any metered step it would reach. */
export function approvalRequest(
  plan: RunPlanView,
  card: PlanCard,
  ceiling: bigint,
  target: ApprovalTarget,
): ApproveRunPlanRequest {
  return {
    persona_id: target.personaId,
    context_key: 'contextKey' in target ? target.contextKey : null,
    plan_token: 'planToken' in target ? target.planToken : null,
    focus_id: plan.focus_id,
    digest: plan.digest,
    ceiling_micros: (card.ceiling === null ? card.estimate : ceiling).toString(),
    choices: card.pins,
  }
}

/** The chip a card shows (S3, standing rule 18): it follows the provider, never the
 *  strategy. The local card shows the neutral Local model chip; the cloud card shows the
 *  privacy level of its provider, the least private one when it uses several; no chip
 *  when a provider has no level or was not found (never a guessed one). */
export type CardChip = { kind: 'local_model' } | { kind: 'level'; level: PrivacyGuardianDefaultLevel } | null

const LEVEL_RANK: Record<PrivacyGuardianDefaultLevel, number> = { low: 0, medium: 1, high: 2 }

export function cardChip(card: PlanCard, facts: PlanProviderFact[]): CardChip {
  if (card.kind === 'local') return { kind: 'local_model' }
  if (card.kind === 'web' || card.providerIds.length === 0) return null
  let level: PrivacyGuardianDefaultLevel | null = null
  for (const id of card.providerIds) {
    const fact = facts.find((f) => f.provider_id === id)
    if (!fact || fact.is_local || fact.privacy_level === null) return null
    if (level === null || LEVEL_RANK[fact.privacy_level] > LEVEL_RANK[level]) level = fact.privacy_level
  }
  return level === null ? null : { kind: 'level', level }
}

/** The display names of the card's providers; a provider that was not found has none
 *  (the screen shows its id-free fallback, never the id: PLAN_904 R5). */
export function providerNames(card: PlanCard, facts: PlanProviderFact[]): { names: string[]; missing: boolean } {
  const names: string[] = []
  let missing = false
  for (const id of card.providerIds) {
    const fact = facts.find((f) => f.provider_id === id)
    if (fact && fact.display_name.trim() !== '') names.push(fact.display_name)
    else missing = true
  }
  return { names, missing }
}
