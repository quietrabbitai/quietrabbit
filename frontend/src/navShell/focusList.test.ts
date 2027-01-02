// items.id=580 with 400 (decisions.id=1052 point 2): "Your Focuses", the list and
// its one setting, and the check owed by items.id=533 as far as it concerns that
// setting: a value round-trips, loosening asks, Cancel reverts.
//
//   node --experimental-strip-types src/navShell/focusList.test.ts
//
// Part 1 checks which rows the list shows. Part 2 renders the REAL YourFocuses,
// FocusSettingsPane and FocusSettingsControls with the real React and react-dom,
// with the real English texts, in the small stand-in DOM below (the way of
// navShellPersonaSwitch.test.ts). The backend is a stand-in with the rules of
// commands/persona.rs and commands/consent.rs; the real one is held to the same
// rules in src-tauri/src/commands/your_focuses_tests.rs.
//
// WHAT THIS DOES NOT SHOW: layout, a real webview, real clicks (controls are used
// through their React handler).
import assert from 'node:assert/strict'
import fs from 'node:fs'
import { createRequire } from 'node:module'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import ts from 'typescript'
import { readYourFocuses } from './focusList.ts'

const SRC_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const require = createRequire(import.meta.url)

const PERSONA = 'persona-made-up'
const LADDER = ['local_only', 'anonymous_required', 'anonymous_preferred', 'unrestricted']
const LABELS = [
  'Local only — AI runs on this device',
  "Only providers that don't require an account",
  'Providers that do not require an account first, others allowed',
  'Any provider, including ones that require an account',
]

// ---- the stand-in backend.

interface Request {
  focus_id: string
  privacy_tier: string | null
  max_permitted_tier: string
}
const NAMES: Record<string, string> = {
  'api-chat': 'API Chat',
  'writing-assistant': 'Writing Assistant',
  'research-and-buy': 'Research & Buy',
  'quiet-rabbit-chat': 'Quiet Rabbit Chat',
  'made-up-local': 'Made-up Local Focus',
}
const stored: Record<string, string> = {
  'api-chat': 'anonymous_required',
  'cloud-chat': 'anonymous_required',
  'made-up-local': 'unrestricted',
  'quiet-rabbit-chat': 'anonymous_required',
  'research-and-buy': 'anonymous_required',
  'writing-assistant': 'anonymous_required',
}
// How many values each Focus can use, as the backend answers it.
const usable: Record<string, number> = {
  'api-chat': 4,
  'made-up-local': 1,
  'quiet-rabbit-chat': 2,
  'writing-assistant': 2,
}
const requests: Request[] = []
const answers: string[] = []
let nonce = 0
let refuseAnswer = false
let settingsError: string | null = null

const ok = <T>(data: T) => Promise.resolve({ status: 'ok' as const, data })
const err = (error: string) => Promise.resolve({ status: 'error' as const, error })
const info = (id: string) => ({
  focus_id: id,
  privacy_tier: 'yellow',
  max_permitted_tier: stored[id],
})
const commands = {
  listFocuses: () => ok(Object.keys(stored).map(info)),
  getFocusLaunchConfig: (id: string) =>
    id in NAMES ? ok({ focus_id: id, display_name: NAMES[id] }) : err('invalid_focus_id'),
  getFocusSettings: (_persona: string, id: string) =>
    settingsError !== null
      ? err(settingsError)
      : ok({
          settings: info(id),
          usable_values: LADDER.slice(0, usable[id]),
          is_web_search_choice: id === 'quiet-rabbit-chat',
        }),
  updateFocusSettings: (request: Request) => {
    requests.push(request)
    const [from, to] = [stored[request.focus_id], request.max_permitted_tier]
    if (LADDER.indexOf(to) > LADDER.indexOf(from)) {
      return err(
        JSON.stringify({
          persona_id: PERSONA,
          focus_id: request.focus_id,
          requested_privacy_tier: null,
          requested_focus_profile: null,
          requested_max_permitted_tier: to,
          existing_privacy_tier: 'yellow',
          existing_focus_profile: 'open',
          existing_max_permitted_tier: from,
          privacy_would_loosen: false,
          moves_to_protected: false,
          max_permitted_tier_would_loosen: true,
          nonce: `nonce-${++nonce}`,
        }),
      )
    }
    stored[request.focus_id] = to
    return ok(info(request.focus_id))
  },
  submitFrictionGateDecision: (answer: {
    decision: string
    nonce: string
    original_request: Request
  }) => {
    if (refuseAnswer || answer.nonce !== `nonce-${nonce}`) return err('friction_gate_nonce_invalid')
    answers.push(answer.decision)
    if (answer.decision === 'cancel') return ok(null)
    const { focus_id: id, max_permitted_tier: to } = answer.original_request
    stored[id] = to
    return ok(info(id))
  },
}

// ---- part 1: which rows the list shows.

type Backend = Parameters<typeof readYourFocuses>[0]
const backend = (over: object = {}) => ({ ...commands, ...over }) as unknown as Backend

assert.deepEqual(
  await readYourFocuses(backend(), PERSONA),
  {
    status: 'ok',
    rows: [
      { id: 'api-chat', name: 'API Chat' },
      { id: 'made-up-local', name: 'Made-up Local Focus' },
      { id: 'quiet-rabbit-chat', name: 'Quiet Rabbit Chat' },
      { id: 'writing-assistant', name: 'Writing Assistant' },
    ],
  },
  'by name, without the settings key that is no Focus and the Focus not offered yet',
)
assert.deepEqual(
  await readYourFocuses(
    backend({ getFocusLaunchConfig: () => err('launch_unavailable') }),
    PERSONA,
  ),
  {
    status: 'ok',
    rows: ['api-chat', 'cloud-chat', 'made-up-local', 'quiet-rabbit-chat', 'writing-assistant'].map((id) => ({ id, name: id })),
  },
  'a name that cannot be read keeps its row',
)
assert.deepEqual(
  await readYourFocuses(backend({ listFocuses: () => err('not logged in') }), PERSONA),
  { status: 'error', error: 'not logged in' },
)

// ---- part 2, the stand-in DOM: only what react-dom needs.

let focused: Node | null = null
const takeFocus = (node: Node) => {
  focused = node
}

class Node {
  childNodes: Node[] = []
  parentNode: Node | null = null
  style: Record<string, unknown> = { setProperty: () => undefined }
  attributes: Record<string, string> = {}
  data = ''
  namespaceURI = 'http://www.w3.org/1999/xhtml'
  nodeType: number
  nodeName: string
  tagName: string
  ownerDocument: Node | null
  value = ''
  selected = false
  defaultSelected = false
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
  get options() {
    return this.childNodes.filter((c) => c.nodeName === 'OPTION')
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
  setAttribute(name: string, value: string) {
    this.attributes[name] = String(value)
    if (name === 'value') this.value = String(value)
  }
  removeAttribute(name: string) {
    delete this.attributes[name]
  }
  addEventListener() {}
  removeEventListener() {}
  focus() {
    takeFocus(this)
  }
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

// ---- part 2, a loader for the real source files, with the real English texts.

const en = JSON.parse(fs.readFileSync(path.join(SRC_ROOT, 'i18n/en.json'), 'utf8'))
function t(key: string, vars: Record<string, string> = {}): string {
  const text = key.split('.').reduce((o, k) => o?.[k], en) as unknown
  assert.equal(typeof text, 'string', `en.json has ${key}`)
  return (text as string).replace(/\{\{(\w+)\}\}/g, (_, name) => vars[name] ?? assert.fail(name))
}
const react = require('react')
const stubs: Record<string, unknown> = {
  '../bindings': { commands },
  '../lib/commandError': { thrownText: String },
  'react-i18next': { useTranslation: () => ({ t }) },
}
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

const errors: string[] = []
console.error = (...args: unknown[]) => void errors.push(args.map(String).join(' '))

const { createRoot } = require('react-dom/client')
const { YourFocuses } = load(path.join(SRC_ROOT, 'navShell/YourFocuses.tsx'))
const container = new Node(1, 'div', doc)
const root = createRoot(container)
const act = (work: () => void) =>
  react.act(async () => {
    work()
    await new Promise((resolve) => setTimeout(resolve, 0))
  })

// ---- part 2, what a person sees and does.

interface Props {
  disabled?: boolean
  value?: string
  onClick?: () => void
  checked?: boolean
  onChange?: (event: { target: { value?: string; checked?: boolean } }) => void
}
const props = (node: Node): Props => {
  const own = Object.entries(node).find(([key]) => key.startsWith('__reactProps'))
  assert.ok(own, `${node.nodeName} has its React props`)
  return own[1] as Props
}
const byTag = (tag: string) => all(container, (n) => n.nodeName === tag)
const button = (label: string) => {
  const found = byTag('BUTTON').filter((b) => b.textContent === label)
  assert.equal(found.length, 1, `one button "${label}"`)
  return found[0]
}
const press = (label: string) => {
  const own = props(button(label))
  assert.ok(!own.disabled, `"${label}" can be pressed`)
  return act(() => own.onClick?.())
}
const select = () => {
  const found = byTag('SELECT')
  assert.equal(found.length, 1, 'ONE setting, no second control')
  return found[0]
}
const shown = () => LABELS[LADDER.indexOf(props(select()).value ?? '')]
const choose = (label: string) => {
  assert.ok(!props(select()).disabled, 'the setting can be changed')
  return act(() => props(select()).onChange?.({ target: { value: LADDER[LABELS.indexOf(label)] } }))
}
const question = () => all(container, (n) => n.attributes.role === 'alertdialog')
const says = (text: string) => container.textContent.includes(text)
const FOCUS = 'api-chat'
const reopen = async () => {
  await press(NAMES[FOCUS])
  assert.equal(byTag('SELECT').length, 0, 'closed')
  await press(NAMES[FOCUS])
}

await act(() =>
  root.render(react.createElement(YourFocuses, { userId: 'made-up-user', personaId: PERSONA })),
)
assert.deepEqual(
  byTag('BUTTON').map((b) => b.textContent),
  ['API Chat', 'Made-up Local Focus', 'Quiet Rabbit Chat', 'Writing Assistant'],
  'a flat list of Focus names',
)
assert.equal(byTag('SELECT').length, 0, 'nothing is open at first')

// One Focus opens at a time, in place.
await press('Quiet Rabbit Chat')
await press('API Chat')
assert.ok(says('Settings for API Chat') && !says('Settings for Quiet Rabbit Chat'))
assert.ok(!/Privacy tier|strictest|api-chat/.test(container.textContent), 'hidden, no ids')

// The setting: its label names it, its four choices in order (this Focus has no
// stricter limit of its own), the stored value shown.
const [label] = byTag('LABEL')
assert.equal(label.textContent, 'Where this Focus can send things')
assert.equal(label.attributes.for, select().attributes.id)
assert.deepEqual(
  select().options.map((o) => o.textContent),
  LABELS,
)
assert.equal(shown(), LABELS[1])
assert.equal(props(button('Save')).disabled, true, 'nothing to save yet')

// Tightening saves at once, and the value round-trips.
await choose(LABELS[0])
await press('Save')
assert.equal(question().length, 0, 'tightening does not ask')
assert.equal(stored[FOCUS], 'local_only')
assert.equal(byTag('OUTPUT')[0].textContent, 'Saved.')
await reopen()
assert.equal(shown(), LABELS[0], 'the saved value is shown again')

// Loosening asks, with both values in words, and saves nothing before the answer.
for (const [at, to] of [
  [0, 1],
  [1, 2],
  [2, 3],
]) {
  await choose(LABELS[to])
  await press('Save')
  assert.equal(question().length, 1, `${LADDER[to]}: loosening asks`)
  assert.ok(question()[0].textContent.includes('This will loosen privacy for this Focus:'))
  assert.ok(
    question()[0].textContent.includes(
      `Where this Focus can send things: ${LABELS[at]} → ${LABELS[to]}`,
    ),
  )
  assert.ok(focused === question()[0], 'the question has the focus')
  assert.equal(props(select()).disabled, true, 'the question stays about this change')
  assert.equal(stored[FOCUS], LADDER[at], 'nothing is saved before the answer')

  await press('Cancel')
  assert.equal(question().length, 0)
  assert.equal(shown(), LABELS[at], 'Cancel puts the saved value back')
  assert.equal(stored[FOCUS], LADDER[at], 'Cancel saves nothing')
  assert.ok(focused === select(), 'the focus goes back to the setting')
  assert.ok(!says('Saved.'), 'nothing was saved')

  await choose(LABELS[to])
  await press('Save')
  await press('Confirm')
  assert.equal(question().length, 0)
  assert.equal(stored[FOCUS], LADDER[to], 'Confirm saves the new value')
  assert.ok(says('Saved.'))
  await reopen()
  assert.equal(shown(), LABELS[to], 'the confirmed value is shown again')
}
assert.deepEqual(answers, ['cancel', 'proceed', 'cancel', 'proceed', 'cancel', 'proceed'])

// The hidden control is never written, and the other Focus never moved.
assert.ok(requests.length > 0 && requests.every((r) => r.privacy_tier === null))
assert.ok(requests.every((r) => r.focus_id === FOCUS))
assert.equal(stored['quiet-rabbit-chat'], 'anonymous_required')

// Closing the pane with a question open answers nothing.
await choose(LABELS[0])
await press('Save')
await choose(LABELS[3])
await press('Save')
assert.equal(question().length, 1)
await reopen()
assert.equal(question().length, 0)
assert.equal(shown(), LABELS[0])
assert.equal(answers.length, 6, 'no answer was sent')

// A used-up question says so; the choice stays, ready to save again.
await choose(LABELS[2])
await press('Save')
refuseAnswer = true
await press('Confirm')
refuseAnswer = false
assert.ok(says(t('errors.frictionGateNonceInvalid')))
assert.equal(question().length, 0)
assert.equal(shown(), LABELS[2])
assert.equal(stored[FOCUS], 'local_only')

// Only what a Focus can use is offered. A stored value wider than its own limit is
// shown as the limit and is not rewritten, neither by opening nor by closing.
const before = requests.length
stored['writing-assistant'] = 'unrestricted'
await press('Writing Assistant')
assert.deepEqual(
  select().options.map((o) => o.textContent),
  LABELS.slice(0, 2),
  'nothing above the own limit',
)
assert.equal(shown(), LABELS[1], 'the wider value is shown as the limit')
assert.equal(props(button('Save')).disabled, true, 'nothing to save')
await press('Writing Assistant')
assert.equal(requests.length, before, 'nothing was sent')
assert.equal(stored['writing-assistant'], 'unrestricted', 'nothing was rewritten')
// From there: tightening saves at once, and going back up to the limit asks.
await press('Writing Assistant')
await choose(LABELS[0])
await press('Save')
assert.equal(question().length, 0)
assert.equal(stored['writing-assistant'], 'local_only')
await choose(LABELS[1])
await press('Save')
assert.equal(question().length, 1)
await press('Confirm')
assert.equal(stored['writing-assistant'], 'anonymous_required')

// A Focus with one usable value: a sentence, nothing to choose or save.
const SENTENCE = 'The AI in this Focus always runs on this computer.'
await press('Made-up Local Focus')
assert.ok(says(SENTENCE) && !says('Offer web searches'))
assert.equal(byTag('SELECT').length + byTag('INPUT').length, 0, 'no choice')
assert.equal(byTag('BUTTON').length, 4, 'no Save, only the four rows')
assert.equal(stored['made-up-local'], 'unrestricted', 'the wider value stays')

// The web search choice: the sentence and a checkbox. A wider stored value shows as
// offering and is not rewritten.
const CHAT = 'quiet-rabbit-chat'
const sent = requests.length
stored[CHAT] = 'unrestricted'
await press('Quiet Rabbit Chat')
const box = () => {
  const found = byTag('INPUT')
  assert.equal(found.length, 1, 'one checkbox')
  return found[0]
}
const offering = () => props(box()).checked
const tick = (checked: boolean) => {
  assert.ok(!props(box()).disabled, 'the choice can be changed')
  return act(() => props(box()).onChange?.({ target: { checked } }))
}
assert.ok(says(SENTENCE))
assert.ok(says('Quiet Rabbit drafts the search. Nothing is sent until you press Search.'))
assert.equal(byTag('SELECT').length, 0, 'no general values')
assert.ok(byTag('LABEL')[0].textContent.includes('Offer web searches'))
assert.equal(offering(), true)
assert.equal(props(button('Save')).disabled, true)
assert.equal(requests.length, sent)
assert.equal(stored[CHAT], 'unrestricted')

await tick(false)
await press('Save')
assert.equal(question().length, 0, 'turning off does not ask')
assert.equal(stored[CHAT], 'local_only')
assert.equal(offering(), false)

for (const answer of ['Cancel', 'Confirm']) {
  await tick(true)
  await press('Save')
  assert.equal(question().length, 1, 'turning on asks')
  assert.ok(question()[0].textContent.includes('Quiet Rabbit will offer web searches'))
  assert.ok(
    !LABELS.some((l) => question()[0].textContent.includes(l)) &&
      !question()[0].textContent.includes('send things'),
    'not the general values',
  )
  assert.equal(props(box()).disabled, true, 'the question stays about this change')
  assert.equal(stored[CHAT], 'local_only', 'nothing is saved before the answer')
  await press(answer)
  assert.equal(offering(), answer === 'Confirm')
  assert.ok(focused === box(), 'the focus goes back to the checkbox')
}
assert.equal(stored[CHAT], 'anonymous_required')

// Settings that cannot be opened: the sentence for a Focus whose own limit cannot be
// read stands alone, any other error keeps its introduction.
await press('Quiet Rabbit Chat')
for (const [error, text] of [
  ['focus_limit_unavailable', "Couldn't open this Focus's settings just now. Try again."],
  ['not_found', 'Could not load Focus settings: not_found'],
]) {
  settingsError = error
  await press('Writing Assistant')
  const alerts = all(container, (n) => n.attributes.role === 'alert')
  assert.deepEqual(
    alerts.map((n) => n.textContent),
    [text],
  )
  assert.equal(byTag('SELECT').length, 0, 'nothing to choose')
  await press('Writing Assistant')
}
settingsError = null

await act(() => root.unmount())
assert.deepEqual(errors, [], 'React reported no error')

console.log('focusList.test.ts: all assertions passed')
