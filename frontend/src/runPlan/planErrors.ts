// The error text of the run plan commands (items.id=904). No React: covered by
// planStops.test.ts, which checks this list against ERROR_CODES in
// src-tauri/src/commands/run_plan.rs and commands/plan_provider_facts.rs.
import type { TFunction } from 'i18next'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'

/** ERROR_CODES of commands/run_plan.rs (Group 39). Keep in sync by hand. */
export const PLAN_ERROR_CODES = [
  'persona_not_found',
  'invalid_focus_id',
  'invalid_context_key',
  'invalid_plan_token',
  'invalid_run_id',
  'no_plan',
  'plan_changed',
  'invalid_choice',
  'invalid_ceiling',
  'plan_too_many_paths',
  'plan_unavailable',
] as const

export type PlanErrorCode = (typeof PLAN_ERROR_CODES)[number]

export function isPlanErrorCode(code: string): code is PlanErrorCode {
  return (PLAN_ERROR_CODES as readonly string[]).includes(code)
}

/** The text of a run plan command's error: its plan.error key, or the app's shared
 *  error text for anything else (a session or lease error). */
export function planErrorText(code: string, t: TFunction): string {
  return isPlanErrorCode(code) ? t(`plan.error.${code}`) : sharedErrorText(t, code)
}
