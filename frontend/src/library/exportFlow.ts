// items.id=1051 (decisions.id=1011 point 4, 1012 point 6): the steps of Export
// to Word. No React here; Rust enforces the check and the password.
import type { DocumentExported, DocumentExportError } from '../bindings.ts'
import { lockedMinutes } from '../auth/rotationErrors.ts'

export type ExportPhase =
  | { phase: 'idle' }
  | { phase: 'checking' }
  /** The warning. `kinds` empty: no password is asked for. */
  | { phase: 'confirm'; kinds: string[]; error: DocumentExportError | null }
  | { phase: 'saving' }
  | { phase: 'saved'; marked: boolean }
  | { phase: 'failed'; error: DocumentExportError }

type Answer<T> = { status: 'ok'; data: T } | { status: 'error'; error: DocumentExportError }

export function afterCheck(answer: Answer<string[]>): ExportPhase {
  return answer.status === 'ok'
    ? { phase: 'confirm', kinds: answer.data, error: null }
    : { phase: 'failed', error: answer.error }
}

export function canSave(kinds: string[], belongs: boolean, password: string): boolean {
  return kinds.length === 0 || (belongs && password !== '')
}

export function afterExport(kinds: string[], answer: Answer<DocumentExported>): ExportPhase {
  if (answer.status === 'ok') {
    return answer.data.saved ? { phase: 'saved', marked: answer.data.marked } : { phase: 'idle' }
  }
  const { error } = answer
  switch (error.code) {
    case 'password_required':
      return { phase: 'confirm', kinds: error.kinds, error: null }
    case 'invalid_credentials':
    case 'account_locked':
    case 'attempt_not_saved':
    case 'busy':
    case 'rotation_in_progress':
      return { phase: 'confirm', kinds, error }
    default:
      return { phase: 'failed', error }
  }
}

/** The words for an error: a leaf of `auth.rotationErrors.` when the password
 *  was the problem, else of `navShell.libraryPane.export.error.` in en.json. */
export function problem(error: DocumentExportError): {
  password: boolean
  suffix: string
  params?: Record<string, unknown>
} {
  const own = (suffix: string, params?: Record<string, unknown>) => ({
    password: false,
    suffix,
    params,
  })
  const password = (suffix: string, params?: Record<string, unknown>) => ({
    password: true,
    suffix,
    params,
  })
  switch (error.code) {
    case 'not_logged_in':
      return password('notLoggedIn')
    case 'invalid_credentials':
      return password('currentPasswordWrong')
    case 'account_locked':
      return password('accountLocked', { count: lockedMinutes(error.retry_after_secs) })
    case 'attempt_not_saved':
      return password('attemptNotSaved')
    case 'rotation_in_progress':
      return password('rotationInProgress')
    case 'busy':
      return password('busy')
    case 'no_text':
      return own('noText')
    case 'session_ended':
      return own('sessionEnded')
    case 'name_taken':
      return own('nameTaken', { name: error.name })
    case 'write_failed':
      return own('writeFailed')
    default:
      return own('failed')
  }
}

const KINDS: Record<string, string> = {
  card_number: 'cardNumber',
  bank_account: 'bankAccount',
  iban: 'iban',
  passport: 'passport',
  drivers_licence: 'driversLicence',
  national_id: 'nationalId',
  national_identity_number: 'nationalId',
  visa_number: 'visaNumber',
  password: 'password',
  pin: 'pin',
  api_key: 'apiKey',
  recovery_phrase: 'recoveryPhrase',
  security_code: 'securityCode',
}

/** The kinds found as leaves of `navShell.libraryPane.export.kind.`, each once. */
export function kindSuffixes(kinds: string[]): string[] {
  return [...new Set(kinds.map((k) => KINDS[k] ?? 'other'))]
}
