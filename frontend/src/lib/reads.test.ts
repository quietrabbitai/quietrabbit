// Behaviour of the read tokens and the send guard (handoff 4 task 16).
//
//   node --experimental-strip-types src/lib/reads.test.ts
import assert from 'node:assert/strict'
import { latestReads, scopedReads, sendGuard } from './reads.ts'

// Latest reads: an older answer that arrives last is dropped (FE-2, FE-4, FE-5).
{
  const reads = latestReads()
  const first = reads.begin()
  const second = reads.begin()
  assert.equal(first.stale, true)
  assert.equal(second.stale, false)
  reads.cancel()
  assert.equal(second.stale, true, 'cancel drops every read so far')
  assert.equal(reads.begin().stale, false, 'a read after cancel counts')
}

// A tiny model of how React runs one effect: when a dependency changes, the
// last run's cleanup runs, then the body runs again.
function effectRunner(body: () => (() => void) | void) {
  let cleanup: (() => void) | void
  let lastDeps: unknown[] | null = null
  return (deps: unknown[]) => {
    if (lastDeps && deps.length === lastDeps.length && deps.every((d, i) => Object.is(d, lastDeps![i]))) return
    lastDeps = deps
    if (cleanup) cleanup()
    cleanup = body()
  }
}

type Items = Record<string, string>
type Pending = { key: string; resolve: (value: string) => void }

// FE-1 as it was: the load effect depended on `items`, set 'loading' itself,
// and cancelled every earlier answer in its cleanup. A model of that code,
// kept to show the defect: the only answer is dropped and the group stays on
// "Loading" for good.
{
  let items: Items = {}
  const pending: Pending[] = []
  const openGroups = new Set(['day1|focusA'])
  // A state change schedules a re-render, which React runs after the effect
  // body returns; the effect then sees the new `items`.
  let dirty = false
  const setItems = (update: (prev: Items) => Items) => {
    items = update(items)
    dirty = true
  }
  const effect = effectRunner(() => {
    let cancelled = false
    for (const key of openGroups) {
      if (items[key] !== undefined) continue
      setItems((prev) => ({ ...prev, [key]: 'loading' }))
      pending.push({
        key,
        resolve: (value) => {
          if (cancelled) return
          setItems((prev) => ({ ...prev, [key]: value }))
        },
      })
    }
    return () => {
      cancelled = true
    }
  })
  const render = () => {
    effect([openGroups, items])
    while (dirty) {
      dirty = false
      effect([openGroups, items])
    }
  }
  render()
  pending.forEach((p) => p.resolve('rows'))
  render()
  assert.equal(items['day1|focusA'], 'loading', 'model of the old code: stuck on loading')
}

// FE-1 fixed: one claim per group and scope; `items` is not a dependency.
{
  let items: Items = {}
  const pending: Pending[] = []
  const reads = scopedReads()
  let openGroups = new Set(['day1|focusA'])
  let scope = 'persona1|7d||'
  const run = effectRunner(() => {
    for (const key of openGroups) {
      const read = reads.claim(scope, key)
      if (read === null) continue
      items = { ...items, [key]: 'loading' }
      pending.push({
        key,
        resolve: (value) => {
          if (read.stale) return
          items = { ...items, [key]: value }
        },
      })
    }
  })
  run([openGroups, scope])
  // A second group opens while the first is still loading.
  openGroups = new Set([...openGroups, 'day2|focusB'])
  run([openGroups, scope])
  pending.forEach((p) => p.resolve(`rows of ${p.key}`))
  assert.equal(items['day1|focusA'], 'rows of day1|focusA', 'the first group still finishes')
  assert.equal(items['day2|focusB'], 'rows of day2|focusB')
  assert.equal(pending.length, 2, 'each group read once')

  // A filter change drops answers still in flight and reads every open group again.
  pending.length = 0
  scope = 'persona1|30d||'
  const late = { key: 'day1|focusA', resolve: (_: string) => {} }
  items = {}
  run([openGroups, scope])
  assert.equal(pending.length, 2, 'both open groups are read again for the new filter')
  late.resolve('old rows')
  pending.forEach((p) => p.resolve(`new ${p.key}`))
  assert.equal(items['day1|focusA'], 'new day1|focusA')

  // reset (after Clear history, or on unmount) reads them again too.
  const before = reads.claim(scope, 'day1|focusA')
  assert.equal(before, null, 'already claimed in this scope')
  reads.reset()
  assert.notEqual(reads.claim(scope, 'day1|focusA'), null)
}

// An answer from the old scope is dropped even if it arrives last.
{
  const reads = scopedReads()
  const old = reads.claim('a', 'k')!
  const fresh = reads.claim('b', 'k')!
  assert.equal(old.stale, true)
  assert.equal(fresh.stale, false)
}

// Send guard (FE-3): a second send while one runs is refused.
{
  const guard = sendGuard()
  assert.equal(guard.tryBegin(), true)
  assert.equal(guard.busy, true)
  assert.equal(guard.tryBegin(), false, 'a double Enter sends once')
  guard.end()
  assert.equal(guard.busy, false)
  assert.equal(guard.tryBegin(), true)
}

console.log('reads.test.ts: ok')
