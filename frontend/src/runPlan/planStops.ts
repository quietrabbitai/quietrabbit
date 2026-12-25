// The stop notice of a parked run (items.id=904, design S6 and copy table C of
// STRATEGY_REVIEW_DESIGN_ITEM900). No React: covered by planStops.test.ts.
//
// The run status event carries the park's registered code (RunStatusPayload.park_code,
// spend/codes.rs) on the awaiting_user emit that follows a park. This maps the code to
// its notice: "Nothing was sent." first (a refusal puts its reason first), one sentence of
// reason, then at most two actions. A code this build does not know shows a generic
// notice; the code itself is never shown.
//
// A refusal does not park (the decline cancels the run, commands/step_review.rs), so
// step_review.refused is mapped for completeness only.
import type { TFunction } from 'i18next'

/** Every park code a run can stop with (spend/codes.rs, the four park families of
 *  conductor/run_park.rs). Keep in sync by hand; planStops.test.ts reads codes.rs. */
export const PARK_CODES = [
  'resolver.too_weak',
  'resolver.no_candidate',
  'plan.exceeded',
  'step_review.required',
  'step_review.privacy_filter_unavailable',
  'step_review.blocked',
  'step_review.refused',
  'step_review.too_long',
  'promotion.sensitive_blocked',
] as const

export type ParkCode = (typeof PARK_CODES)[number]

/** What the notice offers. `local` writes it on this computer (approve the local card,
 *  then resume_run); `retry` is resume_run; `choose` opens the plan again. */
export type StopAction = 'local' | 'retry' | 'choose'

/** The spend gate's block codes (spend/codes.rs). They park a run too, and the notice
 *  shows them with its generic lines. Kept in sync by planStops.test.ts. */
export const SPEND_BLOCK_CODES = [
  'spend_block.consent_required',
  'spend_block.reconsent_required',
  'spend_block.price_increased',
  'spend_block.price_unknown',
  'spend_block.cap_required',
  'spend_block.limit_reached',
  'spend_block.budget_approval_required',
  'spend_block.rate_limited_long_wait',
  'spend_block.ledger_unavailable',
  'spend_block.model_retired',
  'spend_block.model_unavailable',
  'spend_block.model_output_limit_required',
] as const

const STOP_CODES: ReadonlySet<string> = new Set<string>([...PARK_CODES, ...SPEND_BLOCK_CODES])

/** A reply row that holds only a park or spend code (items.id=1068): the backend saves a
 *  parked step's failure text into the reply, and that text is the code. It takes an
 *  error row whose whole content is a known code; a real reply that mentions one, or is
 *  one, is not an error row and is shown. */
export function isStopCodeReply(m: { sender: string; is_error: boolean; content: string }): boolean {
  return m.sender === 'assistant' && m.is_error && STOP_CODES.has(m.content)
}

/** What stands in for such a row: nothing for the run whose notice is on screen, else
 *  "That reply didn't finish.". Null: not such a row, show it as it is. */
export function stopCodeReplyText(
  m: { sender: string; is_error: boolean; content: string; focus_run_id: string | null },
  noticedRunId: string | null,
): 'blank' | 'didNotFinish' | null {
  if (!isStopCodeReply(m)) return null
  return noticedRunId !== null && m.focus_run_id === noticedRunId ? 'blank' : 'didNotFinish'
}

export function isParkCode(code: string | null | undefined): code is ParkCode {
  return typeof code === 'string' && (PARK_CODES as readonly string[]).includes(code)
}

/** Whether table C offers writing on this computer for this code. It is shown only
 *  where it can help (parkedRun.ts localCanHelp). */
export function mayOfferLocal(code: string): boolean {
  return tableActions(code).includes('local')
}

/** The actions of a code, in the order shown (table C; the plan and resolver stops open
 *  the plan again). A code this build does not know offers Try again only. `local` is
 *  offered only when `localHelps` (items.id=1068): it changes a model-block step only. */
export function stopActions(code: string, localHelps = false): StopAction[] {
  return tableActions(code).filter((a) => a !== 'local' || localHelps)
}

function tableActions(code: string): StopAction[] {
  switch (code) {
    case 'step_review.privacy_filter_unavailable':
      return ['local', 'retry']
    case 'step_review.blocked':
      return ['retry', 'local']
    case 'step_review.refused':
      return ['local']
    case 'plan.exceeded':
    case 'resolver.too_weak':
      return ['choose']
    // The review opens by itself (StepReviewHost pulls it on awaiting_user); the other
    // three keep the copy items.id=934 and 952 set, which names no action.
    case 'step_review.required':
    case 'step_review.too_long':
    case 'promotion.sensitive_blocked':
    case 'resolver.no_candidate':
      return []
    default:
      return ['retry']
  }
}

/** Whether a park ends the pane's "writing" state for the run it is tracking. Every
 *  park does but step_review.required: that review opens by itself and its answer
 *  resumes the same run (resume_run from StepReviewHost), whose reply the pane must
 *  still pick up. A park that carries crisis resources keeps them on screen: the caller
 *  checks that, not this. */
export function parkEndsWriting(code: string): boolean {
  return code !== 'step_review.required'
}

export interface StopNoticeText {
  /** The two lines, in the order shown. */
  lines: [string, string]
}

/** The two lines of a code's notice. */
export function stopNoticeText(code: string, t: TFunction): StopNoticeText {
  const nothing = t('runStop.nothingSent')
  switch (code) {
    case 'step_review.required':
      return { lines: [nothing, t('step_review.stop.required')] }
    case 'step_review.privacy_filter_unavailable':
      return { lines: [nothing, t('step_review.stop.privacy_filter_unavailable')] }
    case 'step_review.blocked':
      return { lines: [nothing, t('step_review.stop.blocked')] }
    case 'step_review.refused':
      // Table C: the user's own refusal leads.
      return { lines: [t('step_review.stop.refused'), nothing] }
    case 'step_review.too_long':
      return { lines: [nothing, t('step_review.stop.too_long')] }
    case 'promotion.sensitive_blocked':
      return { lines: [nothing, t('promotion.stop.sensitive_blocked')] }
    case 'plan.exceeded':
      return { lines: [nothing, t('plan.stop.exceeded')] }
    case 'resolver.too_weak':
      return { lines: [nothing, t('resolver.stop.too_weak')] }
    case 'resolver.no_candidate':
      return { lines: [nothing, t('resolver.stop.no_candidate')] }
    default:
      // Not "Nothing was sent.": an unknown stop is not known to be before a send.
      return { lines: [t('runStop.generic'), t('runStop.genericHelp')] }
  }
}

export function stopActionLabel(action: StopAction, t: TFunction): string {
  switch (action) {
    case 'local':
      return t('runStop.action.local')
    case 'retry':
      return t('runStop.action.retry')
    case 'choose':
      return t('runStop.action.choose')
  }
}
