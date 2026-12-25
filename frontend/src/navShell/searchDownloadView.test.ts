// items.id=1098: node --experimental-strip-types src/navShell/searchDownloadView.test.ts
import assert from 'node:assert/strict'
import { downloadPercent, downloadView } from './searchDownloadView.ts'

const status = (state: string, offer_hidden = false) =>
  ({ state, offer_hidden, task_id: null }) as Parameters<typeof downloadView>[0]['status']
const view = (
  state: string,
  extra: { hidden?: boolean; searching?: boolean; details?: boolean; failed?: boolean } = {},
) =>
  downloadView({
    status: status(state, extra.hidden),
    searching: extra.searching ?? false,
    details: extra.details ?? false,
    failed: extra.failed ?? false,
  })

// The offer stands under results only, and "Not now" leaves a small link.
assert.equal(view('not_installed'), 'none')
assert.equal(view('not_installed', { searching: true }), 'offer')
assert.equal(view('not_installed', { searching: true, hidden: true }), 'link')
assert.equal(view('not_installed', { hidden: true }), 'link')
assert.equal(view('not_installed', { hidden: true, details: true }), 'details')
assert.equal(view('not_installed', { failed: true }), 'failed')
assert.equal(view('downloading', { details: true, failed: true }), 'downloading')
assert.equal(view('installed'), 'remove')
assert.equal(view('installed', { searching: true }), 'none')
assert.equal(view('unavailable', { searching: true }), 'none')
assert.equal(downloadView({ status: null, searching: true, details: false, failed: false }), 'none')

assert.equal(downloadPercent(0, 8_000, 8_000), 0)
assert.equal(downloadPercent(0, 310_000_000, 620_000_000), 50)
assert.equal(downloadPercent(50, 400, 400), 50)
assert.equal(downloadPercent(50, null, null), 50)
console.log('searchDownloadView.test.ts: ok')
