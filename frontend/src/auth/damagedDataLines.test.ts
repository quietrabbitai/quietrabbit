// Plain-assertion test for damagedDataLines.ts (items.id=1028):
//
//   node --experimental-strip-types src/auth/damagedDataLines.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { allDamagedSuffixes, damagedLines } from './damagedDataLines.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const en = JSON.parse(fs.readFileSync(path.join(here, '..', 'i18n', 'en.json'), 'utf8')) as {
  auth: { damagedData: { confirm: Record<string, string>; notice: Record<string, string> } }
}

for (const suffix of allDamagedSuffixes()) {
  for (const screen of ['confirm', 'notice'] as const) {
    assert.ok(
      typeof en.auth.damagedData[screen][suffix] === 'string',
      `en.json auth.damagedData.${screen}.${suffix} is missing`,
    )
  }
}

assert.deepEqual(
  damagedLines([
    { kind: 'chat_history', persona_name: 'Home' },
    { kind: 'saved_connections', persona_name: null },
  ]),
  [
    { suffix: 'chatHistory', personaName: 'Home' },
    { suffix: 'savedConnections', personaName: null },
  ],
)

console.log('damagedDataLines.test.ts: all assertions passed')

// items.id=1083 (hand check): the app centres its text, so the list says left
// for itself; and the floating notice stays above the corner button.
{
  const css = fs.readFileSync(new URL('./DamagedData.css', import.meta.url), 'utf8')
  assert.match(css, /\.damaged-data \{[^}]*text-align: left;/)
  assert.match(css, /\.damaged-data--notice \{[^}]*bottom: 56px;/)
}
