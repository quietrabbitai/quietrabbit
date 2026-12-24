// What the screens around account creation and the recovery phrase decide
// (items.id=637). Pure: no React, no IPC, covered by firstRun.test.ts.

import type { KeyRotationError, RecoveryPhraseStatus } from '../bindings.ts'

/** What stands between a signed-in person and the app. */
export type GateView =
  /** The live recovery phrase is confirmed. */
  | 'open'
  /** The account was just made and its first phrase is still in memory. */
  | 'firstPhrase'
  /** No confirmed phrase and none to show: make a new one. */
  | 'newPhrase'

export function gateView(status: RecoveryPhraseStatus): GateView {
  if (status.confirmed) return 'open'
  return status.first_phrase_available ? 'firstPhrase' : 'newPhrase'
}

/** Wrong word checks before the words are shown again. Nothing is locked. */
export const TRIES_BEFORE_SHOWING_AGAIN = 3

export function afterWrongWords(triesSoFar: number): { tries: number; showAgain: boolean } {
  const tries = triesSoFar + 1
  return tries >= TRIES_BEFORE_SHOWING_AGAIN
    ? { tries: 0, showAgain: true }
    : { tries, showAgain: false }
}

/** Answers to the new-phrase change that mean it could not be made. Only after
 *  one of these may the person open the app without a phrase, for this session.
 *  A wrong password or wrong words is the person's to correct, not a refusal. */
const REFUSALS: ReadonlySet<KeyRotationError['code']> = new Set<KeyRotationError['code']>([
  'attempt_not_saved',
  'busy',
  'data_damaged',
  'database_unreadable',
  'free_space_unknown',
  'insufficient_space',
  'internal',
  'rolled_back',
  'rotation_in_progress',
  'unrecognised_files',
])

export function isRefusal(code: KeyRotationError['code']): boolean {
  return REFUSALS.has(code)
}

/** create_account's codes (commands/auth.rs) to their leaf under
 *  `auth.createAccount.errors.`. null: show the raw message. */
const CREATE_ERRORS: Record<string, string> = {
  account_exists: 'exists',
  name_empty: 'nameEmpty',
  password_empty: 'passwordEmpty',
  password_too_short: 'tooShort',
  password_blocked: 'blocked',
  password_mismatch: 'mismatch',
}

export function createErrorSuffix(code: string): string | null {
  return Object.hasOwn(CREATE_ERRORS, code) ? CREATE_ERRORS[code] : null
}

export function allCreateErrorSuffixes(): string[] {
  return Object.values(CREATE_ERRORS).sort()
}

/** login() on an install with no account (commands/auth.rs). */
export const LOGIN_NO_ACCOUNT = 'no_account'
/** The phrase commands, when no first phrase is waiting. */
export const NO_PENDING_PHRASE = 'no_pending_phrase'
/** confirm_first_recovery_phrase, when the words were not the ones asked for. */
export const WRONG_WORDS = 'confirmation_failed'
