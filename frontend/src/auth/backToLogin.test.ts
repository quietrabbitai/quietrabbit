// Source pin (items.id=1088): every way back to sign-in clears the old error.
//   node --experimental-strip-types src/auth/backToLogin.test.ts
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'

const form = readFileSync(new URL('./LoginForm.tsx', import.meta.url), 'utf8')
assert.match(form, /const backToLogin = \(\) => \{\s*setFailure\(null\)\s*setError\(null\)\s*setSwitched\(null\)\s*setMode\('login'\)\s*\}/)
assert.equal(form.match(/(onBack|onSignInWithNewPassword)=\{backToLogin\}/g)?.length, 3)
assert.ok(!/(onBack|onSignInWithNewPassword)=\{\(\) => setMode\('login'\)\}/.test(form))

console.log('backToLogin.test.ts: ok')
