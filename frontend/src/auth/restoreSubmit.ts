// items.id=696 (task 227 (c), and Jason's ruling of 2027-01-01 21:12): what a
// submit of the restore-access form, or of the interrupted-change form's cancel
// with the phrase, does with the 24 words. Pure; covered by restoreSubmit.test.ts.
//
// Both passwords are cleared on every submit. The words stay while the person
// can still use them to go on:
//   - the form finds the new password wrong (empty, too short, not the same
//     twice), or the words wrong (count or characters): caught before anything
//     is sent;
//   - the backend answers that the words do not open the account
//     (invalid_credentials: one code for a wrong phrase and an unknown account)
//     or are not a recovery phrase (phrase_invalid).
// They are cleared on success, on Back, on a cancelled finish-or-stop prompt
// and after any other answer. Nothing here stores, logs or copies them.

import type { KeyRotationError } from '../bindings.ts'
import { validateNewPassword, type NewPasswordProblem } from './passwordRules.ts'
import { looksLikePhrase } from './recoveryWords.ts'

export type RestoreSubmit =
  | { kind: 'send' }
  | { kind: 'phrase_invalid' }
  | { kind: 'password'; problem: NewPasswordProblem }

/** The outcome of a submit. The phrase is judged first, as before. No outcome
 *  clears the words: a mistake the form catches keeps them, and a submit that
 *  is sent keeps them until the answer (keepsWordsAfterAnswer). */
export function restoreSubmit(phrase: string, next: string, confirm: string): RestoreSubmit {
  if (!looksLikePhrase(phrase)) return { kind: 'phrase_invalid' }
  const problem = validateNewPassword(next, confirm)
  return problem === null ? { kind: 'send' } : { kind: 'password', problem }
}

/** The backend's answers after which the words stay. */
export const KEEP_WORDS_CODES = ['invalid_credentials', 'phrase_invalid'] as const

/** Whether the words stay after the backend's answer. `null`: the person
 *  cancelled the finish-or-stop prompt, and nothing was sent. */
export function keepsWordsAfterAnswer(
  result: { status: 'ok' } | { status: 'error'; error: Pick<KeyRotationError, 'code'> } | null,
): boolean {
  if (result === null || result.status === 'ok') return false
  return (KEEP_WORDS_CODES as readonly string[]).includes(result.error.code)
}
