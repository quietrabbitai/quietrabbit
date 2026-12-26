// Plain-assertion test for the Tech Support device library screen
// (items.id=891 stage 7): the pure logic, the copy the delete confirmations carry,
// and source scans for what the screen must never do.
//
//   node --experimental-strip-types src/chat/deviceLibraryRules.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  canPurge,
  deviceErrorKind,
  deviceVisits,
  EMPTY_FORMS,
  formsFor,
  isRetryable,
  levelNoticeDismissed,
  levelNotSaved,
  levelSaved,
  levelSaveStore,
  purgeCounts,
  removesRecordedData,
  settlePreview,
  settlePurge,
  settleWrite,
  unsavedLevels,
} from './deviceLibraryRules.ts'

// -- Error codes group by what the user is told ---------------------------------
const kinds: Record<string, ReturnType<typeof deviceErrorKind>> = {
  device_not_found: 'not_found',
  name_in_use: 'name_in_use',
  invalid_device_name: 'invalid_name',
  unknown_field: 'unknown_field',
  invalid_value: 'invalid_value',
  runs_still_running: 'runs_running',
  persona_not_found: 'unavailable',
  invalid_focus_id: 'unavailable',
  catalogue_unavailable: 'unavailable',
  'Database error: x': 'other',
  '': 'other',
}
for (const [code, kind] of Object.entries(kinds)) assert.equal(deviceErrorKind(code), kind, code)
// Only a chat still going is retryable: nothing was deleted and the user tries again.
for (const kind of new Set(Object.values(kinds))) {
  assert.equal(isRetryable(kind), kind === 'runs_running', kind)
}

// -- The counts a confirmation shows are the backend's -----------------------------
assert.deepEqual(purgeCounts({ cases: 2, strategies: 5, changes: 3, facts: 7 }), { facts: 7, cases: 2, changes: 3 })
assert.equal(removesRecordedData({ cases: 0, strategies: 0, changes: 0, facts: 0 }), false)
assert.equal(removesRecordedData({ cases: 0, strategies: 0, changes: 1, facts: 0 }), true)

// -- Files ---------------------------------------------------------------------------
const chatDir = path.dirname(fileURLToPath(import.meta.url))
const srcDir = path.resolve(chatDir, '..')
const read = (rel: string) => fs.readFileSync(path.join(chatDir, rel), 'utf8')
/** Source with comments removed, so a comment may NAME what the code must not do. */
const code = (rel: string) =>
  read(rel)
    .split('\n')
    .filter((l) => !/^\s*(\/\/|\*|\/\*)/.test(l))
    .join('\n')

const screenFiles = [
  'DeviceLibrary.tsx',
  'DeleteEverythingControl.tsx',
  'useDeviceLibrary.ts',
  'deviceLibraryApi.ts',
  'deviceLibraryRules.ts',
  'devSimulatedDeviceLibrary.ts',
]

// Devices are named by handle: no internal id is read, shown or sent.
for (const file of screenFiles) {
  const src = code(file)
  assert.ok(!/entity_?id|entityId|entity-id/i.test(src), `${file} names an internal id`)
}

// Not in R1: archiving, adding a device by hand. The privacy level (items.id=952)
// is set only as a level through the one command: the screen never names a flag.
for (const file of screenFiles) {
  const src = code(file)
  for (const forbidden of [/archive/i, /createDevice|create_device|newDevice/i, /redact/i, /hide_from_shared|hideFromShared/i]) {
    assert.ok(!forbidden.test(src), `${file} has ${forbidden}`)
  }
  const visibility = (src.match(/visibility/gi) ?? []).length
  assert.equal(visibility, file === 'deviceLibraryApi.ts' ? 1 : 0, `${file}: visibility only in the one command call`)
}

// Every simulated call is behind the literal import.meta.env.DEV (so the fake can
// never ship), and every real command the API uses exists in the bindings.
{
  const api = code('deviceLibraryApi.ts')
  const calls = api.match(/devSimulatedDeviceLibrary\(\)/g) ?? []
  const guards = api.match(/if \(import\.meta\.env\.DEV\) \{/g) ?? []
  assert.equal(calls.length, 10)
  assert.equal(guards.length, calls.length, 'each simulated call sits in an import.meta.env.DEV block')
  const bindings = fs.readFileSync(path.join(srcDir, 'bindings.ts'), 'utf8')
  const used = [...api.matchAll(/commands\.(\w+)\(/g)].map((m) => m[1])
  assert.equal(new Set(used).size, 10)
  for (const name of used) assert.ok(bindings.includes(`${name}: (`), `commands.${name} is not in the bindings`)
}
// The fake is imported by the API module and its own test only (this test names it
// to scan for exactly that).
{
  const importers: string[] = []
  const walk = (dir: string) => {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name)
      if (entry.isDirectory()) walk(full)
      else if (/\.(ts|tsx)$/.test(entry.name) && fs.readFileSync(full, 'utf8').includes('devSimulatedDeviceLibrary')) {
        importers.push(path.relative(srcDir, full))
      }
    }
  }
  walk(srcDir)
  assert.deepEqual(importers.sort(), [
    'chat/devSimulatedDeviceLibrary.test.ts',
    'chat/devSimulatedDeviceLibrary.ts',
    'chat/deviceLibraryApi.ts',
    'chat/deviceLibraryRules.test.ts',
  ])
}

// The entry sits beside the memory entry, and the delete-everything control is on
// the memory screen and calls the separate command (not the withdrawal).
{
  const section = code('CollectionConsentSection.tsx')
  assert.ok(section.includes("navShell.chat.devices.button"))
  assert.ok(section.includes("navShell.chat.collectionConsent.manage.button"))
  assert.ok(section.includes('<DeviceLibrary'))
  assert.ok(code('CollectionConsentManage.tsx').includes('<DeleteEverythingControl'))
  const del = code('DeleteEverythingControl.tsx')
  assert.ok(del.includes('purgeEveryDevice('))
  assert.ok(!/withdraw/i.test(del), 'deleting is not part of withdrawing')
}

// -- The copy ----------------------------------------------------------------------
type Json = { [key: string]: string | Json }
const en = JSON.parse(fs.readFileSync(path.join(srcDir, 'i18n/en.json'), 'utf8')) as Json
const at = (p: string): string => {
  let node: string | Json = en
  for (const part of p.split('.')) {
    assert.ok(typeof node === 'object' && part in node, `missing en.json key ${p}`)
    node = node[part]
  }
  assert.equal(typeof node, 'string', p)
  return node as string
}
const chat = 'navShell.chat'

// Both delete confirmations say what they delete: what Quiet Rabbit recorded about
// the device(s): facts, tickets and configuration changes.
for (const key of [`${chat}.devices.confirmBody`, `${chat}.collectionConsent.manage.deleteAll.confirmBody`]) {
  const text = at(key)
  assert.match(text, /permanently deletes/, key)
  assert.match(text, /recorded/, key)
  assert.match(text, /facts/, key)
  assert.match(text, /tickets/, key)
  assert.match(text, /configuration changes/, key)
}
assert.match(at(`${chat}.devices.confirmBody`), /\{\{facts\}\} facts, \{\{cases\}\} tickets and \{\{changes\}\} configuration changes/)

// And they say what they do NOT delete, never the reverse: no confirmation or
// result sentence claims chat transcripts, earlier replies, run outputs or the
// audit/consent record are deleted.
for (const key of [`${chat}.devices.confirmNotDeleted`, `${chat}.collectionConsent.manage.deleteAll.confirmNotDeleted`]) {
  const text = at(key)
  assert.match(text, /does not delete/, key)
  assert.match(text, /chat history/, key)
  assert.match(text, /earlier replies/, key)
}
const deleteCopy = [
  `${chat}.devices.confirmTitle`,
  `${chat}.devices.confirmBody`,
  `${chat}.devices.confirmPermanent`,
  `${chat}.devices.confirmDelete`,
  `${chat}.devices.purged`,
  `${chat}.collectionConsent.manage.deleteAll.button`,
  `${chat}.collectionConsent.manage.deleteAll.confirmTitle`,
  `${chat}.collectionConsent.manage.deleteAll.confirmBody`,
  `${chat}.collectionConsent.manage.deleteAll.confirm`,
  `${chat}.collectionConsent.manage.deleteAll.done`,
]
for (const key of deleteCopy) {
  const text = at(key)
  assert.ok(!/transcript|audit|run output|conversation|everything linked|all your data/i.test(text), `${key}: ${text}`)
}

// The consent text's delete promise carries the approved wording.
assert.equal(
  at(`${chat}.collectionConsent.promise.delete_device_and_linked_data`),
  'You can delete a device and what Quiet Rabbit recorded about it (its facts, tickets and configuration changes).',
)

// A refusal because a chat is still going is a retry message, in both places.
for (const key of [`${chat}.devices.error.runsRunning`, `${chat}.collectionConsent.manage.deleteAll.error.runsRunning`]) {
  const text = at(key)
  assert.match(text, /nothing was deleted/i, key)
  assert.match(text, /try again/i, key)
}
// Every error kind has copy.
for (const k of ['notFound', 'nameInUse', 'invalidName', 'unknownField', 'invalidValue', 'runsRunning', 'unavailable', 'other']) {
  assert.ok(at(`${chat}.devices.error.${k}`).length > 0, k)
}


// -- items.id=952: the privacy level on the device screen ------------------------------
{
  const screen = code('DeviceLibrary.tsx')
  // F9: "Kept out" is marked from the payload's kept_out flag only, never from a list
  // of fields the screen keeps (no catalogue field name appears in the screen).
  assert.ok(screen.includes('f.kept_out &&'), 'the mark follows kept_out')
  for (const field of ['serial_number', 'purchase_date', 'retailer', 'access_location', 'isp_context', 'warranty']) {
    assert.ok(!screen.includes(field), `the screen names the field ${field}`)
  }
  // F10: the level section says it applies to future requests and that a paused
  // request restarts, and offers exactly the three levels.
  assert.equal(at('navShell.chat.devices.level.future'), 'Applies to future requests.')
  assert.match(at('navShell.chat.devices.level.paused'), /paused request will need to be started again/)
  assert.ok(screen.includes("'navShell.chat.devices.level.future'"))
  assert.ok(screen.includes("'navShell.chat.devices.level.paused'"))
  assert.ok(screen.includes("const LEVELS: DevicePrivacyLevel[] = ['normal', 'sensitive', 'private']"))
  assert.equal(at('navShell.chat.devices.level.privateEffect'), 'Keeps this device out of every outside request.')
  assert.equal(at('navShell.chat.devices.level.sensitiveEffect'), 'Keeps the name and personal details out.')
  // items.id=952: a level that could not be saved names the device and what it still is.
  assert.equal(
    at('navShell.chat.devices.levelUnsaved'),
    "The privacy level of {{name}} couldn't be saved, so it is still {{level}}.",
  )
  assert.ok(screen.includes("t('navShell.chat.devices.levelUnsaved', {"))
  assert.ok(screen.includes('level: levelCopy(t, d.privacy_level).label'))
  assert.ok(screen.includes('lib.dismissUnsavedLevel(handle)'))
  // No trace of a refused level change is left.
  assert.ok(!screen.includes('runsRunningLevel'))
  assert.ok(!('runsRunningLevel' in (en as any).navShell.chat.devices.error))
  // F11: the list-row mark and the kept-out mark add no colour.
  const css = read('DeviceLibrary.css')
  const block = css.slice(css.indexOf('/* items.id=952'))
  assert.ok(block.length > 0)
  assert.ok(!/color|#[0-9a-f]{3,8}\b|rgba?\(|hsla?\(/i.test(block), 'no new colour in the level styles')
}

// -- items.id=952: an answer for a device the user left -----------------------------
// What the user did between the call and its answer, starting on A.
const moves: Record<string, (string | null)[]> = {
  stayed: [],
  list: [null],
  other: [null, 'B'],
  again: [null, 'B', null, 'A'],
}
const counts = { cases: 1, strategies: 0, changes: 0, facts: 2 }
const ok = { status: 'ok' as const, data: counts }
const refused = { status: 'error' as const, error: 'runs_still_running' }

async function answered(
  move: string,
  run: (at: ReturnType<ReturnType<typeof deviceVisits>['begin']>, log: string[]) => Promise<unknown>,
): Promise<{ log: string[]; result: unknown }> {
  const visits = deviceVisits()
  visits.show('A')
  const at = visits.begin('A')
  for (const handle of moves[move]) visits.show(handle)
  const log: string[] = []
  const result = await run(at, log)
  return { log, result }
}

for (const [move, worked, failed] of [
  ['stayed', [['idle', 'reload'], true], [['idle', 'failed'], false]],
  ['list', [['list'], false], [[], false]],
  ['other', [['list'], false], [[], false]],
  ['again', [['reload'], false], [[], false]],
] as const) {
  for (const [call, [log, result]] of [[ok, worked], [refused, failed]] as const) {
    const got = await answered(move, (at, seen) =>
      settleWrite(at, Promise.resolve(call), {
        idle: () => seen.push('idle'),
        failed: () => seen.push('failed'),
        reload: async () => void seen.push('reload'),
        refreshList: async () => void seen.push('list'),
      }),
    )
    assert.deepEqual(got, { log, result }, `write, ${move}, ${call.status}`)
  }
}

// The user leaves while the sheet is read again: the answer is not reported as done.
{
  const visits = deviceVisits()
  visits.show('A')
  const done = await settleWrite(visits.begin('A'), Promise.resolve(ok), {
    idle: () => undefined,
    failed: () => undefined,
    reload: async () => visits.show(null),
    refreshList: async () => undefined,
  })
  assert.equal(done, false)
}

for (const move of Object.keys(moves)) {
  for (const call of [ok, refused]) {
    const got = await answered(move, (at, seen) =>
      settlePreview(at, Promise.resolve(call), {
        failed: () => seen.push('failed'),
        confirm: () => seen.push('confirm'),
      }),
    )
    const expected = move === 'stayed' ? [call === ok ? 'confirm' : 'failed'] : []
    assert.deepEqual(got.log, expected, `preview, ${move}, ${call.status}`)
  }
}

for (const [move, worked, failed] of [
  ['stayed', ['leave', 'list'], ['failed']],
  ['list', ['list'], []],
  ['other', ['list'], []],
  ['again', ['leave', 'list'], []],
] as const) {
  for (const [call, log] of [[ok, worked], [refused, failed]] as const) {
    const got = await answered(move, (at, seen) =>
      settlePurge(at, Promise.resolve(call), {
        failed: () => seen.push('failed'),
        leave: () => seen.push('leave'),
        refreshList: async () => void seen.push('list'),
      }),
    )
    assert.deepEqual(got.log, log, `purge, ${move}, ${call.status}`)
  }
}

// -- items.id=952: a level that could not be saved ----------------------------------
{
  const store = levelSaveStore()
  let told = 0
  const stop = store.subscribe(() => told++)
  const shown = () => unsavedLevels(store.get('p|f'))
  const first = store.nextRequest()
  const second = store.nextRequest()
  assert.ok(second > first)
  store.update('p|f', (s) => levelNotSaved(s, 'A', first))
  assert.deepEqual(shown(), ['A'])
  assert.deepEqual(unsavedLevels(store.get('p|other')), [], 'per Persona and Focus')
  assert.equal(store.get('p|f'), store.get('p|f'), 'a stable snapshot')
  // A later save ends it; the older request failing late does not bring it back.
  store.update('p|f', (s) => levelSaved(s, 'A', second))
  assert.deepEqual(shown(), [])
  store.update('p|f', (s) => levelNotSaved(s, 'A', first))
  assert.deepEqual(shown(), [])
  // An older request that worked does not end a newer failure.
  store.update('p|f', (s) => levelNotSaved(s, 'B', second))
  store.update('p|f', (s) => levelSaved(s, 'B', first))
  assert.deepEqual(shown(), ['B'])
  // A late older failure does not hide a newer one behind a save made in between.
  store.update('p|f', (s) => levelSaved(levelNotSaved(s, 'C', 30), 'C', 20))
  store.update('p|f', (s) => levelNotSaved(s, 'C', 10))
  assert.deepEqual(shown(), ['B', 'C'])
  store.update('p|f', (s) => levelNoticeDismissed(s, 'C'))
  store.update('p|f', (s) => levelNoticeDismissed(s, 'B'))
  assert.deepEqual(shown(), [])
  store.update('p|f', (s) => levelNotSaved(s, 'B', store.nextRequest()))
  assert.deepEqual(shown(), ['B'], 'a new failure shows again')
  assert.ok(told > 0)
  stop()
}

// -- items.id=952: form text belongs to one visit -------------------------------------
{
  const typed = { device: 'A', forms: { ...EMPTY_FORMS, addField: 'model', addValue: 'typed for A', renaming: true } }
  assert.equal(formsFor(typed, 'A'), typed, 'kept while on the device')
  const left = formsFor(typed, null)
  assert.deepEqual(left, { device: null, forms: EMPTY_FORMS })
  assert.deepEqual(formsFor(left, 'B').forms, EMPTY_FORMS)
  assert.deepEqual(formsFor(left, 'A').forms, EMPTY_FORMS, 'a later visit starts empty too')
  const screen = code('DeviceLibrary.tsx')
  assert.ok(screen.includes('formsFor(held, lib.selected)'))
  assert.ok(screen.includes('if (current !== held) setHeld(current)'))
  assert.equal(screen.match(/useState/g)?.length, 2, 'no form text is held outside the visit')
}

assert.equal(canPurge('A', 'A', 'A'), true)
assert.equal(canPurge(null, 'A', 'A'), false)
assert.equal(canPurge('B', 'A', 'B'), false, 'another sheet on screen')
assert.equal(canPurge('B', 'B', 'A'), false, 'another preview on screen')
assert.equal(canPurge('B', undefined, 'B'), false, 'no sheet on screen')

// Wiring: every action is answered through those rules, and leaving a device
// records it and drops its busy state.
{
  const hook = code('useDeviceLibrary.ts')
  const body = (name: string) => {
    const from = hook.indexOf(`const ${name} = useCallback(`)
    assert.ok(from >= 0, name)
    const next = hook.indexOf('useCallback(', from + `const ${name} = useCallback(`.length)
    return hook.slice(from, next < 0 ? hook.length : next)
  }
  assert.ok(body('write').includes('settleWrite(at, call(), {'))
  assert.ok(body('write').includes('refreshList: loadList,'))
  for (const name of ['rename', 'saveFact', 'clearFact', 'setLevel']) {
    assert.ok(body(name).includes('write(\n'), name)
    assert.ok(body(name).includes('visits.begin(selected)'), name)
    assert.ok(!body(name).includes('await renameOneDevice') && !body(name).includes('loadSheet'), name)
  }
  // The failure is recorded whichever device is on screen by then.
  assert.ok(body('setLevel').includes("r.status === 'ok' ? levelSaved : levelNotSaved"))
  assert.ok(body('setLevel').includes('levelFailures.update(scope, (s) => note(s, selected, request))'))
  assert.ok(body('beginPurge').includes('await settlePreview(at, previewPurge('))
  const confirm = body('confirmPurge')
  assert.ok(confirm.includes('if (!canPurge(selected, sheet?.device.handle, purge.handle)) return'))
  assert.ok(confirm.indexOf('canPurge(') < confirm.indexOf('purgeOneDevice('))
  assert.ok(confirm.includes('await settlePurge(at, purgeOneDevice('))
  assert.ok(body('open').includes('visits.show(handle)') && body('open').includes('setBusy(false)'))
  assert.ok(body('back').includes('visits.show(null)') && body('back').includes('setBusy(false)'))
}

console.log('deviceLibraryRules.test.ts: all assertions passed')

// items.id=1088: a level that could not be saved is said beside the choices too.
{
  const screen = code('DeviceLibrary.tsx')
  const choices = screen.slice(screen.indexOf("level.heading')"), screen.indexOf('<fieldset className="device-library__levels"'))
  assert.match(choices, /lib\.unsavedLevels\.includes\(sheet\.device\.handle\)/)
  assert.match(choices, /devices\.levelUnsaved'/)
  assert.equal(screen.match(/devices\.levelUnsaved'/g)?.length, 2, 'the list line stays')
}
