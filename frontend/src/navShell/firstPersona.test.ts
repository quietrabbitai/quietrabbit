// Plain-assertion test for the first-Persona decisions (items.id=685), same
// convention as the other *.test.ts files:
//
//   node --experimental-strip-types src/navShell/firstPersona.test.ts
//
// (also wired as part of `npm test`.) There is no React render harness, so the
// components are checked only for calling these decisions.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import type { PersonaInfo } from '../bindings.ts'
import {
  autoSelectStep,
  createFirstPersona,
  firstUseName,
  PERSONAL_PERSONA_NAME,
  showFirstPersonaCard,
  type FirstPersonaApi,
} from './firstPersona.ts'

function persona(id: string): PersonaInfo {
  return {
    id,
    display_name: id,
    persona_type: 'standard',
    created_at: '2026-01-01T00:00:00Z',
    color: null,
    focus_count: 0,
  }
}
const one = [persona('a')]
const two = [persona('a'), persona('b')]

// The card: only for a loaded, empty list.
assert.equal(showFirstPersonaCard(null), false)
assert.equal(showFirstPersonaCard([]), true)
assert.equal(showFirstPersonaCard(one), false)

// The only Persona is selected when none is.
assert.deepEqual(autoSelectStep(false, one, null, false), { settled: true, select: one[0] })
// Nothing is decided before there is a Persona (loading, or the card).
assert.deepEqual(autoSelectStep(false, [], null, false), { settled: false, select: null })
// Never with two Personas.
assert.deepEqual(autoSelectStep(false, two, null, false), { settled: true, select: null })
// Never while one is selected (the user picked it).
assert.deepEqual(autoSelectStep(false, one, 'a', false), { settled: true, select: null })
assert.deepEqual(autoSelectStep(false, two, 'b', false), { settled: true, select: null })
// Never over a chat being opened from History.
assert.deepEqual(autoSelectStep(false, one, null, true), { settled: true, select: null })
// Once per load: after the decision, nothing selects again.
assert.deepEqual(autoSelectStep(true, one, null, false), { settled: true, select: null })

// A load in sequence: a second Persona appears after the selection, and later
// the list is back to one with nothing selected. Neither selects anything.
{
  let settled = false
  const selections: string[] = []
  const steps: Array<[PersonaInfo[], string | null]> = [
    [[], null],
    [one, null],
    [one, 'a'],
    [two, 'a'],
    [two, 'b'],
    [one, null],
  ]
  for (const [personas, selected] of steps) {
    const step = autoSelectStep(settled, personas, selected, false)
    settled = step.settled
    if (step.select) selections.push(step.select.id)
  }
  assert.deepEqual(selections, ['a'])
}

// The first-use line: only with one Persona, and only for the selected one.
assert.equal(firstUseName(one, 'a'), 'a')
assert.equal(firstUseName(one, null), null)
assert.equal(firstUseName(two, 'a'), null)
assert.equal(firstUseName([], null), null)

// The card's action.
function fakeApi(initial: PersonaInfo[], failCreate = false) {
  const store = [...initial]
  const created: string[] = []
  const api: FirstPersonaApi = {
    list: async () => ({ status: 'ok', data: [...store] }),
    create: async (name) => {
      if (failCreate) return { status: 'error', error: 'refused' }
      created.push(name)
      store.push(persona(name))
      return { status: 'ok', data: null }
    },
  }
  return { api, created }
}

{
  const { api, created } = fakeApi([])
  const first = await createFirstPersona(api)
  const second = await createFirstPersona(api)
  assert.deepEqual(created, [PERSONAL_PERSONA_NAME])
  assert.equal(first.status === 'ok' && first.personas.length, 1)
  assert.equal(second.status === 'ok' && second.personas.length, 1)
}
{
  const { api, created } = fakeApi(one)
  await createFirstPersona(api)
  assert.deepEqual(created, [])
}
assert.deepEqual(await createFirstPersona(fakeApi([], true).api), {
  status: 'error',
  error: 'refused',
})
assert.deepEqual(
  await createFirstPersona({
    list: async () => ({ status: 'error', error: 'no list' }),
    create: async () => assert.fail('must not create when the list cannot be read'),
  }),
  { status: 'error', error: 'no list' },
)
assert.deepEqual(
  await createFirstPersona({
    list: async () => {
      throw new Error('bridge gone')
    },
    create: async () => assert.fail('unreachable'),
  }),
  { status: 'error', error: 'internal error' },
)

// The wiring. Automatic selection goes through handleStartNewChat (a fresh
// chat), never by setting the Persona alone, which would open the flat
// tier3-access thread.
const here = path.dirname(fileURLToPath(import.meta.url))
const read = (file: string) => fs.readFileSync(path.join(here, file), 'utf8')
const pane = read('CloudChatAccessPane.tsx')
assert.match(pane, /autoSelectStep\(/)
assert.match(pane, /firstUseName=\{firstUseName\(personas, personaId\)\}/)
assert.match(pane, /if \(step\.select\) handleStartNewChat\(step\.select\)/)
assert.match(read('persona/FirstPersonaCard.tsx'), /commands\.createPersona\(/)
assert.match(read('NavShell.tsx'), /showFirstPersonaCard\(personas\)/)

console.log('firstPersona.test.ts: all assertions passed')
