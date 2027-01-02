// items.id=580 with 400 (decisions.id=1052 point 2): what the "Your Focuses" list
// shows. No React; covered by focusList.test.ts.
//
// The rows are the Persona's settings rows (list_focuses). A row is shown when its
// id is a Focus: get_focus_launch_config answers `invalid_focus_id` for a settings
// key that is not one (Cloud Chat's, whose value nothing acts on), and such a row
// is left out. Any other failed name read keeps the row, under its id: the setting
// still works, and a Focus must not vanish from the list that limits it.

import type { commands as Commands } from '../bindings.ts'

export interface FocusRow {
  id: string
  name: string
}

export type YourFocuses = { status: 'ok'; rows: FocusRow[] } | { status: 'error'; error: string }

type Backend = Pick<typeof Commands, 'listFocuses' | 'getFocusLaunchConfig'>

const NOT_A_FOCUS = 'invalid_focus_id'

// Not offered yet. No screen opens these two, and their online steps make a run
// stop at its start when the Focus is set to "Local only" (a step above the
// ceiling is refused, lifecycle.rs resolve_tier_config): the setting would promise
// what it cannot do. Take an id out when its steps can run locally (items.id=913)
// and a screen opens it.
const NOT_OFFERED_YET = new Set(['research-and-buy', 'role-assessment'])

export async function readYourFocuses(commands: Backend, personaId: string): Promise<YourFocuses> {
  const settings = await commands.listFocuses(personaId)
  if (settings.status === 'error') return settings
  const rows = await Promise.all(
    settings.data.map(async ({ focus_id: id }): Promise<FocusRow | null> => {
      if (NOT_OFFERED_YET.has(id)) return null
      const shipped = await commands.getFocusLaunchConfig(id)
      if (shipped.status === 'ok') return { id, name: shipped.data.display_name }
      return shipped.error === NOT_A_FOCUS ? null : { id, name: id }
    }),
  )
  return {
    status: 'ok',
    rows: rows
      .filter((row) => row !== null)
      .sort((a, b) => a.name.localeCompare(b.name)),
  }
}
