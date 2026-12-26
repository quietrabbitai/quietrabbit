// items.id=1088: what the Library calls a document. A file keeps its name; anything
// else is named by the first words of the request, or of the text. Never an internal
// name. Personal text: shown only, never stored or logged.

/** Characters as a person counts them. */
const NAME_LENGTH = 48

function firstWords(text: string | null): string | null {
  // Markdown marks that open a line say nothing in a name.
  const plain = (text ?? '')
    .slice(0, 400)
    .replace(/^[\s#>*_-]+/, '')
    .replace(/\s+/g, ' ')
    .trim()
  if (plain === '') return null
  const chars = Array.from(new Intl.Segmenter().segment(plain), (s) => s.segment)
  if (chars.length <= NAME_LENGTH) return plain
  const cut = chars.slice(0, NAME_LENGTH + 1).join('')
  const lastSpace = cut.lastIndexOf(' ')
  return `${lastSpace > 0 ? cut.slice(0, lastSpace) : chars.slice(0, NAME_LENGTH).join('')}…`
}

export function documentName(
  output: { original_filename: string | null; request_snippet: string | null; content: string | null },
  untitled: string,
): string {
  return output.original_filename ?? firstWords(output.request_snippet) ?? firstWords(output.content) ?? untitled
}
