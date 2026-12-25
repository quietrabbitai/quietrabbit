// Maps KeyRotationError (src-tauri/src/commands/key_rotation.rs) to user-facing
// copy, per screen (items.id=769 stage 1).
//
// This file returns i18n KEY SUFFIXES under `auth.rotationErrors.` plus params;
// RotationErrorText.tsx does the t() call. Two reasons for that split:
//   - styleAndI18nConsistency.test.ts resolves t() arguments statically, so the
//     call site must be a template literal with an opaque `${message.suffix}`
//     hole; a bare `t(variable)` fails that test.
//   - the suffixes are flat (one segment) for the same reason: a wildcard hole
//     is one dotted segment.
//
// EXHAUSTIVE ON PURPOSE: BASE is a Record over every KeyRotationError code, so
// adding a code to the Rust enum (and regenerating bindings.ts) makes tsc fail
// here until the code has a message. Per-screen differences are overrides.
// Codes carry no path, id or secret; nothing here ever receives a raw
// backend message.

import type { KeyRotationError } from '../bindings.ts'
import type { SessionLockNotice } from './sessionLock.ts'

export type RotationErrorCode = KeyRotationError['code']

/** Where the error is being shown. */
export type RotationErrorContext =
  | 'changePassword'
  | 'newPhrase'
  | 'restore'
  | 'login'
  | 'cancel'

export interface RotationErrorMessage {
  /** Leaf name under `auth.rotationErrors.` in en.json. */
  suffix: string
  /** Interpolation params for that string (counts, sizes and minutes only). */
  params?: Record<string, number>
}

const BASE: Record<RotationErrorCode, string> = {
  not_logged_in: 'notLoggedIn',
  invalid_credentials: 'invalidCredentials',
  account_locked: 'accountLocked',
  attempt_not_saved: 'attemptNotSaved',
  new_password_empty: 'newPasswordEmpty',
  new_password_too_short: 'newPasswordTooShort',
  new_password_blocked: 'newPasswordBlocked',
  new_password_same_as_current: 'newPasswordSameAsCurrent',
  phrase_invalid: 'phraseInvalid',
  rotation_in_progress: 'rotationInProgress',
  active_runs: 'activeRuns',
  // The four writer codes (items.id=778) are answered by the finish-or-stop
  // prompt (rotationWriters.ts); these are the fallback wording.
  writers_active: 'writersActive',
  writers_still_running: 'writersStillRunning',
  writer_not_stopping: 'writerNotStopping',
  drain_cancelled: 'drainCancelled',
  busy: 'busy',
  insufficient_space: 'insufficientSpace',
  free_space_unknown: 'freeSpaceUnknown',
  unrecognised_files: 'unrecognisedFiles',
  database_unreadable: 'databaseUnreadable',
  // Answered by DamagedDataConfirm in the two forms that can get it
  // (items.id=1028); this is the fallback wording.
  data_damaged: 'dataDamaged',
  epoch_changed: 'epochChanged',
  rotation_already_complete: 'rotationAlreadyComplete',
  rolled_back: 'rolledBack',
  needs_resume: 'needsResume',
  no_pending_phrase: 'noPendingPhrase',
  confirmation_failed: 'confirmationFailed',
  recovery_key_unverified: 'recoveryKeyUnverified',
  internal: 'internal',
}

const OVERRIDES: Record<RotationErrorContext, Partial<Record<RotationErrorCode, string>>> = {
  // The password typed is the account's current password.
  changePassword: { invalid_credentials: 'currentPasswordWrong' },
  newPhrase: {
    invalid_credentials: 'currentPasswordWrong',
    rolled_back: 'rolledBackNewPhrase',
    needs_resume: 'needsResumeNewPhrase',
  },
  restore: {
    invalid_credentials: 'restoreInvalidCredentials',
    rolled_back: 'rolledBackRestore',
    needs_resume: 'needsResumeRestore',
    // The words already matched the stored key, so this is only a change to
    // shared.db in mid-restore: the password screen's advice does not apply.
    recovery_key_unverified: 'internal',
  },
  // Login reports plain strings, not KeyRotationError (see classifyLoginError
  // below); nothing differs from the base wording.
  login: {},
  cancel: { invalid_credentials: 'cancelInvalidCredentials' },
}

/** Whole minutes to show for a lock, rounded up and never zero. */
export function lockedMinutes(retryAfterSecs: number): number {
  return Math.max(1, Math.ceil(retryAfterSecs / 60))
}

/** The i18n suffix and params for an error on a given screen. */
export function rotationErrorMessage(
  error: KeyRotationError,
  context: RotationErrorContext,
): RotationErrorMessage {
  const suffix = OVERRIDES[context][error.code] ?? BASE[error.code]
  switch (error.code) {
    case 'account_locked':
      return { suffix, params: { count: lockedMinutes(error.retry_after_secs) } }
    case 'active_runs':
      return { suffix, params: { count: error.count } }
    case 'insufficient_space':
      return {
        suffix,
        params: { needed: error.needed_mb, available: error.available_mb },
      }
    default:
      return { suffix }
  }
}

/** Codes after which the in-memory session may no longer match the account's
 *  key (or there is no session), so the screen should sign the user out
 *  rather than leave them in an app whose stores will fail. epoch_changed:
 *  another session rotated the key. needs_resume is NOT here (items.id=778):
 *  the backend ends the session itself after a change that did not finish and
 *  announces it with `session-locked` (reason change_unfinished), so the login
 *  screen carries one message, not two. */
export function requiresSignOut(code: RotationErrorCode): boolean {
  return code === 'epoch_changed' || code === 'not_logged_in'
}

/** Every suffix this file can return, for the test that checks en.json has each. */
export function allRotationErrorSuffixes(): string[] {
  const out = new Set<string>(Object.values(BASE))
  for (const overrides of Object.values(OVERRIDES)) {
    for (const suffix of Object.values(overrides)) {
      if (suffix) out.add(suffix)
    }
  }
  return [...out].sort()
}

/** What the login screen shows after the app signed the user out because of an
 *  error (needs_resume, epoch_changed, ...): the same coded error and screen
 *  wording the form would have shown, carried across the sign-out. */
export interface RotationSignOutNotice {
  error: KeyRotationError
  context: RotationErrorContext
}

/** Either a coded rotation error, or the backend ending the session
 *  (items.id=775; see sessionLock.ts). */
export type SignOutNotice = RotationSignOutNotice | SessionLockNotice

// ---------------------------------------------------------------------------
// login() reports plain strings, not KeyRotationError
// ---------------------------------------------------------------------------

/** What a login() error string means to the login screen. */
export type LoginProblem =
  /** The OLD password was typed while a change is pending: ask for the new
   *  password or the phrase, or offer to cancel the change. */
  | 'interrupted'
  | 'rolledBack'
  | 'resumeFailed'
  | 'locked'
  | 'notSaved'
  /** items.id=1047: the attempt couldn't be written, the data was busy. */
  | 'busy'
  | 'invalidCredentials'
  | 'legacyAccount'
  /** items.id=1083: an account file could not be opened (auth::account_files). */
  | 'fileDamagedUsePhrase'
  | 'fileDamaged'
  | 'fileBusy'
  | 'diskFull'
  | 'fileUnreadable'
  /** Anything else keeps today's wording: auth.loginError with the message. */
  | 'other'

// The strings below are the backend's, from commands/auth.rs: the three
// LOGIN_ROTATION_* constants, the unwrap failure and LEGACY_ACCOUNT_MESSAGE.
// Matched exactly; a changed backend string falls into 'other' and is shown
// as-is, never mis-classified. The lockout answer carries a number and is
// matched by LOGIN_LOCKED (LOGIN_ACCOUNT_LOCKED_PREFIX in commands/auth.rs).
const LOGIN_STRINGS: Record<string, LoginProblem> = {
  rotation_interrupted: 'interrupted',
  rotation_rolled_back: 'rolledBack',
  rotation_resume_failed: 'resumeFailed',
  attempt_not_saved: 'notSaved',
  attempt_busy: 'busy',
  'invalid credentials': 'invalidCredentials',
  account_file_damaged_use_phrase: 'fileDamagedUsePhrase',
  account_file_damaged: 'fileDamaged',
  account_file_busy: 'fileBusy',
  disk_full: 'diskFull',
  account_file_unreadable: 'fileUnreadable',
  "This account was created before the data-key format and can't be opened": 'legacyAccount',
}

const LOGIN_LOCKED = /^account_locked:(\d+)$/

/** Interpolation params for a login error, or undefined when it has none. */
export function loginErrorParams(message: string): Record<string, number> | undefined {
  const locked = LOGIN_LOCKED.exec(message)
  return locked ? { count: lockedMinutes(Number(locked[1])) } : undefined
}

export function classifyLoginError(message: string): LoginProblem {
  if (LOGIN_LOCKED.test(message)) return 'locked'
  return Object.hasOwn(LOGIN_STRINGS, message) ? LOGIN_STRINGS[message] : 'other'
}

/** Leaf under `auth.loginErrors.` for a classified problem, or null when the
 *  problem has no standalone message ('interrupted' opens its own screen and
 *  'other' shows the raw message). */
export function loginErrorSuffix(problem: LoginProblem): string | null {
  switch (problem) {
    case 'rolledBack':
      return 'rolledBack'
    case 'resumeFailed':
      return 'resumeFailed'
    case 'locked':
      return 'accountLocked'
    case 'notSaved':
      return 'notSaved'
    case 'busy':
      return 'busy'
    case 'invalidCredentials':
      return 'invalidCredentials'
    case 'legacyAccount':
      return 'legacyAccount'
    case 'fileDamagedUsePhrase':
    case 'fileDamaged':
    case 'fileBusy':
    case 'diskFull':
    case 'fileUnreadable':
      return problem
    case 'interrupted':
    case 'other':
      return null
  }
}

/** Every login suffix, for the test that checks en.json has each. */
export function allLoginErrorSuffixes(): string[] {
  const problems: LoginProblem[] = [
    'interrupted',
    'rolledBack',
    'resumeFailed',
    'locked',
    'notSaved',
    'busy',
    'invalidCredentials',
    'legacyAccount',
    'fileDamagedUsePhrase',
    'fileDamaged',
    'fileBusy',
    'diskFull',
    'fileUnreadable',
    'other',
  ]
  return problems.map(loginErrorSuffix).filter((s): s is string => s !== null)
}
