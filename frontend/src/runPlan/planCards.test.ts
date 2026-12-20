// Plain-assertion test for the run plan cards (items.id=904, PLAN_904 tests F1 to F8 and
// F13), same convention as the other *.test.ts files:
//
//   node --experimental-strip-types src/runPlan/planCards.test.ts
//
// (also wired as part of `npm test`.)
//
// REAL_LOCAL_PLAN is a RunPlanView serialized by the backend itself (get_run_plan on the
// fixture Focus of src-tauri/src/commands/run_plan_commands_tests.rs, printed once with
// serde_json). The hosted plans are built from it by adding offers of the exact shape
// conductor/run_plan.rs offer_for gives a hosted candidate.
import assert from 'node:assert/strict'
import type { TFunction } from 'i18next'
import type { OfferView, PlanProviderFact, PlanStepView, RunPlanView } from '../bindings.ts'
import { approvalRequest, cardChip, ceilingCheck, planCards, qualityOf, type PlanCard } from './planCards.ts'
import { formatUsdDown, formatUsdUp, inputUsd, parseUsd } from './planMoney.ts'
import {
  approvedLine,
  approvedNotes,
  ceilingLine,
  costLine,
  costNote,
  notChoosableLine,
  providerLine,
  qualityLine,
  timeLine,
  weakLine,
} from './planText.ts'

const REAL_LOCAL_PLAN: RunPlanView = JSON.parse(
  '{"focus_id":"plan-fixture","digest":"da2dddd53eff2f221d1eb195e26fcdb70ad3f667b3cfb089ad8e4ae4bb01bd03","needs_approval":false,"approved":false,"handoff_listed":false,"document_profile":"rma_letter","estimate_micros":"0","ceiling_max_micros":"25000000","plan_token":null,"steps":[{"action_id":"draft","kind":"model_block","task_type":"creative_writing","required_bar":"basic","worth_paying_bar":"standard","destinations":["local"],"highest_tier":"local_only","hosted_possible":false,"answer":{"kind":"selected","subject":"local","provider_id":"","model_id":"llama3.1:8b","cost_tier":"local","est_cost_micros":"0","required_bar":null,"reason":null},"offers":[{"strategy":"local","subject":"local","provider_id":"","model_id":"llama3.1:8b","cost_tier":"local","est_cost_micros":"0","standing":"qualifies","attained_bar":"standard","above_worth_bar":false,"selectable":true,"not_selectable_reason":null,"needs_approval":false},{"strategy":"local_unmeasured","subject":"local","provider_id":"","model_id":"qwen2.5:7b","cost_tier":"local","est_cost_micros":"0","standing":"not_measured","attained_bar":null,"above_worth_bar":false,"selectable":true,"not_selectable_reason":null,"needs_approval":true},{"strategy":"local","subject":"local","provider_id":"","model_id":"llama3.2:3b","cost_tier":"local","est_cost_micros":"0","standing":"below_bar","attained_bar":"below_basic","above_worth_bar":false,"selectable":false,"not_selectable_reason":"below_bar","needs_approval":false}]}],"strategies":[{"kind":"local","listed":true,"reason":"available"},{"kind":"paid_api","listed":false,"reason":"range_excludes_hosted"},{"kind":"manual_handoff","listed":false,"reason":"a_path_calls_a_model"}],"alternatives":[]}',
)

const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v)) as T

/** A hosted offer as offer_for builds one. */
function hosted(provider: string, model: string, micros: string | null, tier = 'metered'): OfferView {
  return {
    strategy: 'paid_api',
    subject: 'hosted',
    provider_id: provider,
    model_id: model,
    cost_tier: tier,
    est_cost_micros: micros,
    standing: 'not_measured',
    attained_bar: null,
    above_worth_bar: false,
    selectable: micros !== null,
    not_selectable_reason: micros === null ? 'no_estimate' : null,
    needs_approval: true,
  }
}

function withHosted(plan: RunPlanView, step: PlanStepView, offers: OfferView[]): void {
  step.destinations = ['local', 'hosted_api']
  step.highest_tier = 'unrestricted'
  step.hosted_possible = true
  step.offers.push(...offers)
  plan.needs_approval = true
  plan.strategies = plan.strategies.map((s) =>
    s.kind === 'paid_api' ? { ...s, listed: offers.some((o) => o.selectable), reason: 'offered' } : s,
  )
}

/** The real plan with a hosted offer beside its local ones. */
function hostedPlan(micros = '1234567', tier = 'metered'): RunPlanView {
  const p = clone(REAL_LOCAL_PLAN)
  withHosted(p, p.steps[0], [hosted('fixture-host-a', 'fixture-model-a', micros, tier), hosted('fixture-host-b', 'm-b', '99')])
  return p
}

/** Local is too weak: the resolver picked the hosted model, and the local models left
 *  are as the caller gives them. */
function tooWeakPlan(localOffers: OfferView[]): RunPlanView {
  const p = hostedPlan()
  const step = p.steps[0]
  step.offers = [...localOffers, ...step.offers.filter((o) => o.subject === 'hosted')]
  step.answer = {
    kind: 'selected',
    subject: 'hosted',
    provider_id: 'fixture-host-a',
    model_id: 'fixture-model-a',
    cost_tier: 'metered',
    est_cost_micros: '1234567',
    required_bar: null,
    reason: null,
  }
  p.strategies = p.strategies.map((s) => (s.kind === 'local' ? { ...s, listed: false, reason: 'too_weak' } : s))
  return p
}

const localOffer = (model: string, over: Partial<OfferView>): OfferView => ({
  strategy: 'local',
  subject: 'local',
  provider_id: '',
  model_id: model,
  cost_tier: 'local',
  est_cost_micros: '0',
  standing: 'qualifies',
  attained_bar: 'standard',
  above_worth_bar: false,
  selectable: true,
  not_selectable_reason: null,
  needs_approval: false,
  ...over,
})
const BELOW = localOffer('llama3.2:3b', {
  standing: 'below_bar',
  attained_bar: 'basic',
  selectable: false,
  not_selectable_reason: 'below_bar',
})
const UNMEASURED = localOffer('qwen2.5:7b', {
  strategy: 'local_unmeasured',
  standing: 'not_measured',
  attained_bar: null,
  needs_approval: true,
})

const card = (p: RunPlanView, kind: PlanCard['kind']): PlanCard => {
  const c = planCards(p).cards.find((x) => x.kind === kind)
  assert.ok(c, `the ${kind} card is shown`)
  return c
}

/** A t() that shows the key and its parameters, so the wording can be checked by key. */
const t = ((key: string, params?: Record<string, string>) =>
  params ? `${key}${JSON.stringify(params)}` : key) as unknown as TFunction

// -- F1 a_local_pick_the_resolver_made_is_preselected --------------------------------------
{
  const cards = planCards(REAL_LOCAL_PLAN)
  assert.equal(cards.preselected, 'local')
  const local = cards.cards[0]
  assert.equal(local.kind, 'local')
  assert.ok(local.choosable)
  assert.deepEqual(local.pins, [], "the resolver's own local pick needs no pin")
  assert.equal(local.quality, 'good', 'standard is good')
  assert.equal(cards.weak, null)
  // With a cloud option beside it, the resolver's local pick is still the one preselected.
  assert.equal(planCards(hostedPlan()).preselected, 'local')
}

// -- F2 a_cloud_or_paid_card_is_never_preselected ------------------------------------------
{
  for (const p of [hostedPlan(), hostedPlan('0', 'plan_included'), tooWeakPlan([UNMEASURED]), tooWeakPlan([])]) {
    assert.notEqual(planCards(p).preselected, 'api')
    assert.notEqual(planCards(p).preselected, 'web')
  }
  // A local card that is only an unmeasured model is not the resolver's pick either.
  assert.equal(planCards(tooWeakPlan([UNMEASURED])).preselected, null)
}

// -- F3 when_local_is_too_weak_nothing_is_preselected_and_approve_is_disabled -------------
{
  const p = tooWeakPlan([BELOW])
  const cards = planCards(p)
  assert.equal(cards.preselected, null, 'nothing is preselected')
  assert.equal(cards.weak, 'cannot')
  assert.equal(weakLine(cards, t), 'plan.weak.cannot')
  // Approve is enabled only for a chosen, choosable card: with nothing chosen it is off.
  // A choosable unmeasured model gives the other note.
  const can = planCards(tooWeakPlan([UNMEASURED]))
  assert.equal(can.weak, 'can_use')
  assert.equal(weakLine(can, t), 'plan.weak.canUse')
  assert.equal(weakLine(planCards(REAL_LOCAL_PLAN), t), null)
}

// -- F4 a_measured_below_bar_local_model_cannot_be_chosen_and_says_why (D2 A) ---------------
{
  const local = card(tooWeakPlan([BELOW]), 'local')
  assert.equal(local.choosable, false)
  assert.equal(local.notChoosable, 'below_bar')
  assert.equal(local.quality, 'basic', 'it keeps its honest quality line')
  assert.equal(qualityLine(local, t), 'plan.quality.basic')
  assert.equal(notChoosableLine(local, t), 'plan.local.belowBar')
  assert.deepEqual(local.pins, [], 'a below-bar model is never pinned')
  // No local model at all.
  const none = card(tooWeakPlan([]), 'local')
  assert.equal(none.notChoosable, 'no_local')
  assert.equal(notChoosableLine(none, t), 'plan.local.none')
  // An unmeasured one can be chosen and is pinned as local_unmeasured.
  const unm = card(tooWeakPlan([BELOW, UNMEASURED]), 'local')
  assert.ok(unm.choosable)
  assert.deepEqual(unm.pins, [
    { action_id: 'draft', strategy: 'local_unmeasured', provider_id: '', model_id: 'qwen2.5:7b' },
  ])
  assert.equal(unm.quality, 'unmeasured')
  // The quality words (D7 A).
  assert.equal(qualityOf('high'), 'good')
  assert.equal(qualityOf('standard'), 'good')
  assert.equal(qualityOf('basic'), 'basic')
  assert.equal(qualityOf('below_basic'), 'basic')
  assert.equal(qualityOf(null), 'unmeasured')
  assert.equal(qualityOf('a_bar_this_build_does_not_know'), 'unmeasured')
}

// -- F5 the_api_card_lists_the_cost_as_an_estimate_and_an_unmeasured_time_and_quality -------
{
  const api = card(hostedPlan('1234567'), 'api')
  assert.ok(api.choosable)
  assert.equal(api.estimate, 1234567n)
  assert.equal(costLine(api, t), 'plan.cost.estimate{"amount":"$1.24"}', 'rounded up, never down')
  assert.equal(costNote(api, t), null, 'a metered cost has no plan note')
  assert.equal(timeLine(api, t), 'plan.time.unmeasured')
  assert.equal(qualityLine(api, t), 'plan.quality.unmeasured')
  // A plan_included offer is still priced at its list-price estimate, with the note.
  const plan = card(hostedPlan('2500000', 'plan_included'), 'api')
  assert.ok(plan.planIncluded)
  assert.equal(costLine(plan, t), 'plan.cost.estimate{"amount":"$2.50"}')
  assert.equal(costNote(plan, t), 'plan.cost.plan_note')
  // The local card's time is not measured either, and its cost is its own line.
  const local = card(REAL_LOCAL_PLAN, 'local')
  assert.equal(timeLine(local, t), 'plan.time.unmeasured')
  assert.equal(costLine(local, t), 'plan.local.cost')
  assert.equal(costNote(local, t), null)
}

// -- F6 the_ceiling_offered_is_at_least_the_estimate_and_at_most_ceiling_max ---------------
{
  const api = card(hostedPlan('1234567'), 'api')
  assert.ok(api.ceiling)
  assert.equal(api.ceiling.min, 1234567n)
  assert.equal(api.ceiling.max, 25000000n)
  assert.equal(api.ceiling.default, 1240000n, 'the estimate rounded up to the cent')
  assert.ok(api.ceiling.default >= api.ceiling.min && api.ceiling.default <= api.ceiling.max)
  assert.equal(ceilingLine(api.ceiling.default, t), 'plan.ceiling{"amount":"$1.24"}')
  assert.equal(ceilingCheck(api, 1234566n), 'too_low')
  assert.equal(ceilingCheck(api, 1234567n), 'ok')
  assert.equal(ceilingCheck(api, 25000000n), 'ok')
  assert.equal(ceilingCheck(api, 25000001n), 'too_high')
  assert.equal(ceilingCheck(api, null), 'not_a_number')
  // Near the top: the rounded default never passes the most allowed.
  const top = card(hostedPlan('24999999'), 'api')
  assert.equal(top.ceiling?.default, 25000000n)
  const nearTop = clone(hostedPlan('24995001'))
  nearTop.ceiling_max_micros = '24995001'
  assert.equal(card(nearTop, 'api').ceiling?.default, 24995001n, 'capped at max, not rounded past it')
  // Over the top: the card cannot be chosen and says the most allowed.
  const over = card(hostedPlan('25000001'), 'api')
  assert.equal(over.choosable, false)
  assert.equal(over.notChoosable, 'over_max')
  assert.equal(over.ceiling, null)
  assert.equal(notChoosableLine(over, t), 'plan.api.overMax{"amount":"$25.00"}')
  // Money, as strings with no float.
  assert.equal(formatUsdUp(1n), '$0.01')
  assert.equal(formatUsdUp(0n), '$0.00')
  assert.equal(formatUsdUp(10000n), '$0.01')
  assert.equal(formatUsdUp(10001n), '$0.02')
  assert.equal(formatUsdDown(19999n), '$0.01')
  assert.equal(formatUsdUp(12345678901234567n), '$12345678901.24')
  assert.equal(parseUsd('3'), 3000000n)
  assert.equal(parseUsd('$3.5'), 3500000n)
  assert.equal(parseUsd(' 0.07 '), 70000n)
  for (const bad of ['', 'abc', '1.234', '-1', '1e3', '0x10', '1,000', '12345678']) {
    assert.equal(parseUsd(bad), null, `"${bad}" is not an amount`)
  }
  assert.equal(inputUsd(1240000n), '1.24')
  // The request carries the ceiling as a decimal string of micro-USD.
  const p = hostedPlan('1234567')
  const req = approvalRequest(p, card(p, 'api'), 1240000n, { personaId: 'p', contextKey: 'c' })
  assert.equal(req.ceiling_micros, '1240000')
  assert.equal(req.context_key, 'c')
  assert.equal(req.plan_token, null)
  assert.equal(req.digest, p.digest)
  assert.equal(req.focus_id, p.focus_id)
  const chatless = approvalRequest(p, card(p, 'local'), 999n, { personaId: 'p', planToken: 'tok' })
  assert.equal(chatless.ceiling_micros, '0', 'the local card spends nothing')
  assert.equal(chatless.context_key, null)
  assert.equal(chatless.plan_token, 'tok')
}

// -- F7 choosing_a_card_produces_exactly_the_pins_the_backend_accepts ----------------------
{
  // The rules of conductor/plan_approval.rs approve(), restated: one pin per step at most,
  // never strategy local, and only a selectable offer of that step.
  const accepted = (p: RunPlanView, c: PlanCard) => {
    const seen = new Set<string>()
    for (const pin of c.pins) {
      const step = p.steps.find((s) => s.action_id === pin.action_id)
      assert.ok(step, 'the pin names a planned step')
      assert.ok(!seen.has(pin.action_id), 'one pin per step')
      seen.add(pin.action_id)
      assert.notEqual(pin.strategy, 'local', 'a local pin is refused')
      const offer = step.offers.find(
        (o) => o.strategy === pin.strategy && o.provider_id === pin.provider_id && o.model_id === pin.model_id,
      )
      assert.ok(offer?.selectable, 'only a selectable offer')
    }
  }
  const p = hostedPlan('1234567')
  const api = card(p, 'api')
  assert.deepEqual(api.pins, [
    { action_id: 'draft', strategy: 'paid_api', provider_id: 'fixture-host-a', model_id: 'fixture-model-a' },
  ], 'the first selectable paid offer (D8 A)')
  assert.deepEqual(api.providerIds, ['fixture-host-a'])
  accepted(p, api)
  accepted(p, card(p, 'local'))
  // A first paid offer with no estimate is skipped for the next selectable one.
  const q = clone(REAL_LOCAL_PLAN)
  withHosted(q, q.steps[0], [hosted('h-none', 'm', null), hosted('h-two', 'm2', '500')])
  assert.equal(card(q, 'api').pins[0].provider_id, 'h-two')
  accepted(q, card(q, 'api'))
  // Two planned steps: a step with no cloud offer stays local (no pin for the resolver's
  // own local pick), and the estimate is the sum of the pinned steps.
  const two = clone(REAL_LOCAL_PLAN)
  const second = clone(two.steps[0])
  second.action_id = 'polish'
  two.steps.push(second)
  withHosted(two, two.steps[0], [hosted('fixture-host-a', 'fixture-model-a', '1000')])
  const twoApi = card(two, 'api')
  assert.deepEqual(twoApi.pins.map((x) => x.action_id), ['draft'])
  accepted(two, twoApi)
  withHosted(two, two.steps[1], [hosted('fixture-host-b', 'm-b', '2000')])
  const both = card(two, 'api')
  assert.deepEqual(both.pins.map((x) => `${x.action_id}:${x.provider_id}`), ['draft:fixture-host-a', 'polish:fixture-host-b'])
  assert.equal(both.estimate, 3000n, 'the sum of the pinned steps, never below the dearest path')
  assert.deepEqual(both.providerIds, ['fixture-host-a', 'fixture-host-b'])
  accepted(two, both)
  // A step with no cloud offer and no local model left: the cloud card cannot run it.
  const stuck = clone(two)
  stuck.steps[1].offers = []
  stuck.steps[1].answer = { ...stuck.steps[1].answer, kind: 'too_weak', subject: null, model_id: null }
  const stuckApi = card(stuck, 'api')
  assert.equal(stuckApi.choosable, false)
  assert.equal(stuckApi.notChoosable, 'step_uncovered')
  // The cloud card is not shown when the plan does not list the paid strategy.
  assert.equal(planCards(REAL_LOCAL_PLAN).cards.some((c) => c.kind === 'api'), false)
  // The request carries exactly the card's pins.
  assert.deepEqual(approvalRequest(p, api, api.ceiling!.default, { personaId: 'p', contextKey: 'c' }).choices, api.pins)
}

// -- F8 the_web_card_appears_only_when_handoff_is_listed_or_a_mode_alternative_gives_it -----
{
  assert.equal(planCards(REAL_LOCAL_PLAN).cards.some((c) => c.kind === 'web'), false)
  const listed = clone(REAL_LOCAL_PLAN)
  listed.handoff_listed = true
  const web = card(listed, 'web')
  assert.equal(web.choosable, false, 'its panel is items.id=912 (D4 B)')
  assert.equal(notChoosableLine(web, t), 'plan.web.notHere')
  assert.deepEqual(web.pins, [])
  const alt = clone(REAL_LOCAL_PLAN)
  alt.alternatives = [{ mode_option_id: 'web', strategy: 'manual_handoff', reason: 'listed' }]
  assert.ok(planCards(alt).cards.some((c) => c.kind === 'web'))
  const otherAlt = clone(REAL_LOCAL_PLAN)
  otherAlt.alternatives = [{ mode_option_id: 'x', strategy: 'paid_api', reason: 'listed' }]
  assert.equal(planCards(otherAlt).cards.some((c) => c.kind === 'web'), false)
  // The design's order: local, cloud, web.
  const all = hostedPlan()
  all.handoff_listed = true
  assert.deepEqual(planCards(all).cards.map((c) => c.kind), ['local', 'api', 'web'])
}

// -- F13 the_chip_follows_the_provider_level_and_a_local_model_shows_local_model -----------
{
  const fact = (id: string, level: PlanProviderFact['privacy_level'], name = id): PlanProviderFact => ({
    provider_id: id,
    display_name: name,
    privacy_level: level,
    is_local: false,
  })
  const p = hostedPlan()
  assert.deepEqual(cardChip(card(p, 'local'), []), { kind: 'local_model' })
  const api = card(p, 'api')
  assert.deepEqual(cardChip(api, [fact('fixture-host-a', 'low')]), { kind: 'level', level: 'low' })
  assert.deepEqual(cardChip(api, [fact('fixture-host-a', 'high')]), { kind: 'level', level: 'high' })
  assert.equal(cardChip(api, [fact('fixture-host-a', null)]), null, 'no level, no chip')
  assert.equal(cardChip(api, []), null, 'a provider not found gets no guessed chip')
  // Two providers: the less private one sets the chip.
  const two = clone(REAL_LOCAL_PLAN)
  const second = clone(two.steps[0])
  second.action_id = 'polish'
  two.steps.push(second)
  withHosted(two, two.steps[0], [hosted('a', 'm', '1')])
  withHosted(two, two.steps[1], [hosted('b', 'm', '1')])
  assert.deepEqual(cardChip(card(two, 'api'), [fact('a', 'low'), fact('b', 'medium')]), { kind: 'level', level: 'medium' })
  // The web card has no provider and no chip.
  const listed = clone(REAL_LOCAL_PLAN)
  listed.handoff_listed = true
  assert.equal(cardChip(card(listed, 'web'), []), null)
  // The provider line names the provider and never shows the id of one not found (R5).
  assert.equal(providerLine(api, [fact('fixture-host-a', 'low', 'Fixture Host')], t), 'plan.api.provider{"names":"Fixture Host"}')
  const missing = providerLine(api, [], t) ?? ''
  assert.ok(!missing.includes('fixture-host-a'), missing)
  assert.equal(missing, 'plan.api.provider{"names":"plan.api.providerUnknown"}')
  assert.equal(providerLine(card(p, 'local'), [], t), null)
}

// -- The approved chip ---------------------------------------------------------------------
{
  assert.equal(approvedLine('local', null, t), 'plan.approved{"name":"plan.local.name"}')
  assert.equal(approvedLine('local', 0n, t), 'plan.approved{"name":"plan.local.name"}')
  assert.equal(approvedLine('api', 1240000n, t), 'plan.approvedPaid{"name":"plan.api.name","amount":"$1.24"}')
  // A one-time chat adds the line that the approval lasts until Quiet Rabbit is closed
  // (task125 review F5); any other chat shows the note alone.
  assert.deepEqual(approvedNotes(false, t), ['plan.approvedNote'])
  assert.deepEqual(approvedNotes(true, t), ['plan.approvedNote', 'plan.oneTime'])
}

console.log('planCards.test.ts: ok')
