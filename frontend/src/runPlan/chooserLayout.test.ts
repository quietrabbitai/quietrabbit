// Source pins (items.id=1088): the chooser fits its window, scrolls inside and
// keeps its buttons outside the scrolling part.
//   node --experimental-strip-types src/runPlan/chooserLayout.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const read = (name: string) => readFileSync(new URL(name, import.meta.url), 'utf8')
const screen = read('./StrategyChooser.tsx')
const body = screen.indexOf('className="run-plan__body"')
const actions = screen.lastIndexOf('className="run-plan__actions"')
assert.ok(body > 0 && actions > body)
assert.match(screen.slice(body - 40, body + 200), /tabIndex=\{0\}/, 'scrolls by keyboard with no card to focus')
// The body closes before the refusal of an approval and before the buttons.
assert.match(screen, /<\/div>\s*\{state\.error && \(/)

const css = read('./runPlan.css')
const rule = (selector: string) => css.match(new RegExp(`\\n\\${selector} \\{([^}]*)\\}`))?.[1] ?? ''
assert.match(rule('.run-plan'), /min-height: 0;/)
assert.match(rule('.run-plan'), /overflow-y: auto;/)
assert.match(rule('.run-plan__body'), /overflow-y: auto;/)
assert.match(rule('.run-plan__body'), /min-height: 6rem;/)
assert.match(css, /\.run-plan__body > \* \{\s*flex-shrink: 0;/)
assert.match(css, /\.run-plan > :not\(\.run-plan__body\) \{\s*flex-shrink: 0;/)

console.log('chooserLayout.test.ts: ok')
