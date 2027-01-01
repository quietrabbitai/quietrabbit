// Plain-assertion test for a Cloud Chat input that could not be forwarded
// (items.id=696, task 227 (d)): a key, a text or a click that the backend
// refused, or whose call failed, is not silent; a pointer move or a wheel is.
//
//   node --experimental-strip-types src/cloudChatAccess/inputQueue.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { createInputQueue } from './inputQueue.ts'

const ok = () => Promise.resolve({ status: 'ok', data: null })
const refused = () => Promise.resolve({ status: 'error', error: 'not logged in' })
const broken = () => Promise.reject(new Error('ipc'))
const drain = (send: ReturnType<typeof createInputQueue>) =>
  new Promise<void>((done) => send(async () => done()))

{
  let lost = 0
  const send = createInputQueue(() => (lost += 1))
  send(ok, 'typed')
  send(refused, 'pointer')
  send(broken, 'pointer')
  await drain(send)
  assert.equal(lost, 0, 'a move or a wheel that fails loses nothing typed')
  send(refused, 'typed')
  await drain(send)
  assert.equal(lost, 1, 'a refused key, text or click is told')
  send(broken, 'typed')
  await drain(send)
  assert.equal(lost, 2, 'a failed call is told too')
}

// The order still holds and a failure still does not stop the queue, also when
// the notice itself throws.
{
  const order: number[] = []
  const send = createInputQueue(() => {
    throw new Error('notice')
  })
  const after = (ms: number, n: number) => () =>
    new Promise<void>((done) => setTimeout(() => (order.push(n), done()), ms))
  send(after(20, 1), 'typed')
  send(refused, 'typed')
  send(broken, 'typed')
  send(after(0, 2), 'typed')
  await drain(send)
  assert.deepEqual(order, [1, 2])
}

// Every key, text and click names itself as typed; moves and wheels do not.
const HERE = path.dirname(fileURLToPath(import.meta.url))
const read = (...p: string[]) => fs.readFileSync(path.join(HERE, ...p), 'utf8')
const calls = (src: string, name: RegExp) =>
  [...src.matchAll(/sendInput\(/g)].map((m) => {
    // The call runs to the first `)` that closes it at depth 0.
    let depth = 0
    let end = m.index + 'sendInput'.length
    for (; end < src.length; end += 1) {
      if (src[end] === '(') depth += 1
      if (src[end] === ')') {
        depth -= 1
        if (depth === 0) break
      }
    }
    return src.slice(m.index, end + 1)
  }).filter((c) => name.test(c))
const text = read('PaneTextTarget.tsx')
for (const call of calls(text, /forward(Pane|Popup)(Key|Text)\(/)) assert.match(call, /'typed'\)$/, call)
assert.equal(calls(text, /forward(Pane|Popup)(Key|Text)\(/).length, 2)
for (const file of ['PaneHitLayer.tsx', 'PopupHitLayer.tsx']) {
  const src = read(file)
  const clicks = calls(src, /forward(Pane|Popup)MouseClick\(/)
  assert.ok(clicks.length >= 3, file)
  for (const call of clicks) assert.match(call, /'typed'\)$/, `${file}: ${call}`)
  for (const call of calls(src, /forward(Pane|Popup)Mouse(Move|Wheel)\(/)) {
    assert.ok(!call.includes("'typed'"), `${file}: ${call}`)
  }
}

// The Cloud Chat pane shows one plain line, which carries nothing typed, outside
// the native pane's rect, and the person can dismiss it.
const pane = read('..', 'navShell', 'CloudChatAccessPane.tsx')
assert.match(pane, /useEffect\(\(\) => onInputLost\(\(\) => setInputLost\(true\)\), \[\]\)/)
assert.match(pane, /\{inputLost && \(\s*<p role="alert">\s*\{t\('navShell\.cloudChatAccessPane\.inputLost'\)\}/)
assert.match(pane, /onClick=\{\(\) => setInputLost\(false\)\}/)
const en = JSON.parse(read('..', 'i18n', 'en.json')).navShell.cloudChatAccessPane
for (const key of ['inputLost', 'inputLostDismiss']) {
  assert.equal(typeof en[key], 'string', key)
  assert.ok(!en[key].includes('{{'), `${key} carries no value`)
}
assert.ok(!/console\./.test(read('inputQueue.ts')), 'nothing is logged')

console.log('inputQueue.test.ts: all assertions passed')
