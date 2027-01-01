// Source pins for the per-panel error boundary (items.id=696, task 227 (a)):
// one failing panel shows its own notice and leaves the other panels, and what
// was typed in them, as they were. The app-wide boundary (errorScreen.test.ts)
// stays as the last resort.
//   node --experimental-strip-types src/panelBoundary.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const read = (name: string) => readFileSync(new URL(name, import.meta.url), 'utf8')

const boundary = read('./ErrorBoundary.tsx')
const panel = boundary.slice(boundary.indexOf('export class PanelBoundary'))
assert.ok(panel.startsWith('export class PanelBoundary'), 'a panel boundary exists')
// It keeps nothing of the error, logs nothing itself (createRoot's onCaughtError
// logs one fixed line for every boundary), and can be tried again.
assert.match(panel, /static getDerivedStateFromError\(\) \{\s*return \{ failed: true \}/)
assert.ok(!/console\.|componentDidCatch\([a-z]/.test(panel), 'no error text is kept or logged')
assert.match(panel, /this\.setState\(\{ failed: false \}\)/, 'Try again draws the panel again')
// A native Cloud Chat pane is drawn above the webview: the boundary around it
// takes the pane off the screen, the others leave a working pane alone.
assert.match(panel, /if \(this\.props\.hidesPanes\) \{?\s*commands\.setPaneLayout\(\[\]/)
// The root boundary is still there.
assert.match(read('./main.tsx'), /<ErrorBoundary>\s*<App \/>\s*<\/ErrorBoundary>/)

// Every panel that holds typed work has its own boundary.
const within = (file: string, element: string, attrs = '') => {
  const src = read(file)
  const re = new RegExp(`<PanelBoundary${attrs}>\\s*<${element}\\b`)
  assert.match(src, re, `${file}: ${element} is inside its own PanelBoundary`)
}
within('./navShell/WorkspaceShell.tsx', 'ActiveBoardPane', ' key="board-boundary"')
within('./navShell/WorkspaceShell.tsx', 'CloudChatAccessPane', ' key="cloud-chat-access-pane" hidesPanes')
within('./navShell/WorkspaceShell.tsx', 'HistoryScreen', ' key="history-boundary"')
within('./navShell/NavShell.tsx', 'FirstPersonaCard')
within('./navShell/NavShell.tsx', 'StepReviewHost', ' key=\\{`review-\\$\\{navState\\.activePersonaId\\}`\\}')
within('./navShell/NavShell.tsx', 'AccountSecurityScreen')

// The notice's words exist, and are not the whole-screen ones.
const en = JSON.parse(read('./i18n/en.json'))
for (const key of ['title', 'body', 'retry']) {
  assert.equal(typeof en.panelError?.[key], 'string', `panelError.${key}`)
  assert.ok(panel.includes(`t('panelError.${key}')`) || boundary.includes(`t('panelError.${key}')`), key)
}
assert.notEqual(en.panelError.title, en.errorScreen.title)

console.log('panelBoundary.test.ts: ok')
