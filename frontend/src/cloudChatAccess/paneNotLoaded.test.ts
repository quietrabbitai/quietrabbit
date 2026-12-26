// Plain-assertion test for a Cloud Chat page that was not loaded
// (items.id=1093).
//
//   node --experimental-strip-types src/cloudChatAccess/paneNotLoaded.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
const read = (file: string) => fs.readFileSync(path.join(here, file), 'utf8')
const pane = read('../navShell/CloudChatAccessPane.tsx')
const pair = read('../navShell/useDominancePair.ts')

// The view asks for the panes it missed only after its listener is on.
assert.match(pane, /'cloud-chat-pane-not-loaded'[\s\S]{0,400}commands\.listUnloadedPanes\(\)/)
// The blank pane is not drawn over the message.
assert.match(pane, /if \(!body \|\| panesHidden \|\| activeNotLoaded\)/)
assert.match(pane, /handleRetry\(activeProviderId\)/)
// "Try again" opens a new pane only once the old one is closed, so the new one
// is held for its own site-data clear (Rust).
assert.match(pair, /close\(providerId, \(\) => \{\s*onClosed\?\.\(\)\s*openPane\(providerId, choice\)/)

console.log('paneNotLoaded: all assertions passed')
