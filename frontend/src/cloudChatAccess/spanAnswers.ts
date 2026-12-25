// items.id=924: what the Privacy Guardian modal OFFERS for a span, from the answers
// the server says it allows (allowed_answers.rs, AllowedAnswers on each span). DISPLAY
// ONLY: the server applies the same rule to whatever is sent (a release it does not
// allow is removed, a generalization carrying the original counts as keep private, a
// remembered release of a span without standing_release is asked again), so a stale or
// edited client cannot widen it. A plain .ts module so its test runs on Node's type
// stripping, as consentDecisions.ts does.
//
// A span without `allowed` (the copy review's consent_request payload, every span the
// Privacy Filter found) allows every answer.

export interface SpanAllowedAnswers {
  release: boolean
  standing_release: boolean
}

export const ALL_ANSWERS: SpanAllowedAnswers = { release: true, standing_release: true }

interface SpanLike {
  original_text: string
  fact_key: string | null
  allowed?: SpanAllowedAnswers
}

export function allowedOf(span: SpanLike): SpanAllowedAnswers {
  return span.allowed ?? ALL_ANSWERS
}

/** The "Release original" cell is offered. */
export function releaseAvailable(span: SpanLike): boolean {
  return allowedOf(span).release
}

/** "Remember this decision" may be ticked for a release (a remembered release of a
 *  span without standing_release is never applied: a span the server restricts to a
 *  live release, as an access-credential field is; the serial number is no longer one,
 *  decisions.id=956). */
export function rememberReleaseAvailable(span: SpanLike): boolean {
  const a = allowedOf(span)
  return a.release && a.standing_release
}

/** items.id=952 follow-up L2: text in the one form the edit check compares, as the
 *  server's allowed_answers does (seeding::clean): braces become parentheses, NUL a
 *  space, trimmed, lower case. The stored form of a device value and its brace-cleaned
 *  form (one fact_key) then read as one value. */
export function checkForm(text: string): string {
  return text.replaceAll('{', '(').replaceAll('}', ')').replaceAll('\u0000', ' ').trim().toLowerCase()
}

/** True when `text` carries `original` in any form the check compares. */
export function carriesValue(text: string, original: string): boolean {
  const o = checkForm(original)
  return o.length > 0 && checkForm(text).includes(o)
}

/** A generalization whose text carries the original, case-insensitively and in either
 *  brace form, where no release is allowed: the server would remove the span instead
 *  (the same rule as allowed_answers::permitted). */
export function editCarriesOriginal(span: SpanLike, text: string): boolean {
  return !releaseAvailable(span) && carriesValue(text, span.original_text)
}

/** A span has something to remember: a fact key that is not a joined span's
 *  (items.id=1089; gate3::JOINED_KEY_PREFIX, keep in sync by hand). */
export function canRemember(span: { fact_key: string | null }): boolean {
  return span.fact_key !== null && !span.fact_key.startsWith('joined:')
}

/** Who a remembered release is for. Keep private counts everywhere whatever is
 *  chosen, and a copy review saves for copies only: the server decides both. */
export type RememberFor = 'this' | 'all'

export type RememberChoice = 'no' | RememberFor

/** The `remember` value sent for a span: 'no' without a fact key, unticked, or for a
 *  release the span may not remember. */
export function rememberChoiceFor(
  span: SpanLike,
  decision: 'generalize' | 'keep_private' | 'release_original',
  ticked: boolean,
  rememberFor: RememberFor,
): RememberChoice {
  if (!canRemember(span) || !ticked) return 'no'
  if (decision === 'release_original' && !rememberReleaseAvailable(span)) return 'no'
  return decision === 'keep_private' ? 'this' : rememberFor
}
