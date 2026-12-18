// node --experimental-strip-types src/focusScreen/runChange.test.ts
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import type { DocumentSettingScale, Settings } from '../bindings.ts'
import { buildRunChange, parseRunChange, VISIBLE_SETTINGS } from './runChange.ts'

// The shipped scales, read from the data file the backend uses.
const here = path.dirname(fileURLToPath(import.meta.url))
const data = JSON.parse(
  fs.readFileSync(path.join(here, '..', '..', '..', 'src-tauri', 'block_data', 'document_types.json'), 'utf8'),
)
const voice = data.scales.voice
const ids = (steps: { id: string }[]) => steps.map((s) => s.id)
const scales: DocumentSettingScale[] = [
  { setting: 'directness', steps: ids(voice.directness) },
  { setting: 'formality', steps: ids(voice.formality) },
  { setting: 'pacing', steps: ids(voice.pacing) },
  { setting: 'tone', steps: ids(voice.tone) },
  { setting: 'length', steps: data.scales.length },
  { setting: 'latitude', steps: ['strict', 'framed', 'free'] },
]
// Every visible setting has a scale in the data, and nothing else is visible.
assert.deepEqual(Object.keys(voice).sort(), ['directness', 'formality', 'pacing', 'tone'])
assert.deepEqual([...VISIBLE_SETTINGS].sort(), scales.map((s) => s.setting).sort())

const usual: Settings = data.types.find((t: { id: string }) => t.id === 'rma_letter').settings

// Nothing differs: null, which clears the stored change.
assert.deepEqual(buildRunChange(usual, {}, scales), { ok: true, value: null })
assert.deepEqual(buildRunChange(usual, { tone: usual.tone }, scales), { ok: true, value: null })

// Only what differs, in a fixed order.
assert.deepEqual(buildRunChange(usual, { tone: 'warm', directness: usual.directness, length: 'long' }, scales), {
  ok: true,
  value: '{"tone":"warm","length":"long"}',
})
assert.deepEqual(buildRunChange(usual, { latitude: 'free' }, scales), { ok: true, value: '{"latitude":"free"}' })

// Only visible settings with shipped steps: no temperature, tier or destination.
for (const bad of [{ temperature: '0.9' }, { tier: 'cloud' }, { destination: 'x' }]) {
  assert.equal(buildRunChange(usual, bad as never, scales).ok, false, JSON.stringify(bad))
}
assert.deepEqual(buildRunChange(usual, { tone: 'shouty' }, scales), { ok: false, setting: 'tone' })

// Parse back what was built; anything else reads as no change.
assert.deepEqual(parseRunChange('{"tone":"warm","length":"long"}', scales), { tone: 'warm', length: 'long' })
for (const raw of [null, '', 'not json', '[]', '"tone"', '{"tone":1}', '{"tone":"shouty"}', '{"temperature":"0.9"}']) {
  assert.deepEqual(parseRunChange(raw, scales), {}, String(raw))
}
// No number in a built change.
const built = buildRunChange(usual, { tone: 'firm', pacing: 'unhurried' }, scales)
assert.ok(built.ok && built.value !== null && !/\d/.test(built.value))

console.log('runChange.test.ts: all assertions passed')
