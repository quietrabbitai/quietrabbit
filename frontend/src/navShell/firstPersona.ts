// items.id=685 (decisions.id=867): the decisions about an account's first
// Persona, kept free of React so plain node can test them (same precedent as
// keepActiveChatForPersona.ts).

// '../bindings.ts' with the extension: see frictionGateDetail.ts on TS2835.
import type { PersonaInfo } from '../bindings.ts'

/** The stored name of the Persona the empty-state card creates, the same one the
 *  backend gives a new account. Stored data, not a translated string. */
export const PERSONAL_PERSONA_NAME = 'Personal'

/** The card stands in for the workspace only once the list has loaded and is
 *  empty. null is "not loaded", which includes a list that failed. */
export function showFirstPersonaCard(personas: PersonaInfo[] | null): boolean {
  return personas !== null && personas.length === 0
}

export interface AutoSelectStep {
  /** The load's one decision has been made; never make another. */
  settled: boolean
  /** The Persona to select now, if any. */
  select: PersonaInfo | null
}

/** Select the only Persona when none is selected. Decided once, at the first
 *  non-empty list: a choice already made (a selected Persona, or a chat being
 *  opened from History) stands, and so does "no choice" when there are several. */
export function autoSelectStep(
  settled: boolean,
  personas: PersonaInfo[],
  selectedId: string | null,
  chatPending: boolean,
): AutoSelectStep {
  if (settled || personas.length === 0) return { settled, select: null }
  const select = personas.length === 1 && selectedId === null && !chatPending ? personas[0] : null
  return { settled: true, select }
}

/** The name for the empty chat's first-use line: only while the account has the
 *  one Persona, and it is the selected one. */
export function firstUseName(personas: PersonaInfo[], selectedId: string | null): string | null {
  return personas.length === 1 && personas[0].id === selectedId ? personas[0].display_name : null
}

type Answer<T> = { status: 'ok'; data: T } | { status: 'error'; error: string }

export interface FirstPersonaApi {
  list: () => Promise<Answer<PersonaInfo[]>>
  create: (name: string) => Promise<Answer<unknown>>
}

export type FirstPersonaResult =
  | { status: 'ok'; personas: PersonaInfo[] }
  | { status: 'error'; error: string }

/** The card's one action. It reads the list first and creates only when there
 *  is still no Persona, so a second try never makes a second one. */
export async function createFirstPersona(api: FirstPersonaApi): Promise<FirstPersonaResult> {
  try {
    const before = await api.list()
    if (before.status !== 'ok') return { status: 'error', error: before.error }
    if (before.data.length > 0) return { status: 'ok', personas: before.data }
    const created = await api.create(PERSONAL_PERSONA_NAME)
    if (created.status !== 'ok') return { status: 'error', error: created.error }
    const after = await api.list()
    if (after.status !== 'ok') return { status: 'error', error: after.error }
    return { status: 'ok', personas: after.data }
  } catch {
    return { status: 'error', error: 'internal error' }
  }
}
