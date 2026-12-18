// The Focus screen's state (items.id=902 step 1, FOCUS_SCREEN_DESIGN_ITEM506 section 4).
// No React, no Tauri, so a plain node test covers it (focusScreenState.test.ts).
//
// One function of what the backend says, never a second copy of its rules:
//   * the launch state (get_launch_state) says what is asked, answered and whether
//     the chat is one-time;
//   * the plan (items.id=904's useRunPlan / send answer) says whether a plan is
//     required or approved;
//   * the newest run-status-update of this chat's run says whether it is working,
//     waiting on the user or done.
// The screen shows exactly one of five states. Set up is also where a Focus with
// no question starts: its chat entry is the whole set-up.
import type { LaunchQuestionView, LaunchState } from '../bindings.ts'

export type FocusScreenKind = 'set_up' | 'plan' | 'working' | 'needs_you' | 'done'

/** The run statuses lifecycle.rs emits (run-status-update). */
export type RunStatusValue =
  | 'running'
  | 'awaiting_user'
  | 'awaiting_feedback'
  | 'awaiting_schedule'
  | 'complete'
  | 'failed'
  | 'cancelled'

export interface FocusScreenInput {
  /** The Focus's questions (get_focus_launch_config), [] for none. */
  questions: readonly Pick<LaunchQuestionView, 'id' | 'asked'>[]
  /** get_launch_state for this chat, null while it loads. */
  launch: Pick<LaunchState, 'one_time_chat' | 'defaults_apply' | 'questions'> | null
  /** A send came back plan_required and no plan is approved yet. */
  planRequired: boolean
  /** The chat has an approved plan (the chip shows). */
  planApproved: boolean
  /** The newest status of this chat's current run, null when no run started. */
  runStatus: string | null
  /** Items waiting in the needs-you tray (911 and 912 fill it; 0 until then). */
  trayCount: number
}

export interface FocusScreenView {
  kind: FocusScreenKind
  /** Show the launch questions (asked ones only; a preset is never shown). */
  showQuestions: boolean
  /** The questions can be saved (not a one-time chat). */
  canSubmitAnswers: boolean
  /** Say that the Focus defaults apply (one-time chat, nothing stored before). */
  defaultsApply: boolean
  /** A stored answer is no longer an option: ask it again before a run. */
  staleAnswer: boolean
  /** Show the approval chip. */
  showApprovedChip: boolean
}

const WAITING: readonly string[] = ['awaiting_user', 'awaiting_feedback', 'awaiting_schedule']

/** A status this build does not know counts as working: the screen keeps the
 *  chat and the trail, and never claims the run is done. */
export function focusScreenView(input: FocusScreenInput): FocusScreenView {
  const asked = input.questions.filter((q) => q.asked)
  const oneTime = input.launch?.one_time_chat ?? false
  const staleAnswer = input.launch?.questions.some((q) => q.stale) ?? false
  const base = {
    showQuestions: asked.length > 0,
    canSubmitAnswers: asked.length > 0 && !oneTime,
    defaultsApply: input.launch?.defaults_apply ?? false,
    staleAnswer,
    showApprovedChip: input.planApproved,
  }
  return { ...base, kind: kindOf(input) }
}

function kindOf(input: FocusScreenInput): FocusScreenKind {
  const status = input.runStatus
  if (status === null || status === 'failed' || status === 'cancelled') {
    // No run, or the last one ended without output: back to set up, unless a
    // send is waiting on a plan.
    return input.planRequired && !input.planApproved ? 'plan' : 'set_up'
  }
  if (status === 'complete') return 'done'
  if (WAITING.includes(status) || input.trayCount > 0) return 'needs_you'
  return 'working'
}
