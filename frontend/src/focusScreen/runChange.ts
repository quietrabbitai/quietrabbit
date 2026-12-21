// The per-run change the Focus screen sends (items.id=902, run_change of
// submit_launch_answers). No React: runChange.test.ts covers it.
//
// The screen owns the WHOLE per-run change (design D3 A, built in launch_config.rs):
// it always sends every setting that differs from the usual ones, and null when
// none does, which clears the stored change. Only the six visible settings exist
// here: no temperature, tier, destination or anything else, and a step id the
// shipped scales do not list is refused before it is sent (the backend refuses it
// again).
import type { DocumentSettingName, DocumentSettingScale, Settings } from '../bindings.ts'

export const VISIBLE_SETTINGS: readonly DocumentSettingName[] = [
  'directness',
  'formality',
  'pacing',
  'tone',
  'length',
  'latitude',
]

export type SettingChoice = Partial<Record<DocumentSettingName, string>>

export type RunChangeResult = { ok: true; value: string | null } | { ok: false; setting: string }

function stepsOf(scales: readonly DocumentSettingScale[], name: DocumentSettingName): readonly string[] {
  return scales.find((s) => s.setting === name)?.steps ?? []
}

/** The run_change for `chosen` over `usual`: the settings that differ, as a small
 *  JSON object, or null when nothing differs. */
export function buildRunChange(
  usual: Settings,
  chosen: SettingChoice,
  scales: readonly DocumentSettingScale[],
): RunChangeResult {
  const out: SettingChoice = {}
  for (const key of Object.keys(chosen)) {
    if (!(VISIBLE_SETTINGS as readonly string[]).includes(key)) return { ok: false, setting: key }
    const name = key as DocumentSettingName
    const value = chosen[name]
    if (value === undefined) continue
    if (!stepsOf(scales, name).includes(value)) return { ok: false, setting: name }
    if (value !== usual[name]) out[name] = value
  }
  const keys = VISIBLE_SETTINGS.filter((n) => out[n] !== undefined)
  if (keys.length === 0) return { ok: true, value: null }
  const ordered: SettingChoice = {}
  for (const k of keys) ordered[k] = out[k]
  return { ok: true, value: JSON.stringify(ordered) }
}

/** Read a stored run_change back into a choice. Anything that is not a small
 *  object of visible settings with known steps reads as no change. */
export function parseRunChange(raw: string | null, scales: readonly DocumentSettingScale[]): SettingChoice {
  if (raw === null) return {}
  let parsed: unknown
  try {
    parsed = JSON.parse(raw)
  } catch {
    return {}
  }
  if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) return {}
  const out: SettingChoice = {}
  for (const [key, value] of Object.entries(parsed)) {
    if (!(VISIBLE_SETTINGS as readonly string[]).includes(key) || typeof value !== 'string') return {}
    if (!stepsOf(scales, key as DocumentSettingName).includes(value)) return {}
    out[key as DocumentSettingName] = value
  }
  return out
}
