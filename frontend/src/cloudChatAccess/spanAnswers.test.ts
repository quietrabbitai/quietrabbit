// items.id=924: what the modal offers for a span, from its allowed answers.
//   node --experimental-strip-types src/cloudChatAccess/spanAnswers.test.ts
import assert from 'node:assert/strict'
import {
  ALL_ANSWERS,
  canRemember,
  allowedOf,
  editCarriesOriginal,
  releaseAvailable,
  rememberReleaseAvailable,
  rememberChoiceFor,
} from './spanAnswers.ts'

const span = (allowed?: { release: boolean; standing_release: boolean }) => ({
  original_text: 'PF2ABC3D',
  fact_key: 'device_fact:abc',
  allowed,
})

// No `allowed` (the copy review, every filter span): every answer, as before.
assert.deepEqual(allowedOf(span()), ALL_ANSWERS)
assert.equal(releaseAvailable(span()), true)
assert.equal(rememberReleaseAvailable(span()), true)
assert.equal(editCarriesOriginal(span(), 'PF2ABC3D'), false)
assert.equal(rememberChoiceFor(span(), 'release_original', true, 'this'), 'this')

// A span the server restricts to a live release (an access-credential field; the serial
// number is not one since decisions.id=956): release offered, remembering it is not.
const liveOnly = span({ release: true, standing_release: false })
assert.equal(releaseAvailable(liveOnly), true)
assert.equal(rememberReleaseAvailable(liveOnly), false)
assert.equal(rememberChoiceFor(liveOnly, 'release_original', true, 'this'), 'no')
assert.equal(rememberChoiceFor(liveOnly, 'generalize', true, 'this'), 'this')
assert.equal(rememberChoiceFor(liveOnly, 'keep_private', true, 'this'), 'this')

// A span with no release (a never value that reached the review, D1).
const never = span({ release: false, standing_release: false })
assert.equal(releaseAvailable(never), false)
assert.equal(rememberReleaseAvailable(never), false)
assert.equal(editCarriesOriginal(never, 'serial pf2abc3d, the laptop'), true)
assert.equal(editCarriesOriginal(never, '[serial number]'), false)
assert.equal(editCarriesOriginal(span({ release: true, standing_release: true }), 'PF2ABC3D'), false)

// items.id=952 follow-up L2, mirrored: a stored value and its brace-cleaned form are
// one value for the check, either way round (allowed_answers::permitted).
{
  const none = { release: false, standing_release: false }
  const braces = { original_text: 'AB{12}CD', fact_key: 'device_fact:abc', allowed: none }
  assert.equal(editCarriesOriginal(braces, 'about AB(12)CD'), true)
  assert.equal(editCarriesOriginal({ ...braces, original_text: 'AB(12)CD' }, 'about ab{12}cd'), true)
  assert.equal(editCarriesOriginal(braces, 'a serial number'), false)
}

// No fact key or not ticked: never saved.
assert.equal(rememberChoiceFor({ ...span(), fact_key: null }, 'generalize', true, 'this'), 'no')
assert.equal(rememberChoiceFor(span(), 'generalize', false, 'this'), 'no')

// items.id=1089: a span joined from overlapping details is never remembered.
{
  const joined = { original_text: 'x', fact_key: 'joined:abc' }
  assert.equal(canRemember(joined), false)
  assert.equal(rememberChoiceFor(joined, 'keep_private', true, 'this'), 'no')
  assert.equal(canRemember(span()), true)
}

// items.id=1089: the narrower or wider choice travels; keep private has no scope.
assert.equal(rememberChoiceFor(span(), 'generalize', true, 'all'), 'all')
assert.equal(rememberChoiceFor(span(), 'release_original', true, 'all'), 'all')
assert.equal(rememberChoiceFor(span(), 'keep_private', true, 'all'), 'this')
assert.equal(rememberChoiceFor(span(), 'generalize', false, 'all'), 'no')
