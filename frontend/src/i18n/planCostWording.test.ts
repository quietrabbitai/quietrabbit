// Plain-assertion test for the run plan's cost wording (items.id=926, Jason's cost
// wording ruling of 2026-12-18), same convention as the other *.test.ts files:
//
//   node --experimental-strip-types src/i18n/planCostWording.test.ts
//
// (also wired as part of `npm test`.)
//
// The ruling: a plan is never presented as covering a cost. The figure shown is always
// the API list-price estimate, named as an estimate. Where the user has a plan at the
// provider (the plan_included tier), a short note may add that the plan may cover some
// or all of it and that the user should check the plan's own usage with the provider.
// Nothing in Quiet Rabbit reads how much of a plan is used, so no copy may state or
// imply that a call is free, included or covered, or name a share of the plan.
//
// This checks every string under plan.cost in en.json, and every en.json string whose
// key names the plan-included tier, against those words.
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
const en = JSON.parse(fs.readFileSync(path.join(here, 'en.json'), 'utf8')) as Record<string, unknown>

function flatten(node: unknown, prefix: string, out: Array<[string, string]>): void {
  if (typeof node === 'string') {
    out.push([prefix, node])
    return
  }
  if (node !== null && typeof node === 'object') {
    for (const [k, v] of Object.entries(node)) flatten(v, prefix ? `${prefix}.${k}` : k, out)
  }
}

const all: Array<[string, string]> = []
flatten(en, '', all)

const planCost = all.filter(
  ([k]) => k.startsWith('plan.cost.') || /plan_?included/i.test(k) || /planIncluded/.test(k),
)
assert.ok(planCost.length > 0, 'the plan-included note exists')

// Words that state a cost away. "may cover" is the ruling's own allowed hedge, so
// the bare verb "cover" is not banned; its factual forms are.
const BANNED: Array<[RegExp, string]> = [
  [/\bfree\b/i, 'free'],
  [/\bincluded\b/i, 'included'],
  [/\bincludes?\b/i, 'include(s)'],
  [/\bcovered\b/i, 'covered'],
  [/\b(it|this|that|plan|which)\s+covers\b/i, 'covers (as a fact)'],
  [/\bwill cover\b/i, 'will cover'],
  [/\bno (cost|charge)\b/i, 'no cost or charge'],
  [/\bpaid for\b/i, 'paid for'],
  [/\bat no\b/i, 'at no ...'],
  [/\d\s*%|\bper ?cent\b/i, 'a share of the plan'],
]

for (const [key, text] of planCost) {
  for (const [re, what] of BANNED) {
    assert.ok(!re.test(text), `${key} says "${what}" as a fact: ${text}`)
  }
}

// The note leads with the estimate, names the list price, hedges with "may", and sends
// the user to the provider for the plan's own usage.
const note = (en.plan as Record<string, Record<string, string>>).cost.plan_note
assert.match(note, /^This is an estimate\b/, 'the note opens on the estimate')
assert.match(note, /list price/, 'the note names the list price')
assert.match(note, /\bmay cover some or all\b/, 'the note hedges')
assert.match(note, /usage with the provider/, 'the note sends the user to the provider')

// The checker itself catches what it is for.
const caught = (s: string) => BANNED.some(([re]) => re.test(s))
for (const bad of [
  'Included in your plan',
  'Free with your plan',
  'Covered by your plan',
  'Your plan covers this',
  'Uses 3% of your plan',
  'Already paid for',
]) {
  assert.ok(caught(bad), `the checker misses: ${bad}`)
}
assert.ok(!caught(note), 'the note passes')

console.log(`planCostWording.test.ts: ${planCost.length} string(s) checked`)
