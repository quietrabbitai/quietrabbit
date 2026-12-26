// items.id=1098: where the Library draws what belongs to a chosen row:
//   node --experimental-strip-types src/library/panelPlacement.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const read = (name: string) => readFileSync(new URL(name, import.meta.url), 'utf8')
const pane = read('./LibraryPane.tsx')
const css = read('./LibraryPane.css')

// An opened document takes the place of the list, which stays mounted.
assert.match(pane, /<ul className="library-pane__list" hidden=\{viewing\}>/)
assert.match(css, /\.library-pane__list\[hidden\] \{\s*display: none;/)
assert.match(pane, /closeRef\.current\?\.focus\(/, 'the keyboard follows into the document')
assert.match(css, /\.library-pane__view-bar \{[^}]*position: sticky/, 'Close stays reachable')
assert.match(css, /\.library-pane__view \{[^}]*overflow: visible/, 'or sticky has nothing to stick to')

// The export and import panels and the copy notice stand in the row's item.
const list = pane.slice(pane.indexOf('<ul className="library-pane__list"'), pane.indexOf('</ul>'))
assert.match(list, /output\.id === selectedOutputId && !viewing && rowPanels/)
const panels = pane.slice(pane.indexOf('const rowPanels ='), pane.indexOf('const rowListed ='))
for (const part of ['{copyNotice}', '<ExportPanel', "action === 'import'"]) {
  assert.ok(panels.includes(part), part)
}
assert.match(panels, /<BroughtIntoView/)
// Nothing for a listed row is drawn after the list.
const after = pane.slice(pane.indexOf('</ul>'))
assert.ok(!after.includes('<ExportPanel') && !after.includes('<CopyReviewNotice'))
assert.match(after, /!rowListed && !viewing && rowPanels/)
assert.match(read('./BroughtIntoView.tsx'), /new ResizeObserver\([\s\S]*scrollIntoView\(\{ block: 'nearest' \}\)/)

console.log('panelPlacement.test.ts: ok')
