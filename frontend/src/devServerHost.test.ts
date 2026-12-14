// items.id=1030 L-18 -- the Vite dev server listens on loopback only.
// `host: true` bound every interface, so anyone on the same network could
// load the development frontend while `npm run tauri dev` ran. The webview's
// devUrl names the same loopback address, so it never depends on how
// 'localhost' resolves (the reason `host: true` was added on 2026-08-28).
//
//   node --experimental-strip-types src/devServerHost.test.ts

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const here = new URL('.', import.meta.url)
const vite = readFileSync(new URL('../vite.config.ts', here), 'utf8')
const tauri = JSON.parse(
  readFileSync(new URL('../../src-tauri/tauri.conf.json', here), 'utf8'),
)

const code = vite
  .split('\n')
  .filter((line) => !line.trim().startsWith('//'))
  .join('\n')
const host = /\bhost:\s*([^,\n]+)/.exec(code)
assert.ok(host, 'vite.config.ts sets server.host')
assert.equal(host[1].trim(), "'127.0.0.1'", 'the dev server binds loopback only')
assert.equal(
  tauri.build.devUrl,
  'http://127.0.0.1:1420',
  'the webview loads the dev server at the address it binds',
)
console.log('devServerHost: ok')
