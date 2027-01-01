// items.id=1105. Run: node --experimental-strip-types src/modelDownload/modelDownloadView.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { cardView, gigabytes, modelDownloadView } from './modelDownloadView.ts'
import type { OptionalModelStatus } from '../bindings.ts'

const base: OptionalModelStatus = {
  focus_id: 'f',
  provider_id: 'p',
  model_name: 'm',
  licence: 'l',
  download_megabytes: 8020,
  state: 'not_installed',
  task_id: null,
  suits_computer: true,
  enough_space: true,
}
const with_ = (change: Partial<OptionalModelStatus>) => ({ ...base, ...change })

assert.equal(cardView(base, false, false), 'offer')
assert.equal(cardView(base, true, false), 'failed')
assert.equal(cardView(with_({ suits_computer: false }), false, false), 'none')
assert.equal(cardView(with_({ enough_space: false }), false, false), 'no_space')
assert.equal(cardView(with_({ enough_space: null }), false, false), 'offer')
assert.equal(cardView(with_({ state: 'turned_off' }), false, false), 'turned_off')
assert.equal(cardView(with_({ state: 'turned_off', suits_computer: false }), false, false), 'none')
// Installed or downloading, started anywhere: never a second offer.
assert.equal(cardView(with_({ state: 'installed' }), false, false), 'none')
assert.equal(cardView(with_({ state: 'installed' }), false, true), 'installed')
assert.equal(cardView(with_({ state: 'downloading' }), false, false), 'downloading')
// Below the spec there is no card, but a download another screen started
// still shows its progress there.
assert.equal(cardView(with_({ state: 'downloading', suits_computer: false }), false, false), 'none')
assert.equal(
  modelDownloadView(with_({ state: 'downloading', suits_computer: false }), false),
  'downloading',
)
assert.equal(gigabytes(8020), '8')

// The shared part holds no wording of the card's.
for (const file of ['ModelDownload.tsx', 'useModelDownload.ts', 'modelDownloadView.ts']) {
  const text = readFileSync(new URL(file, import.meta.url), 'utf8')
  assert.doesNotMatch(text, /writingModelOffer|writing-assistant|gemma/i, file)
}
console.log('modelDownloadView.test.ts: all assertions passed')
