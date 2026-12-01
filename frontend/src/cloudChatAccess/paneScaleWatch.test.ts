// Plain-assertion test for paneScaleWatch.ts (items.id=1006), matching
// popupCloseKey.test.ts's convention.
//
//   node --experimental-strip-types src/cloudChatAccess/paneScaleWatch.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import { watchDevicePixelRatio } from './paneScaleWatch.ts'

class FakeSource {
  devicePixelRatio = 2
  armed: { query: string; listener: () => void }[] = []
  matchMedia(query: string) {
    return {
      addEventListener: (_: 'change', listener: () => void) => {
        this.armed.push({ query, listener })
      },
      removeEventListener: (_: 'change', listener: () => void) => {
        this.armed = this.armed.filter((a) => a.listener !== listener)
      },
    }
  }
  change(to: number) {
    this.devicePixelRatio = to
    for (const a of [...this.armed]) a.listener()
  }
}

const source = new FakeSource()
let calls = 0
const stop = watchDevicePixelRatio(source, () => {
  calls += 1
})
assert.deepEqual(source.armed.map((a) => a.query), ['(resolution: 2dppx)'])
assert.equal(calls, 0)

source.change(1)
assert.equal(calls, 1)
assert.deepEqual(source.armed.map((a) => a.query), ['(resolution: 1dppx)'])

source.change(2)
assert.equal(calls, 2, 'the re-armed query fires too')

stop()
assert.equal(source.armed.length, 0)

console.log('paneScaleWatch.test.ts: all assertions passed')
