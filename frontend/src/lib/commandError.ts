// What every command error passes through (items.id=1083): the generated
// typedError calls commandError. The text that is taken out is not logged; its
// kind and SQLite's result code are.

import { invoke } from '@tauri-apps/api/core'
// The shared instance, which i18n/index.ts sets up at start.
import i18n from 'i18next'
import { cleanError, type HiddenKind } from './plainError.ts'

const say = (kind: HiddenKind) =>
  kind === 'damaged' ? i18n.t('screenErrors.fileDamaged') : i18n.t('screenErrors.somethingWentWrong')

function note(kind: HiddenKind, code: number | null) {
  // Not through `commands`: that would come back here.
  void Promise.resolve()
    .then(() => invoke('note_hidden_error', { kind, sqliteCode: code }))
    .catch(() => {})
}

export function commandError(error: unknown): unknown {
  return cleanError(error, say, note)
}

/** The text of something thrown, which did not pass through typedError. */
export function thrownText(e: unknown): string {
  return String(commandError(e instanceof Error ? e.message : String(e)))
}

/** The error was a damaged file. A screen whose file the damage banner names
 *  shows no error of its own then. */
export function isDamagedFileText(message: string | null): boolean {
  return message !== null && message === i18n.t('screenErrors.fileDamaged')
}
