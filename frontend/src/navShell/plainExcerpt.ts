// items.id=1098: an excerpt as it is shown, without Markdown marks. Display
// only, and the result is still plain text. Pure, so it is tested with node
// (plainExcerpt.test.ts).
//
// An excerpt is a cut piece of a message with its lines joined (Rust,
// chat_search::excerpt_at), so a heading or list mark can stand in the middle
// and one half of a pair can be missing. Where a character could be either, it
// stays.

/** Stands for a piece of code while the marks around it are removed. */
const HELD = '\uE000'

export function plainExcerpt(excerpt: string): string {
  const code: string[] = []
  const hold = (_: string, inside: string) => `${HELD}${code.push(inside) - 1}${HELD}`
  const cutStart = excerpt.startsWith('…')
  const cutEnd = excerpt.endsWith('…')

  let text = excerpt
    .replace(/```[A-Za-z0-9+#-]*\s?(.*?)\s?```/g, hold)
    // A fence whose partner was cut off.
    .replace(/```[A-Za-z0-9+#-]*\s?/g, '')
    .replace(/`([^`]+)`/g, hold)
    // Headings. A single # in running text stays unless it reads as one.
    .replace(/^(…?)#{1,6} (?=\S)/, '$1')
    .replace(/(\s)#{2,6} (?=\S)/g, '$1')
    .replace(/([.!?:…]\s)# (?=\p{Lu})/gu, '$1')
    // List marks: at the start, after a sentence, or before a marked word.
    .replace(/^(…?)[-*+] (?=\S)/, '$1')
    .replace(/([.!?:…] )[-*+] (?=\S)/g, '$1')
    .replace(/( )[-*+] (?=\*\*|__|\uE000)/g, '$1')
    // Bold, then italic.
    .replace(/(?<![\p{L}\p{N}*])(\*{2,3})(?=[^\s*])([^*]*?[^\s*])\1(?![\p{L}\p{N}*])/gu, '$2')
    // Only with a space inside, so that __init__ stays.
    .replace(/(?<![\p{L}\p{N}_])__(?=[^\s_])([^_]*?\s[^_]*?[^\s_])__(?![\p{L}\p{N}_])/gu, '$1')
    .replace(/(?<![\p{L}\p{N}*])\*(?=[^\s*.])([^*]*?[^\s*])\*(?![\p{L}\p{N}*])/gu, '$1')
    .replace(/(?<![\p{L}\p{N}_])_(?=[^\s_.])([^_]*?[^\s_])_(?![\p{L}\p{N}_])/gu, '$1')

  // Half of a pair, on the side where the excerpt was cut.
  if (cutStart) text = text.replace(/(?<=[\p{L}\p{N}.,:!?)])\*\*(?![\p{L}\p{N}])/gu, '')
  if (cutEnd) text = text.replace(/(?<![\p{L}\p{N}])\*\*(?=[\p{L}\p{N}(])/gu, '')
  if (cutStart || cutEnd) text = text.replace(/`/g, '')

  return text.replace(/\uE000(\d+)\uE000/g, (_, i) => code[Number(i)])
}
