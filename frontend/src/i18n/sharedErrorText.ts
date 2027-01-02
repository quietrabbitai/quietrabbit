// Text for error codes that many commands can return (items.id=638).
//
// The session guard checks every Persona id against the signed-in account,
// so any command that takes one can answer `persona_lookup_unavailable` when
// the check itself could not run; the Focus settings friction gate answers
// `friction_gate_nonce_invalid` when its confirmation has expired or was
// already used. items.id=823 (IPC-7): a send answers `turn_saved_no_reply` when
// the user's turn was saved but its reply could not start. Screens show a command's error inside a `{{message}}`
// template, so these two would otherwise show as raw codes. Every other
// message passes through unchanged and keeps its per-screen handling.
//
// The t() keys are literal on purpose: styleAndI18nConsistency.test.ts
// resolves t() arguments statically.
import type { TFunction } from 'i18next'

export const SHARED_ERROR_CODES = [
  'persona_lookup_unavailable',
  'friction_gate_nonce_invalid',
  'writing_model_needed',
  'turn_saved_no_reply',
  'focus_limit_unavailable',
  'chat_focus_mismatch',
] as const

export function sharedErrorText(t: TFunction, message: string): string {
  switch (message) {
    case 'persona_lookup_unavailable':
      return t('errors.personaLookupUnavailable')
    case 'friction_gate_nonce_invalid':
      return t('errors.frictionGateNonceInvalid')
    case 'turn_saved_no_reply':
      return t('errors.turnSavedNoReply')
    case 'focus_limit_unavailable':
      return t('errors.focusLimitUnavailable')
    case 'draft_check_failed':
      return t('navShell.chat.draftCheck.failed')
    case 'draft_check_partly':
      return t('navShell.chat.draftCheck.partly')
    case 'writing_model_needed':
      return t('errors.writingModelNeeded')
    case 'chat_focus_mismatch':
      return t('errors.chatFocusMismatch')
    default:
      return message
  }
}
