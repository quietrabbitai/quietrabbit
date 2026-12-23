// Plain-assertion test for the stop notice and the plan errors (items.id=904, PLAN_904
// tests F9 to F11), same convention as the other *.test.ts files:
//
//   node --experimental-strip-types src/runPlan/planStops.test.ts
//
// (also wired as part of `npm test`.)
import assert from 'node:assert/strict'
import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import type { TFunction } from 'i18next'
import { PLAN_ERROR_CODES, planErrorText } from './planErrors.ts'
import { PARK_CODES, SPEND_BLOCK_CODES, isParkCode, isStopCodeReply, mayOfferLocal, stopCodeReplyText, parkEndsWriting, stopActionLabel, stopActions, stopNoticeText } from './planStops.ts'

const here = path.dirname(fileURLToPath(import.meta.url))
const rust = (rel: string) => fs.readFileSync(path.join(here, '../../../src-tauri/src', rel), 'utf8')
const en = JSON.parse(fs.readFileSync(path.join(here, '../i18n/en.json'), 'utf8')) as Record<string, unknown>

function lookup(key: string): unknown {
  return key.split('.').reduce<unknown>((node, seg) => (node as Record<string, unknown> | undefined)?.[seg], en)
}

/** A t() that returns the real en.json text, and fails on a key it does not have. */
const realT = ((key: string, params?: Record<string, string>) => {
  const text = lookup(key)
  assert.equal(typeof text, 'string', `en.json has ${key}`)
  return Object.entries(params ?? {}).reduce((s, [k, v]) => s.replaceAll(`{{${k}}}`, v), text as string)
}) as unknown as TFunction
const keyT = ((key: string) => key) as unknown as TFunction

// The park codes are exactly the codes of the four park families in spend/codes.rs.
{
  const codes = rust('spend/codes.rs')
  const registered = [...codes.matchAll(/Code::\w+ => "((?:resolver|plan|step_review|promotion)\.[a-z_]+)"/g)].map((m) => m[1])
  assert.deepEqual([...new Set(registered)].sort(), [...PARK_CODES].sort(), 'PARK_CODES matches spend/codes.rs')
}

// items.id=1068: the spend block codes are exactly the ones codes.rs registers.
{
  const registered = [...rust('spend/codes.rs').matchAll(/Code::\w+ => "(spend_block\.[a-z_]+)"/g)].map((m) => m[1])
  assert.deepEqual([...new Set(registered)].sort(), [...SPEND_BLOCK_CODES].sort(), 'SPEND_BLOCK_CODES matches spend/codes.rs')
}

// items.id=1068: an error row that is nothing but a known code is never printed; any
// other reply is, even one that contains a code.
{
  const row = (content: string, over: { is_error?: boolean; sender?: string } = {}) => ({
    sender: 'assistant',
    is_error: true,
    content,
    focus_run_id: 'run-1',
    ...over,
  })
  for (const code of [...PARK_CODES, ...SPEND_BLOCK_CODES]) {
    assert.equal(stopCodeReplyText(row(code), 'run-1'), 'blank', code)
    assert.equal(stopCodeReplyText(row(code), 'run-2'), 'didNotFinish', code)
    assert.equal(stopCodeReplyText(row(code), null), 'didNotFinish', code)
  }
  for (const shown of [
    row('plan.exceeded', { is_error: false }),
    row('The error step_review.blocked means the check did not finish.'),
    row('step_review.blocked '),
    row('api_chat.review_blocked'),
    row('The local AI is not responding.'),
    row('plan.exceeded', { sender: 'user' }),
    row(''),
  ]) {
    assert.equal(isStopCodeReply(shown), false, shown.content)
    assert.equal(stopCodeReplyText(shown, 'run-1'), null, shown.content)
  }
}

// -- F9 each_park_code_maps_to_one_notice_with_nothing_was_sent_first ----------------------
{
  const nothing = realT('runStop.nothingSent')
  assert.equal(nothing, 'Nothing was sent.')
  const bodies = new Set<string>()
  for (const code of PARK_CODES) {
    assert.ok(isParkCode(code))
    const { lines } = stopNoticeText(code, realT)
    if (code === 'step_review.refused') {
      // Table C: the user's own refusal comes first, then "Nothing was sent."
      assert.equal(lines[1], nothing, code)
      assert.match(lines[0], /^You chose not to send this/, code)
    } else {
      assert.equal(lines[0], nothing, `${code} opens with "Nothing was sent."`)
    }
    const body = code === 'step_review.refused' ? lines[0] : lines[1]
    assert.ok(body.trim().length > 0, code)
    assert.ok(!body.includes(code) && !/[a-z]+\.[a-z_]+/.test(body), `${code}: no code in the text`)
    bodies.add(body)
    // At most two actions, each with its label.
    const actions = stopActions(code)
    assert.ok(actions.length <= 2, code)
    for (const a of actions) assert.ok(stopActionLabel(a, realT).length > 0)
  }
  assert.equal(bodies.size, PARK_CODES.length, 'one notice per code')
  // Table C's actions, in its order.
  assert.deepEqual(stopActions('step_review.privacy_filter_unavailable', true), ['local', 'retry'])
  assert.deepEqual(stopActions('step_review.blocked', true), ['retry', 'local'])
  assert.deepEqual(stopActions('step_review.refused', true), ['local'])
  // items.id=1068: not offered unless it can help.
  assert.deepEqual(stopActions('step_review.privacy_filter_unavailable'), ['retry'])
  assert.deepEqual(stopActions('step_review.blocked'), ['retry'])
  assert.deepEqual(stopActions('step_review.refused'), [])
  assert.deepEqual(
    PARK_CODES.filter(mayOfferLocal),
    ['step_review.privacy_filter_unavailable', 'step_review.blocked', 'step_review.refused'],
  )
  assert.deepEqual(stopActions('plan.exceeded'), ['choose'])
  assert.deepEqual(stopActions('step_review.required'), [], 'the review opens by itself')
  // Table C's wording.
  assert.equal(realT('step_review.stop.privacy_filter_unavailable'), "The privacy check isn't available right now, so this can't leave your computer.")
  assert.equal(realT('step_review.stop.blocked'), "The privacy check couldn't finish.")
  assert.equal(realT('step_review.stop.required'), 'This request is waiting for your decision.')
  assert.equal(realT('runStop.action.local'), 'Write it on this computer')
  assert.equal(realT('runStop.action.retry'), 'Try again')
}

// -- F10 an_unknown_park_code_shows_a_generic_notice_never_the_code ------------------------
{
  for (const code of ['plan.something_new', 'resolver.x', 'step_review', '', 'not a code <b>']) {
    assert.equal(isParkCode(code), false)
    const { lines } = stopNoticeText(code, realT)
    assert.equal(lines[0], realT('runStop.generic'))
    assert.equal(lines[1], realT('runStop.genericHelp'))
    for (const line of lines) {
      if (code !== '') assert.ok(!line.includes(code), `the code is never shown: ${line}`)
    }
    assert.notEqual(lines[0], realT('runStop.nothingSent'), 'an unknown stop is not known to be before a send')
    assert.deepEqual(stopActions(code), ['retry'])
  }
  assert.equal(isParkCode(null), false)
  assert.equal(isParkCode(undefined), false)
}

// -- F11 every_plan_error_code_has_a_key ---------------------------------------------------
{
  const block = rust('commands/run_plan.rs').match(/pub const ERROR_CODES: \[&str; \d+\] = \[([\s\S]*?)\];/)
  assert.ok(block, 'ERROR_CODES in commands/run_plan.rs')
  const backend = [...block[1].matchAll(/"([a-z_]+)"/g)].map((m) => m[1])
  assert.deepEqual([...PLAN_ERROR_CODES], backend, 'PLAN_ERROR_CODES matches commands/run_plan.rs, in order')
  for (const code of PLAN_ERROR_CODES) {
    assert.equal(planErrorText(code, keyT), `plan.error.${code}`)
    assert.ok(realT(`plan.error.${code}`).length > 0)
  }
  // The provider facts read uses only codes of the same list.
  const facts = rust('commands/plan_provider_facts.rs').match(/pub const ERROR_CODES: \[&str; \d+\] = \[([\s\S]*?)\];/)
  assert.ok(facts)
  for (const m of facts[1].matchAll(/"([a-z_]+)"/g)) {
    assert.ok((PLAN_ERROR_CODES as readonly string[]).includes(m[1]), m[1])
  }
  // Anything else goes to the shared error text (a session or lease error).
  assert.equal(planErrorText('persona_lookup_unavailable', keyT), 'errors.personaLookupUnavailable')
}

// A park ends the pane's writing state, so the notice's buttons can be used, except a
// step review, which resumes the same run itself.
{
  for (const code of PARK_CODES) assert.equal(parkEndsWriting(code), code !== 'step_review.required', code)
  assert.equal(parkEndsWriting('something.new'), true)
}

console.log('planStops.test.ts: ok')
