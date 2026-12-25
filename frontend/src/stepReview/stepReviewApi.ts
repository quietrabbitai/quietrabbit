// The five backend calls the step review host makes (items.id=884 stage 2), kept
// apart from the hook so each is one obvious call. Every one answers with a value,
// never throws: a rejected invoke becomes an error result.
import { commands, type PendingStepReview } from '../bindings'
import type { ElementDecision } from '../cloudChatAccess/consentDecisions'
import { reviewDeclined } from './declined'

export type Pulled =
  | { status: 'ok'; review: PendingStepReview | null }
  | { status: 'error'; error: string }

export type Done = { status: 'ok' } | { status: 'error'; error: string }

function message(e: unknown): string {
  return e instanceof Error ? e.message : String(e)
}

/** The review a run is parked on, if any (get_pending_step_review). */
export async function pullPendingReview(personaId: string, runId: string): Promise<Pulled> {
  try {
    const r = await commands.getPendingStepReview({ persona_id: personaId, run_id: runId })
    return r.status === 'ok' ? { status: 'ok', review: r.data } : { status: 'error', error: r.error }
  } catch (e) {
    return { status: 'error', error: message(e) }
  }
}

export type Listed =
  | { status: 'ok'; reviews: PendingStepReview[] }
  | { status: 'error'; error: string }

/** Every review of the persona whose run is open and waiting, oldest first
 *  (list_pending_step_reviews). Read on mount, so a review whose event was missed is
 *  found without being told which run to look at. */
export async function listPendingReviews(personaId: string): Promise<Listed> {
  try {
    const r = await commands.listPendingStepReviews(personaId)
    return r.status === 'ok' ? { status: 'ok', reviews: r.data } : { status: 'error', error: r.error }
  } catch (e) {
    return { status: 'error', error: message(e) }
  }
}

/** resume_run: asks the run to carry on from the step it parked on. */
export async function resumeParkedRun(
  personaId: string,
  runId: string,
): Promise<Done> {
  try {
    const r = await commands.resumeRun({ run_id: runId, persona_id: personaId })
    return r.status === 'ok' ? { status: 'ok' } : { status: 'error', error: r.error }
  } catch (e) {
    return { status: 'error', error: message(e) }
  }
}

/** items.id=952 (rider G3-6): a send that worked, with how many "remember this"
 *  answers could not be saved for next time (they were still used). */
export type Sent = { status: 'ok'; rememberFailed: number } | { status: 'error'; error: string }

/** The user's answers, recorded exactly as the modal built them
 *  (submit_element_consent_decision), then the run resumed. The server applies the
 *  recorded answers to the text it renders: nothing here supplies that text. */
export async function sendAnswers(
  personaId: string,
  runId: string,
  decisions: ElementDecision[],
): Promise<Sent> {
  let rememberFailed = 0
  try {
    const recorded = await commands.submitElementConsentDecision({
      run_id: runId,
      persona_id: personaId,
      decisions_json: JSON.stringify(decisions),
    })
    if (recorded.status !== 'ok') return { status: 'error', error: recorded.error }
    rememberFailed = recorded.data.remember_failed
  } catch (e) {
    return { status: 'error', error: message(e) }
  }
  const resumed = await resumeParkedRun(personaId, runId)
  return resumed.status === 'ok' ? { status: 'ok', rememberFailed } : resumed
}

/** decline_step_review: refuses the pending review and the backend cancels the run.
 *  `ok` with `false` means there was no pending review to refuse (it ended on its
 *  own), which is as good as done. */
export async function declinePendingReview(personaId: string, runId: string): Promise<Done> {
  try {
    const r = await commands.declineStepReview({ persona_id: personaId, run_id: runId })
    // false: there was nothing to refuse, so this did not cancel the run.
    if (r.status === 'ok' && r.data) reviewDeclined(runId)
    return r.status === 'ok' ? { status: 'ok' } : { status: 'error', error: r.error }
  } catch (e) {
    return { status: 'error', error: message(e) }
  }
}
