// items.id=952 (decisions.id=964): one review answer per fact. The Privacy Guardian
// modal shows one ROW per fact_key: every span with the same fact_key is an
// OCCURRENCE of one group, answered once, and the answer is sent back as one
// ElementDecision per occurrence with that occurrence's own span_id (so the server's
// per-span rules and the one-row-per-occurrence audit log stay as they are). A span
// with no fact_key is a group of its own, unless the server marked it same_as
// (items.id=1087: one high-risk detail standing twice; one answer, never
// remembered). Grouping is the frontend's alone (D4 A,
// built on recommendation): the server still applies its rule to each span, so a
// stale or forged client cannot widen an answer (since the items.id=952 follow-up L2
// the server's edit check also reads the stored and the brace-cleaned form of a value
// as one, so one edit sent for both cannot carry either).
//
// A group allows only what EVERY occurrence allows, and sits in the most cautious
// section any of its occurrences is in. A plain .ts module so its test runs on
// Node's type stripping, as spanAnswers.ts does.

import type { ElementDecision, ElementDecisionKind } from './consentDecisions.ts'
import { allowedOf, carriesValue, rememberChoiceFor, type RememberFor, type SpanAllowedAnswers } from './spanAnswers.ts'
import type { ReviewTier } from './reviewSections.ts'

export interface GroupableSpan {
  span_id: string
  category: string
  original_text: string
  suggestion: string | null
  review_tier: ReviewTier
  fact_key: string | null
  /** items.id=1087: spans of one review with the same value. */
  same_as?: string | null
  allowed?: SpanAllowedAnswers
}

export interface ReviewGroup<T extends GroupableSpan> {
  /** The first occurrence's span_id: the row's key. */
  id: string
  fact_key: string | null
  /** In payload order; at least one. */
  occurrences: T[]
  /** What every occurrence allows (AND of release and standing_release). */
  allowed: SpanAllowedAnswers
  /** The most cautious tier among the occurrences (high, then medium, then low). */
  tier: ReviewTier
  /** The span the row shows: the first occurrence, carrying the group's id, allowed
   *  answers and tier, so the modal's row and cell code reads it like any span. */
  span: T
}

const CAUTION: Record<ReviewTier, number> = { low: 0, medium: 1, high: 2 }

/** Groups in the order of each group's first occurrence. */
/** What puts two spans in one row. */
function groupKey(span: GroupableSpan): string | null {
  if (span.fact_key !== null) return `fact:${span.fact_key}`
  return span.same_as ? `same:${span.same_as}` : null
}

export function groupByFactKey<T extends GroupableSpan>(spans: T[]): ReviewGroup<T>[] {
  const groups: ReviewGroup<T>[] = []
  const byKey = new Map<string, ReviewGroup<T>>()
  for (const span of spans) {
    const key = groupKey(span)
    const existing = key === null ? undefined : byKey.get(key)
    if (existing) {
      existing.occurrences.push(span)
      const a = allowedOf(span)
      existing.allowed = {
        release: existing.allowed.release && a.release,
        standing_release: existing.allowed.standing_release && a.standing_release,
      }
      if (CAUTION[span.review_tier] > CAUTION[existing.tier]) existing.tier = span.review_tier
      existing.span = { ...existing.span, allowed: existing.allowed, review_tier: existing.tier }
      continue
    }
    const allowed = { ...allowedOf(span) }
    const group: ReviewGroup<T> = {
      id: span.span_id,
      fact_key: span.fact_key,
      occurrences: [span],
      allowed,
      tier: span.review_tier,
      span: { ...span, allowed, review_tier: span.review_tier },
    }
    groups.push(group)
    if (key !== null) byKey.set(key, group)
  }
  return groups
}

/** A generalization that carries the original text of ANY occurrence (each
 *  compared case-insensitively and in either brace form, spanAnswers.carriesValue)
 *  where the group allows no release: the server would remove that occurrence instead
 *  (the rule of spanAnswers.editCarriesOriginal, applied per occurrence). */
export function editCarriesOriginalAny<T extends GroupableSpan>(
  group: ReviewGroup<T>,
  text: string,
): boolean {
  if (group.allowed.release) return false
  return group.occurrences.some((o) => carriesValue(text, o.original_text))
}

export interface GroupAnswer {
  decision: ElementDecisionKind | null
  editedText: string | null
  saveForPersona: boolean
  rememberFor: RememberFor
}

/** One answer for a group, as one ElementDecision per occurrence with its own
 *  span_id, category, fact_key and suggestion. An edited generalization is the same
 *  text for every occurrence. "Remember" is sent per occurrence under the span rule
 *  (rememberChoiceFor), so only with a fact key. An unanswered row is keep_private. */
export function expandGroupDecision<T extends GroupableSpan>(
  group: ReviewGroup<T>,
  answer: GroupAnswer,
): ElementDecision[] {
  const decision = answer.decision ?? 'keep_private'
  return group.occurrences.map((o) => ({
    span_id: o.span_id,
    decision,
    suggestion_text: o.suggestion,
    user_modified_text: answer.editedText,
    category: o.category,
    fact_key: o.fact_key,
    // The group's allowed answers, not the occurrence's own: a remembered release is
    // offered only when every occurrence may remember one.
    remember: rememberChoiceFor(
      { ...o, allowed: group.allowed },
      decision,
      answer.saveForPersona,
      answer.rememberFor,
    ),
  }))
}

/** The review's progress line: how many of the High section's ROWS (groups, not
 *  occurrences) have a valid answer, out of how many. */
export function highProgress<T extends GroupableSpan>(
  groups: ReviewGroup<T>[],
  answered: (group: ReviewGroup<T>) => boolean,
): { count: number; total: number } {
  const high = groups.filter((g) => g.tier === 'high')
  return { count: high.filter(answered).length, total: high.length }
}

/** What makes a review the same review (items.id=952): the run and everything about
 *  its spans that the rows are built from or show. A payload object that is new but
 *  says the same is the same review. The context line is not part of it. */
export function reviewIdentity(payload: { focus_run_id: string; spans: GroupableSpan[] }): string {
  return JSON.stringify([
    payload.focus_run_id,
    payload.spans.map((s) => {
      const allowed = allowedOf(s)
      return [
        s.span_id,
        s.category,
        s.original_text,
        s.suggestion,
        s.review_tier,
        s.fact_key,
        s.same_as ?? null,
        allowed.release,
        allowed.standing_release,
      ]
    }),
  ])
}

/** The modal's answers, with the review they were given for. */
export interface ReviewRows<R> {
  review: string | null
  rows: Record<string, R>
}

/** The rows for the payload on screen: the user's answers for the same review (the
 *  very object `previous`, so nothing redraws), else one fresh row per group from
 *  the group's tier. A redraw never changes an answer the user gave. */
export function rowsForReview<R>(
  previous: ReviewRows<R>,
  payload: { focus_run_id: string; spans: GroupableSpan[] },
  fresh: (tier: ReviewTier) => R,
): ReviewRows<R> {
  const review = reviewIdentity(payload)
  if (previous.review === review) return previous
  const rows: Record<string, R> = {}
  for (const group of groupByFactKey(payload.spans)) rows[group.id] = fresh(group.tier)
  return { review, rows }
}
