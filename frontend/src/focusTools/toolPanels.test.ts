// The Focus tools slot registry (items.id=902 step 11, design D7 A).
//   node --experimental-strip-types src/focusTools/toolPanels.test.ts
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { KNOWN_TOOL_PANELS, TOOL_PANEL_LAYOUT, isKnownToolPanel, panelsToMount, slotLayout } from './toolPanels.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const repo = path.resolve(here, '..', '..', '..')
const read = (rel: string) => fs.readFileSync(path.join(repo, rel), 'utf8')

// -- Parity with the Rust list ---------------------------------------------------
// focus_display.rs: `pub const KNOWN_TOOL_PANELS: [&str; N] = ["a", "b"];`
const rust = read('src-tauri/src/conductor/focus_display.rs')
const m = rust.match(/pub const KNOWN_TOOL_PANELS: \[&str; (\d+)\] = \[([^\]]*)\]/)
assert.ok(m, 'KNOWN_TOOL_PANELS not found in focus_display.rs')
const rustIds = [...m[2].matchAll(/"([^"]+)"/g)].map((x) => x[1])
assert.equal(rustIds.length, Number(m[1]))
assert.deepEqual([...KNOWN_TOOL_PANELS], rustIds, 'frontend and Rust KNOWN_TOOL_PANELS differ')

// Every panel the shipped data seeds is one this build knows.
const schemaDir = path.join(repo, 'src-tauri', 'schema')
const seeded: string[] = []
for (const file of fs.readdirSync(schemaDir)) {
  const sql = fs.readFileSync(path.join(schemaDir, file), 'utf8')
  for (const row of sql.matchAll(/INSERT (?:OR \w+ )?INTO focus_tool_panels[^;]*?VALUES([^;]*)/gi)) {
    for (const tuple of row[1].matchAll(/\(\s*'[^']*'\s*,\s*'([^']*)'\s*,\s*\d+\s*\)/g)) seeded.push(tuple[1])
  }
}
assert.ok(seeded.length > 0, 'no focus_tool_panels seed rows found')
for (const id of seeded) assert.ok(isKnownToolPanel(id), `seeded panel ${id} is not known`)

// -- Every known id has a layout and a component -----------------------------------
for (const id of KNOWN_TOOL_PANELS) {
  assert.ok(TOOL_PANEL_LAYOUT[id] === 'inline' || TOOL_PANEL_LAYOUT[id] === 'full_height', id)
}
const slot = fs.readFileSync(path.join(here, 'FocusToolsSlot.tsx'), 'utf8')
for (const id of KNOWN_TOOL_PANELS) {
  assert.ok(slot.includes(`case '${id}':`), `FocusToolsSlot.tsx has no case for ${id}`)
}

// -- What gets mounted -----------------------------------------------------------
assert.deepEqual(panelsToMount([]), [])
assert.deepEqual(panelsToMount(['collection_consent']), ['collection_consent'])
assert.deepEqual(panelsToMount(['not_a_panel', 'collection_consent', 'collection_consent']), ['collection_consent'])
assert.deepEqual(panelsToMount(['not_a_panel', '']), [])
assert.equal(isKnownToolPanel('Collection_Consent'), false)
assert.equal(slotLayout([]), 'inline')
assert.equal(slotLayout(['collection_consent']), 'inline')

// -- The chat mounts the slot, never a panel directly ------------------------------
const chatPane = read('frontend/src/chat/ChatPane.tsx')
assert.ok(chatPane.includes('<FocusToolsSlot'), 'ChatPane does not mount the Focus tools slot')
assert.ok(!chatPane.includes('CollectionConsentSection'), 'ChatPane mounts the consent panel directly')
// No frontend file decides by Focus id which panel to show.
for (const file of ['FocusToolsSlot.tsx', 'useFocusToolPanels.ts', 'toolPanels.ts']) {
  const src = fs.readFileSync(path.join(here, file), 'utf8')
  assert.ok(!/['"](tech-support|quiet-rabbit-chat|writing-assistant)['"]/.test(src), `${file} names a Focus id`)
}

console.log('toolPanels.test.ts: all assertions passed')
