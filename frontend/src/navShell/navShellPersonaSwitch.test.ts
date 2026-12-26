// items.id=1083: the damaged-file notice of a Persona stood twice and stayed after
// a Persona switch, because two siblings in NavShell had the same React key.
//
//   node --experimental-strip-types src/navShell/navShellPersonaSwitch.test.ts
//
// Part 1 renders the REAL NavShell, DamagedPersonaFiles, StepReviewHost and
// useStepReview with the real React and react-dom. The .tsx files are turned into
// CommonJS by the typescript package and react-dom draws into the small stand-in
// DOM below. Stubbed: the backend commands, Tauri events, translation,
// WorkspaceShell (only its Persona switch), PrivacyGuardianModal and the screens
// that are not under test.
//
// WHAT THIS DOES NOT SHOW: layout, a real webview, real clicks (buttons are
// pressed through their React handler), or the real backend.
//
// Part 2 reads every .tsx under src/ and fails when two children of one element
// are written with the same key expression. It cannot see two different
// expressions that have the same value.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import { createRequire } from 'node:module'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import ts from 'typescript'

const SRC_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const require = createRequire(import.meta.url)

// ---- stand-in DOM: only what react-dom needs to create, move and remove nodes.

class Node {
  childNodes: Node[] = []
  parentNode: Node | null = null
  style: Record<string, unknown> = { setProperty: () => undefined }
  data = ''
  namespaceURI = 'http://www.w3.org/1999/xhtml'
  nodeType: number
  nodeName: string
  tagName: string
  ownerDocument: Node | null
  constructor(nodeType: number, name: string, ownerDocument: Node | null) {
    this.nodeType = nodeType
    this.nodeName = name.toUpperCase()
    this.tagName = this.nodeName
    this.ownerDocument = ownerDocument
  }
  appendChild(child: Node) {
    return this.insertBefore(child, null)
  }
  insertBefore(child: Node, before: Node | null) {
    child.parentNode?.removeChild(child)
    const at = before ? this.childNodes.indexOf(before) : this.childNodes.length
    this.childNodes.splice(at, 0, child)
    child.parentNode = this
    return child
  }
  removeChild(child: Node) {
    this.childNodes.splice(this.childNodes.indexOf(child), 1)
    child.parentNode = null
    return child
  }
  get firstChild() {
    return this.childNodes[0] ?? null
  }
  set nodeValue(value: string) {
    this.data = value
  }
  get textContent(): string {
    return this.nodeType === 3 ? this.data : this.childNodes.map((c) => c.textContent).join('')
  }
  set textContent(value: string) {
    this.childNodes = []
    if (value) this.appendChild(textNode(value, this.ownerDocument))
  }
  className = ''
  setAttribute(name: string, value: string) {
    if (name === 'class') this.className = value
  }
  removeAttribute() {}
  addEventListener() {}
  removeEventListener() {}
}

function textNode(value: string, owner: Node | null) {
  const node = new Node(3, '#text', owner)
  node.data = value
  return node
}

const doc = new Node(9, '#document', null) as Node & Record<string, unknown>
doc.createElement = (name: string) => new Node(1, name, doc)
doc.createElementNS = (_ns: string, name: string) => new Node(1, name, doc)
doc.createTextNode = (value: string) => textNode(value, doc)
doc.createComment = () => new Node(8, '#comment', doc)
doc.documentElement = new Node(1, 'html', doc)
const globals = globalThis as unknown as Record<string, unknown>
globals.document = doc
globals.window = { document: doc, HTMLIFrameElement: class {}, addEventListener() {} }
globals.IS_REACT_ACT_ENVIRONMENT = true

function all(node: Node, match: (n: Node) => boolean): Node[] {
  const here = match(node) ? [node] : []
  return [...here, ...node.childNodes.flatMap((c) => all(c, match))]
}

// ---- the stubs.

const DAMAGED_PERSONA = 'persona-damaged'
const HEALTHY_PERSONA = 'persona-healthy'
const damaged = new Set(['chat_history'])
const listeners = new Set<object>()
const answered: string[] = []
let switchPersona: (id: string) => void = () => assert.fail('WorkspaceShell is not mounted')

const ok = <T>(data: T) => Promise.resolve({ status: 'ok' as const, data })
const commands = {
  listPersonas: () => ok([{ persona_id: DAMAGED_PERSONA }, { persona_id: HEALTHY_PERSONA }]),
  getHealth: () => ok({ privacy_filter: null }),
  listDamagedPersonaFiles: (id: string) => ok(id === DAMAGED_PERSONA ? [...damaged] : []),
  setAsideDamagedPersonaFile: (_id: string, kind: string) => {
    damaged.delete(kind)
    return ok(null)
  },
  // The healthy Persona has one review waiting; the damaged one has none.
  listPendingStepReviews: (id: string) =>
    ok(
      id === HEALTHY_PERSONA
        ? [{ run_id: 'run-1', review_id: 'review-1', state: 'ready', spans: [] }]
        : [],
    ),
  submitElementConsentDecision: () => {
    answered.push('answer')
    return ok({ remember_failed: 0 })
  },
  declineStepReview: () => {
    answered.push('decline')
    return ok(true)
  },
}

const react = require('react')
const nothing = () => null
const stubs: Record<string, unknown> = {
  '../bindings': { commands },
  '@tauri-apps/api/event': {
    listen: () => {
      const listener = {}
      listeners.add(listener)
      return Promise.resolve(() => listeners.delete(listener))
    },
  },
  'react-i18next': { useTranslation: () => ({ t: (key: string) => key }) },
  './WorkspaceShell': {
    WorkspaceShell: (props: { onActivePersonaIdChange: (id: string) => void }) => {
      switchPersona = props.onActivePersonaIdChange
      return null
    },
  },
  '../cloudChatAccess/PrivacyGuardianModal': {
    PrivacyGuardianModal: () => react.createElement('dialog', null),
  },
  '../auth/AccountSecurityScreen': { AccountSecurityScreen: nothing },
  './PhraseReminder': { PhraseReminder: () => react.createElement('aside', null) },
  './persona/FirstPersonaCard': { FirstPersonaCard: nothing },
}

// ---- a loader for the real source files.

const loaded = new Map<string, { exports: Record<string, unknown> }>()

function load(file: string): Record<string, unknown> {
  const known = loaded.get(file)
  if (known) return known.exports
  const module = { exports: {} as Record<string, unknown> }
  loaded.set(file, module)
  const code = ts.transpileModule(fs.readFileSync(file, 'utf8'), {
    fileName: file,
    compilerOptions: {
      module: ts.ModuleKind.CommonJS,
      target: ts.ScriptTarget.ES2023,
      jsx: ts.JsxEmit.ReactJSX,
    },
  }).outputText
  const from = (name: string): unknown => {
    if (name in stubs) return stubs[name]
    if (name.endsWith('.css')) return {}
    if (!name.startsWith('.')) return require(name)
    const base = path.resolve(path.dirname(file), name)
    const found = ['', '.ts', '.tsx'].map((e) => base + e).find((f) => fs.existsSync(f))
    assert.ok(found, `${file}: cannot load ${name}`)
    return load(found)
  }
  new Function('require', 'module', 'exports', code)(from, module, module.exports)
  return module.exports
}

// ---- part 1: the behaviour.

const errors: string[] = []
console.error = (...args: unknown[]) => void errors.push(args.map(String).join(' '))

const { createRoot } = require('react-dom/client')
const { NavShell } = load(path.join(SRC_ROOT, 'navShell/NavShell.tsx'))
const { setCurrentUserId } = load(path.join(SRC_ROOT, 'navShell/navShellConfig.ts')) as {
  setCurrentUserId: (id: string) => void
}
const { isBlockingOverlayActive } = load(path.join(SRC_ROOT, 'auth/blockingOverlay.ts')) as {
  isBlockingOverlayActive: () => boolean
}
setCurrentUserId('made-up-user')

const container = new Node(1, 'div', doc)
const root = createRoot(container)
const act = (work: () => void) =>
  react.act(async () => {
    work()
    await new Promise((resolve) => setTimeout(resolve, 0))
  })
const render = (phraseReminder: string | null) =>
  act(() => root.render(react.createElement(NavShell, { onSignOut: nothing, phraseReminder })))
const pick = (id: string) => act(() => switchPersona(id))

const notices = () => all(container, (n) => n.className.includes('damaged-data--notice'))
const modals = () => all(container, (n) => n.nodeName === 'DIALOG')
// What StepReviewHost holds open: two event listeners, and NavShell itself one.
const LIVE_LISTENERS = 3

function expectDamaged(step: string) {
  assert.equal(notices().length, 1, `${step}: one notice of the damaged Persona`)
  assert.equal(modals().length, 0, `${step}: no review of the other Persona`)
  assert.equal(isBlockingOverlayActive(), false, `${step}: the blocking layer is released`)
  assert.equal(listeners.size, LIVE_LISTENERS, `${step}: one review host listens`)
}

function expectHealthy(step: string) {
  assert.equal(notices().length, 0, `${step}: no notice of the other Persona`)
  assert.equal(modals().length, 1, `${step}: its review, once`)
  assert.equal(isBlockingOverlayActive(), true, `${step}: the blocking layer is held`)
  assert.equal(listeners.size, LIVE_LISTENERS, `${step}: one review host listens`)
}

await render('unconfirmed')
await pick(DAMAGED_PERSONA)
expectDamaged('first pick')

// A sibling above goes away, with the same Persona open.
await render(null)
expectDamaged('after the phrase reminder went')

await pick(HEALTHY_PERSONA)
expectHealthy('switched to the healthy Persona')
await pick(DAMAGED_PERSONA)
expectDamaged('switched back')

await act(() => {
  const [button] = all(notices()[0], (n) => n.nodeName === 'BUTTON')
  const props = Object.entries(button).find(([key]) => key.startsWith('__reactProps'))
  assert.ok(props, 'the button has its React props')
  ;(props[1] as { onClick: () => void }).onClick()
})
assert.equal(notices().length, 1, 'set aside: still one notice')
assert.equal(notices()[0].textContent, 'navShell.damagedPersonaFile.restart')

await pick(HEALTHY_PERSONA)
expectHealthy('after setting aside, the healthy Persona')
await pick(DAMAGED_PERSONA)
assert.equal(notices().length, 0, 'the file is set aside: no notice on return')
assert.equal(modals().length, 0)
assert.deepEqual(answered, [], 'no review was answered by switching')

await act(() => root.unmount())
assert.equal(listeners.size, 0, 'every listener is detached')
assert.deepEqual(errors, [], 'React reported no error')

// ---- part 2: no two children of one element with the same key expression.

/** The key expressions of the elements one child position can show. */
function keysOf(node: ts.Node, source: ts.SourceFile): string[] {
  if (ts.isJsxElement(node) || ts.isJsxSelfClosingElement(node)) {
    const opening = ts.isJsxElement(node) ? node.openingElement : node
    return opening.attributes.properties
      .filter((p): p is ts.JsxAttribute => ts.isJsxAttribute(p) && p.name.getText(source) === 'key')
      .map((p) => p.initializer?.getText(source) ?? '')
  }
  if (ts.isJsxExpression(node)) return node.expression ? keysOf(node.expression, source) : []
  if (ts.isParenthesizedExpression(node)) return keysOf(node.expression, source)
  if (ts.isBinaryExpression(node)) return keysOf(node.right, source)
  // The two sides of a ?: are never on screen together.
  if (ts.isConditionalExpression(node)) {
    return [...new Set([...keysOf(node.whenTrue, source), ...keysOf(node.whenFalse, source)])]
  }
  // A list made by map() has its own key space.
  return []
}

function sameKeys(file: string, text: string): string[] {
  const source = ts.createSourceFile(file, text, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX)
  const found: string[] = []
  const visit = (node: ts.Node) => {
    if (ts.isJsxElement(node) || ts.isJsxFragment(node)) {
      const seen = new Set<string>()
      for (const child of node.children) {
        for (const key of keysOf(child, source)) {
          const line = source.getLineAndCharacterOfPosition(child.getStart(source)).line + 1
          if (seen.has(key)) found.push(`${file}:${line} key=${key}`)
          seen.add(key)
        }
      }
    }
    ts.forEachChild(node, visit)
  }
  visit(source)
  return found
}

assert.equal(sameKeys('x.tsx', '<m>{a && <A key={id} />}<p />{b && <B key={id} />}</m>').length, 1)
assert.equal(sameKeys('x.tsx', '<m>{a ? <A key={id} /> : <B key={id} />}</m>').length, 0)

const tsx = fs
  .readdirSync(SRC_ROOT, { recursive: true, encoding: 'utf8' })
  .filter((f) => f.endsWith('.tsx'))
assert.ok(tsx.includes(path.join('navShell', 'NavShell.tsx')))
// One `view` value at a time shows, so these are never two elements at once.
const oneAtATime = (found: string) =>
  found.startsWith(path.join('navShell', 'HistoryScreen.tsx') + ':') &&
  found.endsWith(' key={libraryFilter}')
assert.deepEqual(
  tsx
    .flatMap((f) => sameKeys(f, fs.readFileSync(path.join(SRC_ROOT, f), 'utf8')))
    .filter((found) => !oneAtATime(found)),
  [],
  'two siblings with the same key: React leaves elements behind when it changes',
)

console.log('navShellPersonaSwitch: ok')
