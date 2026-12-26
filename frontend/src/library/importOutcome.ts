// items.id=596: what an import answer means for the Library pane. Pure, so it runs
// under node type stripping (npm test). The answer sets exactly one of output_id
// (the document was stored) and duplicate_of (an earlier import of this Persona
// has the same content, and nothing was stored).

export type ImportAnswer = {
  output_id: string | null
  duplicate_of: { output_id: string; original_filename: string | null } | null
}

export type ImportOutcome =
  | { kind: 'stored'; outputId: string }
  | { kind: 'duplicate'; earlierOutputId: string; earlierName: string | null }
  | { kind: 'malformed' }

export function importOutcome(answer: ImportAnswer): ImportOutcome {
  if (answer.duplicate_of !== null) {
    return {
      kind: 'duplicate',
      earlierOutputId: answer.duplicate_of.output_id,
      earlierName: answer.duplicate_of.original_filename,
    }
  }
  if (answer.output_id !== null) return { kind: 'stored', outputId: answer.output_id }
  return { kind: 'malformed' }
}

// items.id=1088: where an import's status goes. `stale`: the person selected
// something else since starting it. A late failure or duplicate is said above the
// list, on the Persona it was started on; a late success says nothing.
export function importReport(
  status: 'pending' | 'success' | 'error' | 'duplicate',
  stale: boolean,
  samePersona: boolean,
): 'here' | 'above' | 'silent' {
  if (!stale) return 'here'
  return samePersona && (status === 'error' || status === 'duplicate') ? 'above' : 'silent'
}
