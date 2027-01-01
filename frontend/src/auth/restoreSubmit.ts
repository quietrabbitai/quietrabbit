// items.id=696 (task 227 (c)): what a submit of the restore-access form does with
// what was typed. Pure; covered by restoreSubmit.test.ts.
//
// The three secret fields are cleared on every submit, with ONE exception: when
// the phrase looks right and only the new password is wrong (empty, too short,
// not the same twice), the mistake is caught here, before anything is sent, and
// the 24 words stay in the form so that the person does not type them again.
// Both passwords are still cleared. Every submit that reaches the backend, and
// every other mistake, clears the words too. Nothing here stores, logs or
// copies them.

import { validateNewPassword, type NewPasswordProblem } from './passwordRules.ts'
import { looksLikePhrase } from './recoveryWords.ts'

export type RestoreSubmit =
  | { kind: 'send' }
  | { kind: 'phrase_invalid' }
  | { kind: 'password'; problem: NewPasswordProblem }

/** The outcome of a submit. The phrase is judged first, as before. */
export function restoreSubmit(phrase: string, next: string, confirm: string): RestoreSubmit {
  if (!looksLikePhrase(phrase)) return { kind: 'phrase_invalid' }
  const problem = validateNewPassword(next, confirm)
  return problem === null ? { kind: 'send' } : { kind: 'password', problem }
}

/** Whether the words stay in the form after this submit. */
export function keepsWords(outcome: RestoreSubmit): boolean {
  return outcome.kind === 'password'
}
