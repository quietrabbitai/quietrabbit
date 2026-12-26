// items.id=952: one review answer per fact_key.
//   node --experimental-strip-types src/cloudChatAccess/reviewGroups.test.ts
import assert from 'node:assert/strict'
import fs from 'node:fs'
import {
  editCarriesOriginalAny,
  expandGroupDecision,
  groupByFactKey,
  highProgress,
  reviewIdentity,
  rowsForReview,
  type GroupableSpan,
} from './reviewGroups.ts'

const span = (
  id: string,
  fact_key: string | null,
  original: string,
  tier: GroupableSpan['review_tier'] = 'medium',
  allowed?: { release: boolean; standing_release: boolean },
): GroupableSpan => ({
  span_id: id,
  category: 'qr_device_field',
  original_text: original,
  suggestion: `[${id}]`,
  review_tier: tier,
  fact_key,
  allowed,
})

// F1: spans with one fact_key form one group, in first-occurrence order; null keys
// never group, even with the same text.
{
  const groups = groupByFactKey([
    span('a', 'k1', 'Dana'),
    span('b', null, 'Leeds'),
    span('c', 'k1', 'dana smith'),
    span('d', null, 'Leeds'),
    span('e', 'k2', 'PF2ABC3D'),
  ])
  assert.deepEqual(
    groups.map((g) => [g.id, g.occurrences.map((o) => o.span_id)]),
    [
      ['a', ['a', 'c']],
      ['b', ['b']],
      ['d', ['d']],
      ['e', ['e']],
    ],
  )
  assert.equal(groups[0].span.span_id, 'a', 'the row is keyed by the first occurrence')
}

// F2: a group allows only what every occurrence allows (a missing `allowed` is all).
{
  const [g] = groupByFactKey([
    span('a', 'k1', 'x', 'medium'),
    span('b', 'k1', 'x', 'medium', { release: true, standing_release: false }),
  ])
  assert.deepEqual(g.allowed, { release: true, standing_release: false })
  assert.deepEqual(g.span.allowed, g.allowed)
  const [h] = groupByFactKey([
    span('a', 'k1', 'x', 'medium', { release: false, standing_release: false }),
    span('b', 'k1', 'x'),
  ])
  assert.deepEqual(h.allowed, { release: false, standing_release: false })
}

// F3: a group sits in its most cautious section.
{
  const [g] = groupByFactKey([span('a', 'k', 'x', 'low'), span('b', 'k', 'x', 'high'), span('c', 'k', 'x', 'medium')])
  assert.equal(g.tier, 'high')
  assert.equal(g.span.review_tier, 'high')
}

// F4: one answer expands to one decision per occurrence with its own span_id,
// category, fact_key and suggestion.
{
  const [g] = groupByFactKey([span('a', 'k1', 'Dana'), span('c', 'k1', 'dana smith')])
  const out = expandGroupDecision(g, { decision: 'generalize', editedText: null, saveForPersona: false, rememberFor: 'this' })
  assert.deepEqual(
    out.map((d) => [d.span_id, d.decision, d.suggestion_text, d.fact_key]),
    [
      ['a', 'generalize', '[a]', 'k1'],
      ['c', 'generalize', '[c]', 'k1'],
    ],
  )
  // An unanswered row is sent as keep_private for every occurrence.
  const none = expandGroupDecision(g, { decision: null, editedText: null, saveForPersona: false, rememberFor: 'this' })
  assert.deepEqual(none.map((d) => d.decision), ['keep_private', 'keep_private'])
}

// F5: one edit is sent for every occurrence and checked against each original.
{
  const [g] = groupByFactKey([
    span('a', 'k1', 'Dana', 'medium', { release: false, standing_release: false }),
    span('c', 'k1', 'dana smith', 'medium', { release: false, standing_release: false }),
  ])
  const out = expandGroupDecision(g, { decision: 'generalize', editedText: 'a colleague', saveForPersona: false, rememberFor: 'this' })
  assert.deepEqual(out.map((d) => d.user_modified_text), ['a colleague', 'a colleague'])
  assert.equal(editCarriesOriginalAny(g, 'a colleague'), false)
  assert.equal(editCarriesOriginalAny(g, 'my friend DANA'), true, 'the first occurrence')
  assert.equal(editCarriesOriginalAny(g, 'Dana Smith from work'), true, 'any occurrence')
  // Where every occurrence allows a release, the edit is not checked (as per span).
  const [r] = groupByFactKey([span('a', 'k1', 'Dana'), span('c', 'k1', 'dana smith')])
  assert.equal(editCarriesOriginalAny(r, 'Dana'), false)
}

// F5b (items.id=952 follow-up L4): the edit is checked against EVERY occurrence, not
// only the first. The occurrences' texts do not contain each other, and the edit
// carries only the second.
{
  const none = { release: false, standing_release: false }
  const [g] = groupByFactKey([span('a', 'k1', 'Dana', 'medium', none), span('c', 'k1', 'D. Smith', 'medium', none)])
  assert.equal(editCarriesOriginalAny(g, 'my friend d. smith'), true, 'the second occurrence only')
  assert.equal(editCarriesOriginalAny(g, 'a colleague'), false)
}

// F5c (items.id=952 follow-up L2, mirrored): the stored form of a device value and its
// brace-cleaned form are one value, as on the server: an edit carrying either form is
// caught, with or without the other occurrence in the group.
{
  const none = { release: false, standing_release: false }
  const [raw] = groupByFactKey([span('a', 'k1', 'AB{12}CD', 'medium', none)])
  assert.equal(editCarriesOriginalAny(raw, 'about AB(12)CD'), true, 'the cleaned form of a raw occurrence')
  const [cleaned] = groupByFactKey([span('a', 'k1', 'AB(12)CD', 'medium', none)])
  assert.equal(editCarriesOriginalAny(cleaned, 'about ab{12}cd'), true, 'the raw form of a cleaned occurrence')
  assert.equal(editCarriesOriginalAny(raw, 'about AB 12 CD'), false, 'a reformatted value is a stated limit')
}

// F6: remember is sent once per occurrence, only when the group has a fact key, and
// never for a release the group may not remember.
{
  const [g] = groupByFactKey([span('a', 'k1', 'x'), span('b', 'k1', 'x')])
  const ticked = expandGroupDecision(g, { decision: 'generalize', editedText: null, saveForPersona: true, rememberFor: 'this' })
  assert.deepEqual(ticked.map((d) => d.remember), ['this', 'this'])
  const [lone] = groupByFactKey([span('n', null, 'x')])
  const noKey = expandGroupDecision(lone, { decision: 'generalize', editedText: null, saveForPersona: true, rememberFor: 'this' })
  assert.deepEqual(noKey.map((d) => d.remember), ['no'])
  const [live] = groupByFactKey([
    span('a', 'k1', 'x'),
    span('b', 'k1', 'x', 'medium', { release: true, standing_release: false }),
  ])
  const release = expandGroupDecision(live, { decision: 'release_original', editedText: null, saveForPersona: true, rememberFor: 'this' })
  assert.deepEqual(release.map((d) => d.remember), ['no', 'no'])
}

// F7: progress counts groups, not spans.
{
  const groups = groupByFactKey([
    span('a', 'k1', 'x', 'high'),
    span('b', 'k1', 'x', 'high'),
    span('c', 'k1', 'x', 'high'),
    span('d', 'k2', 'y', 'high'),
    span('e', null, 'z', 'low'),
  ])
  assert.deepEqual(highProgress(groups, (g) => g.id === 'a'), { count: 1, total: 2 })
}

// F8: a redraw of the same review (a new payload object, another context line) keeps
// the user's answers; only another review starts over, High rows unanswered.
{
  const fresh = (tier: string) => ({ decision: tier === 'high' ? null : 'generalize' })
  const payload = (run = 'r1', spans = [span('a', null, 'x', 'low'), span('h', null, 'y', 'high')]) => ({
    focus_run_id: run,
    focus_name: 'one line',
    spans,
  })
  const first = rowsForReview({ review: null, rows: {} }, payload(), fresh)
  assert.deepEqual(first.rows, { a: { decision: 'generalize' }, h: { decision: null } })
  const answered = { ...first, rows: { a: { decision: 'keep_private' }, h: { decision: 'generalize' } } }
  assert.equal(rowsForReview(answered, payload(), fresh), answered, 'the very same object')
  const renamed = { ...payload(), focus_name: 'another' }
  assert.equal(rowsForReview(answered, renamed, fresh), answered)
  // Another run, or anything about the spans that the rows show, is another review.
  const others = [
    payload('r2'),
    payload('r1', [span('a', null, 'x', 'low')]),
    payload('r1', [span('a', null, 'z', 'low'), span('h', null, 'y', 'high')]),
    payload('r1', [span('a', null, 'x', 'medium'), span('h', null, 'y', 'high')]),
    payload('r1', [span('a', 'k', 'x', 'low'), span('h', null, 'y', 'high')]),
    payload('r1', [
      span('a', null, 'x', 'low', { release: false, standing_release: false }),
      span('h', null, 'y', 'high'),
    ]),
  ]
  for (const other of others) {
    assert.notEqual(reviewIdentity(other), reviewIdentity(payload()))
    const next = rowsForReview(answered, other, fresh)
    assert.equal(next.rows.a.decision, 'generalize')
    if ('h' in next.rows) assert.equal(next.rows.h.decision, null)
  }
}

// F9 (wiring): the modal sets rows from a payload only through rowsForReview, and
// drops them only when it closes. The copy modal gets its payload from state,
// never one built in render.
{
  const read = (rel: string) => fs.readFileSync(new URL(rel, import.meta.url), 'utf8')
  const modal = read('./PrivacyGuardianModal.tsx')
  assert.equal(modal.match(/setAnswers\(/g)?.length, 3, 'the row setter, the close and the payload')
  assert.ok(modal.includes('setAnswers(NO_ROWS)'))
  assert.ok(modal.includes('rowsForReview(prev, payload, (tier) =>'))
  assert.ok(
    read('../copyReview/CopyReviewModal.tsx').includes(
      "payload={state.phase === 'awaiting-consent' ? state.payload : null}",
    ),
  )
}

console.log('reviewGroups: all assertions passed')

// items.id=1087: spans marked same_as are one row with no fact_key, so one answer
// goes to every place and nothing is remembered, even if "remember" were set.
{
  const same = (id: string, original: string, same_as: string | null): GroupableSpan => ({
    ...span(id, null, original, 'high'),
    same_as,
  })
  const spans = [
    same('a', '4111 1111 1111 1111', 'same:0'),
    same('b', '5555555555554444', null),
    same('c', '4111-1111-1111-1111', 'same:0'),
    // A mark never meets a fact key of the same spelling.
    span('d', 'same:0', 'Dana'),
  ]
  const groups = groupByFactKey(spans)
  assert.deepEqual(
    groups.map((g) => g.occurrences.map((o) => o.span_id)),
    [['a', 'c'], ['b'], ['d']],
  )
  for (const decision of ['release_original', 'keep_private'] as const) {
    const sent = expandGroupDecision(groups[0], {
      decision,
      editedText: null,
      saveForPersona: true,
      rememberFor: 'all',
    })
    assert.deepEqual(
      sent.map((d) => [d.span_id, d.decision, d.fact_key, d.remember]),
      [
        ['a', decision, null, 'no'],
        ['c', decision, null, 'no'],
      ],
    )
  }
  // Another grouping is another review.
  const review = (s: GroupableSpan[]) => reviewIdentity({ focus_run_id: 'r', spans: s })
  assert.notEqual(review(spans), review(spans.map((s) => ({ ...s, same_as: null }))))
}
