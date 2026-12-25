// items.id=1098: what stands under the word results. Pure, so it is tested
// with node (meaningView.test.ts).

export interface MeaningFacts {
  readonly state: 'ok' | 'no_model' | 'unavailable'
  readonly hits: ReadonlyArray<{ message_id: string }>
  readonly ready: number
  readonly total: number
}

export interface MeaningView<H> {
  /** "No messages have those words." */
  readonly noWords: boolean
  /** "Nothing found.": both kinds of search looked and found nothing. */
  readonly nothing: boolean
  /** Messages that may mean the same, without those the words already found. */
  readonly hits: H[]
  readonly unavailable: boolean
  /** Older chats are still being given what search by meaning needs. */
  readonly preparing: { done: number; total: number } | null
}

export function meaningView<H extends { message_id: string }>(
  words: ReadonlyArray<{ message_id: string }>,
  meaning: (Omit<MeaningFacts, 'hits'> & { hits: ReadonlyArray<H> }) | null,
): MeaningView<H> {
  const shown = new Set(words.map((h) => h.message_id))
  const ok = meaning?.state === 'ok'
  const hits = ok ? meaning.hits.filter((h) => !shown.has(h.message_id)) : []
  const preparing =
    ok && meaning.ready < meaning.total ? { done: meaning.ready, total: meaning.total } : null
  const nothing = ok && words.length === 0 && hits.length === 0
  return {
    noWords: words.length === 0 && !nothing,
    nothing,
    hits,
    unavailable: meaning?.state === 'unavailable',
    preparing,
  }
}
