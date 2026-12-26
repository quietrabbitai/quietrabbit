// items.id=973 (decisions.id=1012): the words for a saved detail that stays on this
// computer. Pure: the kind ids are those of restricted_fact_kinds.json.
import type { HeldView } from '../bindings.ts'

export type HeldText = (key: string, values?: Record<string, string>) => string

const kindName = (t: HeldText, kind: string): string => t(`navShell.held.kind.${kind}`)

/** Why the fact stays here. Without a kind, only an earlier value's mark says so. */
export function heldReason(t: HeldText, held: HeldView): string {
  return held.kind === null
    ? t('navShell.held.marked')
    : t('navShell.held.reason', { kind: kindName(t, held.kind) })
}

/** The button that makes it an ordinary fact, or null when there is none. */
export function heldAction(t: HeldText, held: HeldView): string | null {
  if (!held.releasable) return null
  return held.kind === null ? t('navShell.held.allowAgain') : t('navShell.held.notOne')
}

/** The kind in a `fact_not_saved:<kind>` error, else null. */
export function notSavedKind(code: string): string | null {
  return /^fact_not_saved:([a-z_]+)$/.exec(code)?.[1] ?? null
}

/** A recovery phrase is never saved, whatever the user says it is. */
export const mayBeSavedAnyway = (kind: string): boolean => kind !== 'recovery_phrase'

export function notSavedText(t: HeldText, kind: string): string {
  const why =
    kind === 'recovery_phrase'
      ? 'navShell.held.noPhrases'
      : kind === 'security_code'
        ? 'navShell.held.noSecurityCodes'
        : 'navShell.held.noSecrets'
  return `${t('navShell.held.notSaved', { kind: kindName(t, kind) })} ${t(why)}`
}
