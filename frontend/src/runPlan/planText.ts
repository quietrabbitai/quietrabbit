// The words of the run plan screen (items.id=904, copy table A of
// STRATEGY_REVIEW_DESIGN_ITEM900, with the changes PLAN_904 D1 C, D2 A and Jason's cost
// wording ruling of 2026-12-18 call for). No React: covered by planCards.test.ts.
//
// Every function takes `t` and calls it with literal keys, because the i18n consistency
// test (navShell/styleAndI18nConsistency.test.ts) follows only literal t() keys within
// one file. No function here shows an id, a code or a model name.
import type { TFunction } from 'i18next'
import type { PlanProviderFact } from '../bindings.ts'
import type { CardKind, PlanCard, PlanCards } from './planCards.ts'
import { providerNames } from './planCards.ts'
import { formatUsdDown, formatUsdUp } from './planMoney.ts'

export function cardName(kind: CardKind, t: TFunction): string {
  switch (kind) {
    case 'local':
      return t('plan.local.name')
    case 'api':
      return t('plan.api.name')
    case 'web':
      return t('plan.web.name')
  }
}

/** The standing rule 18 mode line. */
export function cardMode(kind: CardKind, t: TFunction): string {
  switch (kind) {
    case 'local':
      return t('plan.local.mode')
    case 'api':
      return t('plan.api.mode')
    case 'web':
      return t('plan.web.mode')
  }
}

/** The Cost fact. The cloud card always shows the list-price estimate as an estimate. */
export function costLine(card: PlanCard, t: TFunction): string {
  switch (card.kind) {
    case 'local':
      return t('plan.local.cost')
    case 'api':
      return t('plan.cost.estimate', { amount: formatUsdUp(card.estimate) })
    case 'web':
      return t('plan.cost.web')
  }
}

/** The note a plan_included cost carries (items.id=926), or null. */
export function costNote(card: PlanCard, t: TFunction): string | null {
  return card.kind === 'api' && card.planIncluded ? t('plan.cost.plan_note') : null
}

/** The Time fact: nothing measures a step's time yet (S4). */
export function timeLine(card: PlanCard, t: TFunction): string {
  return card.kind === 'web' ? t('plan.time.web') : t('plan.time.unmeasured')
}

export function leavesLine(card: PlanCard, t: TFunction): string {
  switch (card.kind) {
    case 'local':
      return t('plan.leaves.local')
    case 'api':
      return t('plan.leaves.api')
    case 'web':
      return t('plan.leaves.web')
  }
}

/** The Quality fact (PLAN_904 D7 A). */
export function qualityLine(card: PlanCard, t: TFunction): string {
  if (card.kind === 'web') return t('plan.quality.web')
  switch (card.quality) {
    case 'good':
      return t('plan.quality.good')
    case 'basic':
      return t('plan.quality.basic')
    case 'unmeasured':
      return t('plan.quality.unmeasured')
  }
}

/** Why a card cannot be chosen, or null. */
export function notChoosableLine(card: PlanCard, t: TFunction): string | null {
  switch (card.notChoosable) {
    case null:
      return null
    case 'below_bar':
      return t('plan.local.belowBar')
    case 'no_local':
      return t('plan.local.none')
    case 'step_uncovered':
      return t('plan.api.uncovered')
    case 'over_max':
      return t('plan.api.overMax', { amount: formatUsdDown(card.ceilingMax) })
    case 'not_here':
      return t('plan.web.notHere')
  }
}

/** The line that names the cloud card's provider(s): "Uses Claude". A provider that was
 *  not found shows the id-free fallback (PLAN_904 R5). */
export function providerLine(card: PlanCard, facts: PlanProviderFact[], t: TFunction): string | null {
  if (card.kind !== 'api' || card.providerIds.length === 0) return null
  const { names, missing } = providerNames(card, facts)
  if (missing) names.push(t('plan.api.providerUnknown'))
  return t('plan.api.provider', { names: names.join(', ') })
}

/** The note when local is not strong enough (S2, with D2 A: a measured below-bar model
 *  cannot be used, so the note says so instead of "you can still use it"). */
export function weakLine(cards: PlanCards, t: TFunction): string | null {
  switch (cards.weak) {
    case null:
      return null
    case 'can_use':
      return t('plan.weak.canUse')
    case 'cannot':
      return t('plan.weak.cannot')
  }
}

/** The spending limit line (PLAN_904 D1 C: the ceiling is per run, not per document). */
export function ceilingLine(amount: bigint, t: TFunction): string {
  return t('plan.ceiling', { amount: formatUsdUp(amount) })
}

export function ceilingProblem(
  card: PlanCard,
  problem: 'ok' | 'not_a_number' | 'too_low' | 'too_high',
  t: TFunction,
): string | null {
  if (card.ceiling === null) return null
  switch (problem) {
    case 'ok':
      return null
    case 'not_a_number':
      return t('plan.ceilingInput.notANumber')
    case 'too_low':
      return t('plan.ceilingInput.tooLow', { amount: formatUsdUp(card.ceiling.min) })
    case 'too_high':
      return t('plan.ceilingInput.tooHigh', { amount: formatUsdDown(card.ceiling.max) })
  }
}

/** The notes under the approved chip: what an approval means, and for a one-time chat
 *  that it lasts only until Quiet Rabbit is closed (the memory home). */
export function approvedNotes(oneTimeChat: boolean, t: TFunction): string[] {
  const notes = [t('plan.approvedNote')]
  if (oneTimeChat) notes.push(t('plan.oneTime'))
  return notes
}

/** The chip after approval (S1): the card's name, and the limit for a paid choice. */
export function approvedLine(kind: CardKind, ceiling: bigint | null, t: TFunction): string {
  const name = cardName(kind, t)
  return ceiling !== null && ceiling > 0n
    ? t('plan.approvedPaid', { name, amount: formatUsdUp(ceiling) })
    : t('plan.approved', { name })
}
