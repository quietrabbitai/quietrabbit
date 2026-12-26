// Plain-assertion test for viewClose.ts (items.id=1088):
//   node --experimental-strip-types src/library/viewClose.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { escapeClosesView } from './viewClose.ts'

assert.equal(escapeClosesView('Escape', 'view', 'idle'), true)
assert.equal(escapeClosesView('Escape', 'view', 'passed'), true)
assert.equal(escapeClosesView('Escape', 'view', 'awaiting-consent'), false, "the dialog's own Escape")
assert.equal(escapeClosesView('Escape', 'import', 'idle'), false)
assert.equal(escapeClosesView('Escape', null, 'idle'), false)
assert.equal(escapeClosesView('Enter', 'view', 'idle'), false)

// items.id=1051: the export panel closes as Cancel does, not while saving.
assert.equal(escapeClosesView('Escape', 'export', 'idle'), true)
assert.equal(escapeClosesView('Escape', 'export', 'idle', true), false)
assert.equal(escapeClosesView('Escape', 'export', 'awaiting-consent'), false)

const read = (name: string) => readFileSync(new URL(name, import.meta.url), 'utf8')
const pane = read('./LibraryPane.tsx')
assert.match(pane, /const closeView = useCallback\(/)
assert.match(pane, /onClick=\{closeView\}/)
assert.match(pane, /escapeClosesView\(e\.key, action, copyState\.phase, saving\)/)
assert.match(pane, /row\?\.focus\(\)/, 'focus goes back to the row')
assert.match(pane, /scrollIntoView\(\{ block: 'nearest' \}\)/)
const panel = read('./ExportPanel.tsx')
assert.match(panel, /state\.phase === 'saving' && <p data-export-saving/)
assert.match(panel, /\(state\.phase === 'saved' \|\| state\.phase === 'failed'\) && \(/, 'a Close button')
assert.match(pane, /onClose=\{closeView\}/, 'and focus goes back to the row')
assert.match(pane, /const refreshList[\s\S]{0,200}sourceViewRef\.current/)
assert.ok(read('./DocumentRow.tsx').includes('data-output-id={output.id}'))
assert.equal(typeof JSON.parse(read('../i18n/en.json')).navShell.libraryPane.closeView, 'string')

console.log('viewClose.test.ts: ok')
