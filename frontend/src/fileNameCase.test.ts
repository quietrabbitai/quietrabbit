// Plain-assertion test (items.id=1053): no two paths under src may differ only in
// case, ignoring a file's extension. Run directly with Node's built-in TypeScript
// support:
//
//   node --experimental-strip-types src/fileNameCase.test.ts
//
// On a case-insensitive filesystem (Windows, default macOS) `./Name` and `./name`
// are one specifier, so an import meant for name.ts can resolve to Name.tsx and
// the build fails. CI runs on Linux, where nothing else notices.

import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

interface Entry {
  /** Relative to src, with forward slashes. */
  path: string
  isDirectory: boolean
}

/** Groups of paths that are one import specifier when case is ignored, and more
 *  than one when it is not. Foo.tsx beside Foo.css is not a group. */
function caseCollisions(entries: Entry[]): string[][] {
  const groups = new Map<string, { specifiers: Set<string>; paths: string[] }>()
  for (const entry of entries) {
    const ext = entry.isDirectory ? '' : path.posix.extname(entry.path)
    const specifier = entry.path.slice(0, entry.path.length - ext.length)
    const key = specifier.toLowerCase()
    const group = groups.get(key) ?? { specifiers: new Set<string>(), paths: [] }
    group.specifiers.add(specifier)
    group.paths.push(entry.path)
    groups.set(key, group)
  }
  return [...groups.values()].filter((g) => g.specifiers.size > 1).map((g) => g.paths.sort())
}

// -- The rule itself -------------------------------------------------------------
const files = (...paths: string[]): Entry[] => paths.map((p) => ({ path: p, isDirectory: false }))
const dir = (p: string): Entry => ({ path: p, isDirectory: true })

assert.deepEqual(caseCollisions(files('a/Name.tsx', 'a/name.ts')), [['a/Name.tsx', 'a/name.ts']])
assert.deepEqual(caseCollisions(files('a/Name.ts', 'a/name.ts')), [['a/Name.ts', 'a/name.ts']])
assert.deepEqual(caseCollisions([dir('auth'), dir('Auth')]), [['Auth', 'auth']])
assert.deepEqual(caseCollisions([dir('a/name'), ...files('a/Name.ts')]), [['a/Name.ts', 'a/name']])
assert.deepEqual(caseCollisions(files('a/Name.tsx', 'a/Name.css', 'b/name.ts')), [])

// -- The tree --------------------------------------------------------------------
const srcDir = path.dirname(fileURLToPath(import.meta.url))
const tree: Entry[] = fs.readdirSync(srcDir, { recursive: true, withFileTypes: true }).map((d) => ({
  path: path.relative(srcDir, path.join(d.parentPath, d.name)).split(path.sep).join('/'),
  isDirectory: d.isDirectory(),
}))
assert.ok(tree.some((e) => e.path === 'fileNameCase.test.ts'), 'the walk did not reach src')
assert.deepEqual(caseCollisions(tree), [], 'these paths differ only in case: rename one of each group')

console.log('fileNameCase.test.ts: all assertions passed')
