// The lines of the two damaged-data screens (items.id=1028): the question
// before a password or recovery phrase change, and the notice after sign-in.
// Returns i18n key suffixes under `auth.damagedData.confirm.` and
// `.notice.`; DamagedData.tsx does the t() call (see rotationErrors.ts for
// why). EXHAUSTIVE: a new DamagedKind fails tsc here until it has a line.

import type { DamagedData, DamagedKind } from '../bindings.ts'

const SUFFIX: Record<DamagedKind, string> = {
  chat_history: 'chatHistory',
  personal_facts: 'personalFacts',
  saved_results: 'savedResults',
  focus_notes: 'focusNotes',
  topic_state: 'topicState',
  shared_copy: 'sharedCopy',
  saved_connections: 'savedConnections',
  cloud_chat_sign_ins: 'cloudChatSignIns',
  saved_result_files: 'savedResultFiles',
  settings_file: 'settingsFile',
  consents_asked_again: 'consentsAskedAgain',
  choices_again: 'choicesAgain',
  keys_lost: 'keysLost',
  limits_lost: 'limitsLost',
  usage_low: 'usageLow',
  names_lost: 'namesLost',
  folders_lost: 'foldersLost',
  other_settings_lost: 'otherSettingsLost',
  sharing_lost: 'sharingLost',
  main_file_restored: 'mainFileRestored',
  settings_unreadable: 'settingsUnreadable',
}

export interface DamagedLine {
  suffix: string
  /** null when the line names no Persona or the name could not be read. */
  personaName: string | null
}

export function damagedLines(items: DamagedData[]): DamagedLine[] {
  return items.map((item) => ({ suffix: SUFFIX[item.kind], personaName: item.persona_name }))
}

/** Every suffix, for the test that checks en.json has each. */
export function allDamagedSuffixes(): string[] {
  return Object.values(SUFFIX)
}
