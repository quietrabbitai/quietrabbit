import type { TFunction } from 'i18next'
import { sharedErrorText } from '../i18n/sharedErrorText.ts'

/** The text of a launch command's error code (commands/launch.rs ERROR_CODES). The
 *  keys are literal on purpose: see sharedErrorText.ts. */
export function launchErrorText(t: TFunction, code: string): string {
  switch (code) {
    case 'persona_not_found':
      return t('launch.error.persona_not_found')
    case 'invalid_focus_id':
      return t('launch.error.invalid_focus_id')
    case 'invalid_context_key':
      return t('launch.error.invalid_context_key')
    case 'no_launch_config':
      return t('launch.error.no_launch_config')
    case 'unknown_question':
      return t('launch.error.unknown_question')
    case 'question_not_asked':
      return t('launch.error.question_not_asked')
    case 'invalid_answer':
      return t('launch.error.invalid_answer')
    case 'invalid_run_change':
      return t('launch.error.invalid_run_change')
    case 'one_time_chat':
      return t('launch.error.one_time_chat')
    case 'launch_unavailable':
      return t('launch.error.launch_unavailable')
    default:
      return sharedErrorText(t, code)
  }
}
