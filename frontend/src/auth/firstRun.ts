// What the screens around account creation and the recovery phrase decide
// (items.id=637). Pure: no React, no IPC, covered by firstRun.test.ts.

import type { KeyRotationError, RecoveryPhraseStatus } from '../bindings.ts'
import type { WriterState } from './rotationWriters.ts'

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

/** What the forced new-phrase screen says first. `settingsDamaged`: the record
 *  went with a damaged file, so "you haven't confirmed" may be untrue. */
export function newPhraseIntro(status: RecoveryPhraseStatus): 'never' | 'settingsDamaged' {
  return status.confirmation_lost ? 'settingsDamaged' : 'never'
}

/** What the app is told of a phrase that is not confirmed. `lost`: the record
 *  went with a damaged file, so the person may have one. */
export function unconfirmedPhrase(status: RecoveryPhraseStatus): 'none' | 'lost' {
  return status.confirmation_lost ? 'lost' : 'none'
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

/** What the app knows of the recovery phrase once it is open. `unknown`: the
 *  check never answered. Only `confirmed` counts as confirmed. */
export type PhraseState = 'confirmed' | 'none' | 'lost' | 'unknown'

/** The line that stays at the top of the app: none once a phrase is confirmed.
 *  `unchecked` follows a check that never answered and offers no new phrase: the
 *  person may well have one, and a new one would replace it. */
export type PhraseReminderKind = 'missing' | 'lost' | 'unchecked'

export function phraseReminder(phrase: PhraseState): PhraseReminderKind | null {
  if (phrase === 'confirmed') return null
  if (phrase === 'lost') return 'lost'
  return phrase === 'unknown' ? 'unchecked' : 'missing'
}

/** A writers prompt that says the change could not get through: something was
 *  still running at the ceiling, or did not stop. Background work can do this
 *  at every sign-in, so it counts as a refusal. `ask` and `waiting` do not. */
export function isStuckPrompt(kind: WriterState['kind']): boolean {
  return kind === 'ceiling' || kind === 'not_stopping'
}

/** Failed checks that are not a reason to offer the app: the session is gone or
 *  stale (sign in again), or a key change is under way (wait for it). The texts
 *  are the backend's (auth/session.rs, writer_gate.rs, epoch_guard.rs). */
const NOT_A_FAILED_CHECK: ReadonlySet<string> = new Set([
  'not logged in',
  "the account's data key is being changed, try again in a moment",
  'a key rotation is already in progress for this account',
  "this account's key was changed in another session, unlock again",
])

export function countsAsFailedCheck(message: string): boolean {
  return !NOT_A_FAILED_CHECK.has(message)
}

/** The first failure offers Try again. Once that has failed too, the app may
 *  also be opened for this session. */
export function offersSkipAfterFailedChecks(failures: number, message: string): boolean {
  return failures >= 2 && countsAsFailedCheck(message)
}
