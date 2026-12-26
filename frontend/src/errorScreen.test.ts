// Source pins for the screen shown after a render error (items.id=1088):
//   node --experimental-strip-types src/errorScreen.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const read = (name: string) => readFileSync(new URL(name, import.meta.url), 'utf8')
const main = read('./main.tsx')
assert.match(main, /<ErrorBoundary>\s*<App \/>\s*<\/ErrorBoundary>/, 'the app is inside the boundary')
assert.match(main, /onCaughtError: logRenderError/)
assert.match(main, /onUncaughtError: logRenderError/)

const screen = read('./ErrorBoundary.tsx')
assert.match(screen, /getDerivedStateFromError\(\)/, 'the error itself is never kept')
assert.match(screen, /window\.location\.reload\(\)/)
// The one allowed use of `location` (noUntrustedMarkup.test.ts).
assert.equal(screen.match(/location/g)?.length, 1)
assert.match(screen, /setPaneLayout\(\[\]/, 'no Cloud Chat pane stays over the screen')
// One fixed line: no error text, no stack, nothing the person typed.
assert.match(screen, /export function logRenderError\(\): void \{\s*console\.error\('A screen failed to draw\.'\)\s*\}/)
assert.equal(screen.match(/console\./g)?.length, 1)

const en = JSON.parse(read('./i18n/en.json')).errorScreen
for (const key of ['title', 'body', 'reload']) {
  assert.equal(typeof en[key], 'string', key)
  assert.ok(screen.includes(`t('errorScreen.${key}')`), key)
}

console.log('errorScreen.test.ts: ok')
