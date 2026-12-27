// The Tech Support device library screen (items.id=891 stage 7, decisions.id=509,
// 520): the pure logic the components use. No React, no Tauri, so a plain node test
// covers it (deviceLibraryRules.test.ts).
//
// DEVICES ARE NAMED BY THEIR HANDLE. Every command takes the E-XXXXXXXX handle the
// backend returns in the list; the UI never sees or sends an internal id. The
// field choices come from the backend (DeviceSheet.addable_facts), so this screen
// holds no copy of the device catalogue.
import type { DevicePurgeSummary } from '../bindings.ts'
import { notSavedKind } from '../lib/heldDetail.ts'

/** The backend's short error codes (commands/device_library.rs), grouped by what
 *  the user should be told. The components pick the copy. */
export type DeviceErrorKind =
  | 'not_found'
  | 'name_in_use'
  | 'invalid_name'
  | 'unknown_field'
  | 'invalid_value'
  | 'runs_running'
  | 'unavailable'
  | 'not_saved'
  | 'other'

export function deviceErrorKind(code: string): DeviceErrorKind {
  // items.id=973: fact_not_saved:<kind>.
  if (notSavedKind(code) !== null) return 'not_saved'
  switch (code) {
    case 'device_not_found':
      return 'not_found'
    case 'name_in_use':
      return 'name_in_use'
    case 'invalid_device_name':
      return 'invalid_name'
    case 'unknown_field':
      return 'unknown_field'
    case 'invalid_value':
      return 'invalid_value'
    case 'runs_still_running':
      return 'runs_running'
    case 'persona_not_found':
    case 'invalid_focus_id':
    case 'catalogue_unavailable':
      return 'unavailable'
    default:
      return 'other'
  }
}

/** A deletion the user can simply try again: a Tech Support chat was still going
 *  and nothing was deleted. */
export function isRetryable(kind: DeviceErrorKind): boolean {
  return kind === 'runs_running'
}

/** The three numbers a purge confirmation shows, as the backend counted them. */
export interface PurgeCounts {
  facts: number
  cases: number
  changes: number
}

export function purgeCounts(summary: DevicePurgeSummary): PurgeCounts {
  return { facts: summary.facts, cases: summary.cases, changes: summary.changes }
}

/** Whether a purge would remove anything beyond the device record itself. */
export function removesRecordedData(summary: DevicePurgeSummary): boolean {
  return summary.facts + summary.cases + summary.changes > 0
}

// -- Late answers (items.id=952) ------------------------------------------------------
// A device action is answered after an await, and the user may have left its device
// by then. An answer for a device that is no longer selected changes nothing on
// screen: no sheet, no error, no confirmation, no busy state. The write itself stays
// done. Two questions, because of A, then B, then A again:
//   sameVisit   the user has not left since the action began. Errors, confirmations,
//               the busy state and the caller's form belong to that visit only.
//   sameDevice  the device is the selected one now, on this visit or a later one. A
//               write that worked is then read again, so A's sheet is not left old.

/** A command's answer (deviceLibraryApi.DeviceResult, which a plain node test cannot
 *  import: that module needs Vite). */
type Answer<T> = { status: 'ok'; data: T } | { status: 'error'; error: string }

export interface DeviceVisit {
  sameVisit: () => boolean
  sameDevice: () => boolean
}

/** Which device is selected, and on which visit to it. */
export function deviceVisits() {
  let selected: string | null = null
  let visit = 0
  return {
    /** A device is opened (its handle) or left for the list (null). */
    show(handle: string | null) {
      selected = handle
      visit += 1
    },
    /** Taken when an action on `handle` starts, asked when it is answered. */
    begin(handle: string): DeviceVisit {
      const at = visit
      return { sameVisit: () => at === visit, sameDevice: () => handle === selected }
    },
  }
}

/** Rename, save, clear and level. True only when the write worked and the user is
 *  still on the visit that asked, so a late answer closes or empties no form. */
export async function settleWrite(
  at: DeviceVisit,
  call: Promise<Answer<unknown>>,
  ui: {
    idle: () => void
    failed: (code: string) => void
    reload: () => Promise<void>
    refreshList: () => Promise<void>
  },
): Promise<boolean> {
  const r = await call
  if (at.sameVisit()) ui.idle()
  if (r.status === 'error') {
    if (at.sameVisit()) ui.failed(r.error)
    return false
  }
  // A write that lands after the user left the device still changed its row in the list
  // (name, level mark, fact count), so the list is read again.
  if (at.sameDevice()) await ui.reload()
  else await ui.refreshList()
  return at.sameVisit()
}

/** The purge preview: it raises a confirmation only on the visit that asked. */
export async function settlePreview(
  at: DeviceVisit,
  call: Promise<Answer<DevicePurgeSummary>>,
  ui: { failed: (code: string) => void; confirm: (counts: DevicePurgeSummary) => void },
): Promise<void> {
  const r = await call
  if (!at.sameVisit()) return
  if (r.status === 'error') ui.failed(r.error)
  else ui.confirm(r.data)
}

/** The purge itself. The device is gone, so the screen leaves it if it is the
 *  selected one (on any visit); the list is read again either way. A refusal is
 *  shown only on the visit that asked. */
export async function settlePurge(
  at: DeviceVisit,
  call: Promise<Answer<DevicePurgeSummary>>,
  ui: {
    failed: (code: string) => void
    leave: (purged: DevicePurgeSummary) => void
    refreshList: () => Promise<void>
  },
): Promise<void> {
  const r = await call
  if (r.status === 'error') {
    if (at.sameVisit()) ui.failed(r.error)
    return
  }
  if (at.sameDevice()) ui.leave(r.data)
  await ui.refreshList()
}

/** A purge runs only when the sheet and the preview on screen are both about the
 *  selected device. `sheet` and `preview` are the handles each was read for. */
export function canPurge(selected: string | null, sheet: string | undefined, preview: string): boolean {
  return selected !== null && sheet === selected && preview === selected
}

// -- A level that could not be saved (items.id=952) -----------------------------------
// The user must not have to remember to set a level again, so a save that failed is
// said on the device list, also when the user had left the device. It stays until it
// is dismissed or a level is saved for that device. Requests are numbered in the order
// they were made, so a save answers only for the failures before it.

export type LevelSaves = Record<string, { failed: number; saved: number }>

const entry = (s: LevelSaves, handle: string) => s[handle] ?? { failed: 0, saved: 0 }

export function levelNotSaved(s: LevelSaves, handle: string, request: number): LevelSaves {
  const e = entry(s, handle)
  return { ...s, [handle]: { ...e, failed: Math.max(e.failed, request) } }
}

export function levelSaved(s: LevelSaves, handle: string, request: number): LevelSaves {
  const e = entry(s, handle)
  return { ...s, [handle]: { ...e, saved: Math.max(e.saved, request) } }
}

export function levelNoticeDismissed(s: LevelSaves, handle: string): LevelSaves {
  return levelSaved(s, handle, entry(s, handle).failed)
}

/** The devices whose list line shows. */
export function unsavedLevels(s: LevelSaves): string[] {
  return Object.keys(s).filter((handle) => s[handle].failed > s[handle].saved)
}

/** The failures outlive the screen: closing the device list must not lose them. Kept
 *  per Persona and Focus (`scope`), handles and request numbers only. */
export function levelSaveStore() {
  const none: LevelSaves = {}
  const scopes = new Map<string, LevelSaves>()
  const listeners = new Set<() => void>()
  let requests = 0
  return {
    nextRequest: () => ++requests,
    get: (scope: string): LevelSaves => scopes.get(scope) ?? none,
    update(scope: string, change: (s: LevelSaves) => LevelSaves) {
      scopes.set(scope, change(scopes.get(scope) ?? none))
      listeners.forEach((l) => l())
    },
    subscribe(listener: () => void) {
      listeners.add(listener)
      return () => void listeners.delete(listener)
    },
  }
}

// -- Form text (items.id=952) -----------------------------------------------------------
// What is typed into a device's forms belongs to one visit: going back to the list,
// by any path, drops it, so a value typed for one device cannot be added to another.

export interface DeviceForms {
  renaming: boolean
  renameDraft: string
  editingField: string | null
  editDraft: string
  addField: string
  addValue: string
}

export const EMPTY_FORMS: DeviceForms = {
  renaming: false,
  renameDraft: '',
  editingField: null,
  editDraft: '',
  addField: '',
  addValue: '',
}

export interface HeldForms {
  /** The device on screen, or null for the list. */
  device: string | null
  forms: DeviceForms
}

/** `held`, the same object, while the screen stays on its device; empty forms once it
 *  does not. */
export function formsFor(held: HeldForms, selected: string | null): HeldForms {
  return held.device === selected ? held : { device: selected, forms: EMPTY_FORMS }
}
